// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Plays a received stream out of a sound card, locked to the media clock.
//!
//! The sound card asks for audio in blocks, at its own idea of the sample
//! rate. Each time it asks, the caller says which stream timestamp should
//! be coming out of the converter at the moment the block starts playing.
//! [`Playout`] reads the receiver at a fractional position that is steered
//! toward that target by adjusting the read rate a few parts per million,
//! so the card stays aligned with the network clock without ever skipping
//! or repeating a sample.
//!
//! The same loop runs the other way for capture (see [`crate::capture`]):
//! the source is then the sound card's audio and the output is the stream.
//!
//! Every output frame is counted as it is made, as audio or as silence,
//! and each run of silence is logged (see [`crate::delivery`] and
//! [`Playout::delivery`]). That counting changes nothing that is played.

use std::sync::Arc;

use crate::delivery::{Accountant, DeliveryLog, FrameState};
use crate::receive_session::{NETWORK_ALLOWANCE_MS, STREAM_ALLOWANCE_MS};
use crate::resample::{Halfband, SincKernel, TAPS};

/// Audio that can be read by frame number: a received stream by RTP
/// timestamp, or captured audio by the sound card's frame count.
///
/// Only `read_frames` is required. The rest let a playout count what it
/// played (see [`crate::delivery`]); a source that leaves them as they
/// are is taken to be audio throughout, with nothing late and no restart.
pub trait FrameSource {
    /// Copies the frames starting at `position` into `out` (interleaved),
    /// with silence for any that are not held.
    fn read_frames(&mut self, position: u32, out: &mut [f32]);

    /// Marks, for the frames starting at `position`, audio that was lost
    /// for good, as opposed to not yet received. A source that cannot
    /// tell marks none.
    fn lost_frames(&mut self, _position: u32, lost: &mut [bool]) {
        lost.fill(false);
    }

    /// [`FrameSource::read_frames`], also saying in `marks` (one entry
    /// for each frame of `out`) what each frame was. It must give the same
    /// audio as `read_frames`. By default every frame is audio.
    fn read_frames_marked(&mut self, position: u32, out: &mut [f32], marks: &mut [FrameState]) {
        self.read_frames(position, out);
        marks.fill(FrameState::Audio);
    }

    /// Every frame before `end` has been played, or is being played: a
    /// playout says it just before it reads them, so that a frame stored
    /// after its read is known to have come late. One stored between the
    /// two (a few loads apart) is counted late though it played. By
    /// default, nothing.
    fn played_to(&mut self, _end: u32) {}

    /// Of the `frames` frames from `position`, how many the source holds
    /// now as (received, never received), of those it still keeps track
    /// of; `None` if it cannot tell.
    fn arrivals(&mut self, _position: u32, _frames: u32) -> Option<(u32, u32)> {
        None
    }

    /// How many times the stream has restarted, and one past its newest
    /// frame when it last did. By default never.
    fn restarts(&mut self) -> (u64, Option<u32>) {
        (0, None)
    }

    /// Frames stored after they had been played, since the source was
    /// made. By default none.
    fn arrived_late_frames(&mut self) -> u64 {
        0
    }

    /// [`FrameSource::read_frames_marked`] without the audio. A playout
    /// asks it only of a source that says [`FrameSource::newest`], for
    /// frames it has read before. By default every frame is audio, as
    /// `read_frames_marked` says by default: a source that marks frames
    /// otherwise, and says `newest`, must give this too.
    fn read_marks(&mut self, _position: u32, marks: &mut [FrameState]) {
        marks.fill(FrameState::Audio);
    }

    /// One past the newest frame the source holds, if it can tell. Saying
    /// it promises that a frame before it which
    /// [`FrameSource::read_frames_marked`] marks as audio keeps that audio,
    /// and one [`FrameSource::lost_frames`] does not mark lost holds audio
    /// for good, until it is older than the source keeps, or
    /// [`FrameSource::generation`] moves. A playout that halves a fast
    /// source keeps what it halved from such frames for the next block,
    /// rather than halving them again, only from a source that gives both.
    /// By default `None`: every block halves all it reads, which at
    /// 768 kHz to 44.1 kHz with 32-frame blocks costs about three times
    /// the work.
    fn newest(&mut self) -> Option<u32> {
        None
    }

    /// A sequence lock's count over changes to audio the source held (it
    /// forgot what it held, or a frame it held was given other audio):
    /// odd from before a change can be read until it is complete, then
    /// even and different. By default `None`, as for
    /// [`FrameSource::newest`]: no halved audio is kept.
    fn generation(&mut self) -> Option<u64> {
        None
    }
}

/// The most memory a playout writes once when made ([`Playout::new`]):
/// past it, the same share of each buffer, from its start, is written,
/// and the rest is left to fault in when first used.
pub const MAX_TOUCHED_BYTES: usize = 32 << 20;

/// Writes the first `share` of an empty Vec's room once now, so that a
/// real-time thread filling it later does not take the first touch of
/// each page (a fault) instead.
fn touch<T: Clone>(vec: &mut Vec<T>, share: f64, value: T) {
    let frames = (vec.capacity() as f64 * share) as usize;
    vec.resize(frames, value);
    std::hint::black_box(&mut *vec);
    vec.clear();
}

/// The bytes a Vec has room for.
fn room<T>(vec: &Vec<T>) -> usize {
    vec.capacity() * std::mem::size_of::<T>()
}

/// Scales `samples` (interleaved) so the audio ramps down to nothing over
/// `fade_frames` before each run of lost frames and back up after it: a
/// gap then sounds like a gap rather than a click at each end.
pub fn fade_gaps(samples: &mut [f32], channels: usize, lost: &[bool], fade_frames: usize) {
    fade_within(samples, channels, lost, 0, fade_frames);
}

/// [`fade_gaps`] where `lost` starts `lead` frames before `samples` and
/// may run on past its end, so gaps just outside the block still shape it.
fn fade_within(samples: &mut [f32], channels: usize, lost: &[bool], lead: usize, fade: usize) {
    if fade == 0 {
        return;
    }
    let frames = samples.len() / channels;
    let mut scale = |index: usize, distance: usize| {
        if distance < fade && index >= lead && index - lead < frames {
            let gain = distance as f32 / fade as f32;
            let at = (index - lead) * channels;
            for sample in &mut samples[at..at + channels] {
                *sample *= gain;
            }
        }
    };
    // Frames since the last lost one, then frames until the next.
    let mut distance = fade;
    for (index, lost) in lost.iter().enumerate() {
        distance = if *lost { 0 } else { (distance + 1).min(fade) };
        scale(index, distance);
    }
    let mut distance = fade;
    for (index, lost) in lost.iter().enumerate().rev() {
        distance = if *lost { 0 } else { (distance + 1).min(fade) };
        if !*lost {
            scale(index, distance);
        }
    }
}

/// Loop natural frequency, rad/s. Slow enough that timing noise in the
/// callback does not turn into audible pitch movement.
const OMEGA: f64 = std::f64::consts::TAU * 0.1;
const KP: f64 = 2.0 * 0.707 * OMEGA;
const KI: f64 = OMEGA * OMEGA;
/// Time constant of the smoothing applied to the measured error, seconds.
const SMOOTHING_S: f64 = 0.25;
/// Largest rate correction: far beyond any real clock difference.
const MAX_CORRECTION: f64 = 1000e-6;
/// How much faster or slower than the stream a playout reads while it
/// changes its delay without a gap ([`Playout::glide`]): 0.05 %, 1 ms in
/// 2 s and under a cent of pitch.
pub const GLIDE_RATE: f64 = 500e-6;
/// An error this large is a discontinuity, not drift: jump instead of slew.
const RESYNC_S: f64 = 0.05;
/// An error this large is more than callback timing noise (under 1 ms
/// measured): it is left out of the loop, and if it lasts [`STEP_BLOCKS`]
/// blocks it is a step, jumped instead of steered out. Steered at the rate
/// limit, a 10 ms step takes 10 s, all of it 1000 ppm off pitch.
const STEP_S: f64 = 0.002;
const STEP_BLOCKS: u32 = 3;

/// Source frames of working space set aside up front, at the least.
const RESERVED_FRAMES: usize = 16_384;
/// The longest block, in output frames, that [`Playout::new`] sets space
/// aside for: `anyway-stream-audio`'s largest card block.
pub const MAX_BLOCK_FRAMES: usize = 8192;

#[derive(Debug, Clone, Copy, Default)]
/// Counters a [`Playout`] keeps, read with [`Playout::stats`].
#[non_exhaustive]
pub struct PlayoutStats {
    /// Times the read position was jumped to the target.
    pub resyncs: u64,
    /// Smoothed distance from the target, in stream frames.
    pub error_frames: f64,
    /// Read-rate correction in parts per million: how much faster the
    /// network's clock runs than the sound card's.
    pub correction_ppm: f64,
    /// Runs of lost audio played, each faded at its edges.
    pub gaps: u64,
    /// Stream frames still to go of a change of delay without a gap
    /// ([`Playout::glide`]): positive while the delay is still longer than
    /// it will be. In neither of the figures above.
    pub glide_frames: f64,
}

/// Which rule made a playout jump to its target (a counted resync).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResyncRule {
    /// The read position was more than 2 ms from the target for 3 blocks
    /// in a row: a step.
    Step,
    /// It was more than 50 ms from it at once: a jump.
    Jump,
    /// The host asked ([`Playout::resync`]): a stream re-anchored.
    Asked,
}

impl ResyncRule {
    /// A number for it, for passing between threads in an atomic: 1, 2, 3.
    pub fn code(self) -> u8 {
        match self {
            ResyncRule::Step => 1,
            ResyncRule::Jump => 2,
            ResyncRule::Asked => 3,
        }
    }

    /// The rule a [`ResyncRule::code`] stands for.
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(ResyncRule::Step),
            2 => Some(ResyncRule::Jump),
            3 => Some(ResyncRule::Asked),
            _ => None,
        }
    }
}

/// A counted resync: the rule that made it, and how far the read
/// position was from the target then, in seconds (0 when asked).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resync {
    /// The rule that made the resync.
    pub rule: ResyncRule,
    /// How far the read position was from the target, in seconds; 0 when the
    /// host asked.
    pub error_s: f64,
}

/// What one halfband stage made for the last block, by frame: which of
/// its frames are final, so that the next block may take them rather
/// than halve them again.
///
/// A halved frame is final when every source frame it was made from was
/// audio the source holds for good, and no frame within a fade's length
/// of those could still turn out lost (and so fade them): each was
/// before the source's newest frame, and not lost, when the block was
/// read (see [`FrameSource::newest`]). A frame halved from audio that had
/// not come, or near a gap, is made again by every block until it is
/// final; late audio filling a gap is therefore always used.
struct StageCache {
    /// The source frame the stage's first frame is centred on: stage `i`'s
    /// frames are `2^(i + 1)` source frames apart, on a grid of the
    /// stream's timestamps.
    first: u32,
    /// Whether each frame in `halved` is final.
    fin: Vec<bool>,
}

impl StageCache {
    /// Of `made` frames `spacing` source frames apart, the first centred
    /// on source frame `centre`: where in the last block's the first is,
    /// and how many from there on are final, in a row.
    fn kept(&self, centre: u32, spacing: u32, made: usize) -> (usize, usize) {
        let ahead = centre.wrapping_sub(self.first) as i32;
        if ahead < 0 || !(ahead as u32).is_multiple_of(spacing) {
            return (0, 0);
        }
        let from = (ahead as u32 / spacing) as usize;
        let kept = self.fin.get(from..).map_or(0, |fin| {
            fin.iter().take(made).take_while(|fin| **fin).count()
        });
        (from, kept)
    }
}

/// Reads a stream's frames out at a sound card's pace: resamples from the
/// stream's rate to the card's, steering its read rate to keep the read
/// position at a target on the media clock, and counts what it could not play
/// (see [`PlayoutStats`] and [`crate::delivery`]).
pub struct Playout {
    kernel: SincKernel,
    /// Halfbands ahead of the kernel, first to last: one per halving that
    /// leaves the source at least 44.1/48 of the output's rate (see
    /// [`Playout::new`]).
    stages: Vec<Halfband>,
    /// 2 to the number of stages: source frames per frame the kernel reads.
    factor: u32,
    /// The stages' delay, in source frames: how far past the last frame
    /// the kernel reads (and before the first) the source is read.
    delay: u32,
    /// What each stage produced for the block being rendered.
    halved: Vec<Vec<f32>>,
    /// For each stage, what its frames in `halved` are: kept for the next
    /// block where they are final (see [`StageCache`]).
    cache: Vec<StageCache>,
    /// Whether `cache` may be used by the next block: cleared by a jump,
    /// a restart or a resync.
    cache_usable: bool,
    /// The source's late frames and restarts when `cache` was made: if
    /// either moves, the cache is dropped.
    cache_late: u64,
    cache_restarts: u64,
    /// The source's newest frame and generation when `cache` was made.
    cache_newest: Option<u32>,
    cache_generation: Option<u64>,
    /// Scratch for finding the frames whose halving is final: running
    /// counts of frames that are not.
    unfinal: Vec<u32>,
    unfinal_too: Vec<u32>,
    /// Halved frames taken from the cache rather than halved again.
    #[cfg(test)]
    cache_hits: u64,
    channels: usize,
    stream_rate: f64,
    device_rate: f64,
    /// Read position: the timestamp of a whole frame plus a fraction.
    position: Option<(u32, f64)>,
    integral: f64,
    smoothed_error_s: f64,
    /// Stream frames the target is ahead of where the read position is to
    /// be now (see [`Playout::glide`]).
    glide: f64,
    /// Blocks in a row whose error was beyond [`STEP_S`].
    off_blocks: u32,
    block: Vec<f32>,
    /// Which of the frames around the block were lost.
    lost: Vec<bool>,
    /// The length of the ramp either side of lost audio: 1 ms.
    fade_frames: usize,
    /// The last frame looked at for the gap count, and whether it was
    /// lost.
    counted: Option<(u32, bool)>,
    stats: PlayoutStats,
    /// What each frame read for the block was.
    marks: Vec<FrameState>,
    accountant: Accountant,
    /// The next jump is to be counted as a resync (see [`Playout::resync`]).
    count_jump: bool,
    last_resync: Option<Resync>,
}

impl Playout {
    /// `stream_rate` is the rate of the source being read and `device_rate`
    /// the rate of the output being produced.
    ///
    /// A source is first halved, by one halfband filter for each halving
    /// that leaves it at least 44.1/48 of the output's rate: so a source
    /// at least about 1.84 times the output's (96 to 48 kHz once; 192 to 48 or
    /// 44.1 kHz twice; 88.2 to 48 kHz once, to 44.1 kHz; a 768 kHz
    /// capture card for a 44.1 kHz stream four times), and the
    /// [`SincKernel`] then reads the halved audio: its reach and slice
    /// ([`TAPS`], from frame `TAPS / 2 - 1`) are in those frames. That
    /// keeps the response flat to 20 kHz and what folds below it under
    /// -110 dBFS, which the kernel alone, at a low cutoff, does not (see
    /// [`Playout::reach_ahead`] for what it costs in look-ahead).
    ///
    /// Rendering never asks for memory for blocks of up to
    /// [`MAX_BLOCK_FRAMES`] output frames (see [`Playout::with_max_block`]).
    pub fn new(channels: usize, stream_rate: u32, device_rate: u32) -> Self {
        Self::with_max_block(channels, stream_rate, device_rate, MAX_BLOCK_FRAMES)
    }

    /// As [`Playout::new`], with room set aside for blocks of up to
    /// `max_block` output frames: a longer block grows the playout's
    /// buffers, a few allocations in that block, and none after for blocks
    /// up to its length.
    /// For a caller whose blocks are short and whose source is much faster
    /// than its output (a capture card at 768 kHz feeding a 44.1 kHz
    /// stream reads 17 source frames for each frame sent).
    pub fn with_max_block(
        channels: usize,
        stream_rate: u32,
        device_rate: u32,
        max_block: usize,
    ) -> Self {
        let mut stages = Vec::new();
        let mut rate = stream_rate as f64;
        // Halved while that leaves it at least 44.1/48 of the output's
        // rate: a 44.1 kHz family source for a 48 kHz family output (88.2
        // to 48 kHz) is halved to 44.1 kHz and read up from there, rather
        // than read down at a cutoff near 0.54, where the kernel alone
        // lets an alias through at -56 dBFS.
        while rate / 2.0 * 48_000.0 >= device_rate as f64 * 44_100.0 {
            stages.push(Halfband::for_rate(rate));
            rate /= 2.0;
        }
        let factor = 1u32 << stages.len();
        let delay: usize = stages
            .iter()
            .enumerate()
            .map(|(index, stage)| stage.half() << index)
            .sum();
        // The most frames the kernel reads for a block: its frames at the
        // fastest steered rate, a frame for the fraction, and the reach;
        // and the source frames and each stage's frames behind them.
        let step = rate / device_rate as f64 * (1.0 + MAX_CORRECTION + GLIDE_RATE);
        let kernel_frames = (max_block as f64 * step).ceil() as usize + 1 + TAPS;
        let needed = factor as usize * (kernel_frames - 1) + 2 * delay + 1;
        let source = needed.max(RESERVED_FRAMES);
        let mut halved = Vec::new();
        let mut cache = Vec::new();
        let mut frames = needed;
        for stage in &stages {
            frames = stage.output_frames(frames);
            halved.push(Vec::with_capacity(frames * channels));
            cache.push(StageCache {
                first: 0,
                fin: Vec::with_capacity(frames),
            });
        }
        let fade_frames = stream_rate as usize / 1000;
        let counts = match stages.is_empty() {
            true => 0,
            false => needed + 2 * fade_frames + 1,
        };
        let mut playout = Playout {
            kernel: SincKernel::for_source(rate, device_rate),
            stages,
            factor,
            delay: delay as u32,
            halved,
            cache,
            cache_usable: false,
            cache_late: 0,
            cache_restarts: 0,
            cache_newest: None,
            cache_generation: None,
            unfinal: Vec::with_capacity(counts),
            unfinal_too: Vec::with_capacity(counts),
            #[cfg(test)]
            cache_hits: 0,
            channels,
            stream_rate: stream_rate as f64,
            device_rate: device_rate as f64,
            position: None,
            integral: 0.0,
            smoothed_error_s: 0.0,
            glide: 0.0,
            off_blocks: 0,
            // Room for any block a sound card is likely to ask for, so
            // that rendering does not have to ask for memory.
            block: Vec::with_capacity(source * channels),
            lost: Vec::with_capacity(source + 2 * fade_frames),
            fade_frames,
            counted: None,
            stats: PlayoutStats::default(),
            marks: Vec::with_capacity(source),
            accountant: Accountant::new(device_rate as u64 / 50),
            count_jump: false,
            last_resync: None,
        };
        playout.touch();
        playout
    }

    /// The bytes of room its buffers have: what it writes once when made,
    /// up to [`MAX_TOUCHED_BYTES`].
    pub fn reserved_bytes(&self) -> usize {
        room(&self.block)
            + room(&self.lost)
            + room(&self.marks)
            + room(&self.unfinal)
            + room(&self.unfinal_too)
            + self.halved.iter().map(room).sum::<usize>()
            + self
                .cache
                .iter()
                .map(|stage| room(&stage.fin))
                .sum::<usize>()
    }

    /// Writes its buffers' room once (see [`touch`]), all of it or the
    /// same share of each up to [`MAX_TOUCHED_BYTES`]: the start of each
    /// is what small blocks use.
    fn touch(&mut self) {
        let share = (MAX_TOUCHED_BYTES as f64 / self.reserved_bytes().max(1) as f64).min(1.0);
        touch(&mut self.block, share, 0.0);
        touch(&mut self.lost, share, false);
        touch(&mut self.marks, share, FrameState::Audio);
        touch(&mut self.unfinal, share, 0);
        touch(&mut self.unfinal_too, share, 0);
        for halved in &mut self.halved {
            touch(halved, share, 0.0);
        }
        for stage in &mut self.cache {
            touch(&mut stage.fin, share, false);
        }
    }

    /// Counts runs of silence of `frames` device frames or more in
    /// [`crate::delivery::DeliveryCounts::long_runs`], instead of the
    /// default, 20 ms at the device's rate. It makes the playout a new
    /// [`DeliveryLog`]: call it before [`Playout::delivery`] and before
    /// rendering.
    pub fn with_long_run_threshold(mut self, frames: u64) -> Self {
        self.accountant = Accountant::new(frames);
        self
    }

    /// The last counted resync, and which rule made it (see
    /// [`ResyncRule`]), if there was one.
    pub fn last_resync(&self) -> Option<Resync> {
        self.last_resync
    }

    /// The counters so far.
    pub fn stats(&self) -> PlayoutStats {
        self.stats
    }

    /// Where this playout publishes what it hands to the card: every
    /// output frame counted once as audio or silence, and each run of
    /// silence (see [`crate::delivery`]). Readable from any thread.
    pub fn delivery(&self) -> Arc<DeliveryLog> {
        self.accountant.log()
    }

    /// Counts `frames` device frames that the caller plays as silence
    /// without rendering (while the card is being learned, or before there
    /// is a clock), the first due at the converter at `play_local_ns`.
    /// They belong to the run of silence under way, or begin one. Changes
    /// nothing about what is rendered next.
    pub fn deliver_silence(&mut self, frames: usize, play_local_ns: Option<i64>) {
        self.accountant.silent(frames as u64, None, play_local_ns);
        self.accountant.publish();
    }

    /// Counts `frames` device frames played as silence because playback is
    /// held (the stream's timestamps cannot be read: see [`crate::anchor`]),
    /// the first due at the converter at `play_local_ns`: a run of
    /// [`crate::delivery::SilenceCause::AwaitingDescription`] of their own.
    /// Nothing is read or steered, so nothing resyncs meanwhile.
    pub fn deliver_held(&mut self, frames: usize, play_local_ns: Option<i64>) {
        self.accountant.waiting(frames as u64, play_local_ns);
        self.accountant.publish();
    }

    /// As [`Playout::deliver_held`], held because the machine slept and
    /// the stream has not been checked against the clock since
    /// ([`crate::delivery::SilenceCause::Sleep`]).
    pub fn deliver_asleep(&mut self, frames: usize, play_local_ns: Option<i64>) {
        self.accountant.asleep(frames as u64, play_local_ns);
        self.accountant.publish();
    }

    /// As [`Playout::deliver_held`], held because the network interface
    /// the stream is received on is away
    /// ([`crate::delivery::SilenceCause::InterfaceAway`]).
    pub fn deliver_away(&mut self, frames: usize, play_local_ns: Option<i64>) {
        self.accountant.away(frames as u64, play_local_ns);
        self.accountant.publish();
    }

    /// Ends the run of silence under way, if one is, as
    /// [`crate::delivery::SilenceCause::Stopped`]: for a playout that is
    /// about to stop for good.
    pub fn end_silence(&mut self) {
        self.accountant.stop();
        self.accountant.publish();
    }

    /// Jumps to the next block's target instead of steering toward it,
    /// keeping the rate already learned. For a deliberate change of target,
    /// such as a raised link offset; not counted as a resync.
    pub fn restart(&mut self) {
        self.position = None;
        self.cache_usable = false;
    }

    /// Jumps to the next block's target, as [`Playout::restart`] does, and
    /// counts it as one resync: for a target known to have moved, such as
    /// a stream re-anchored on a new media clock offset.
    pub fn resync(&mut self) {
        self.position = None;
        self.count_jump = true;
        self.cache_usable = false;
    }

    /// Says that the targets from the next block on are `frames` stream
    /// frames later than they would have been (earlier, if negative): a
    /// delay made that much shorter (longer). The read position goes there
    /// by reading [`GLIDE_RATE`] fast (slow), 2 s for each millisecond, with
    /// no gap and no jump; the correction for the card's clock goes on
    /// beside it, undisturbed. Changes under way add up.
    ///
    /// Not for a delay that is too short already: audio is missing until it
    /// has grown, which [`Playout::restart`] does at once. A restart, a
    /// resync or a jump goes straight to the target and ends the glide.
    /// [`PlayoutStats::glide_frames`] is what is left of it.
    pub fn glide(&mut self, frames: i32) {
        self.glide += f64::from(frames);
        self.stats.glide_frames = self.glide;
    }

    /// The stream position of the next frame to be produced.
    pub fn position(&self) -> Option<(u32, f64)> {
        self.position
    }

    /// Stream frames past the read position that the next frames played
    /// need: what a caller adds to a card's delay and block for the frames
    /// a block needs, and what a frame must have arrived by. `TAPS / 2`
    /// (48) when the source is not halved; when it is (see
    /// [`Playout::new`]), the kernel's reach in halved frames and the
    /// halfbands' delay: 141 frames (1.47 ms) at 96 kHz to 48 or
    /// 44.1 kHz, 295 (1.54 ms) at 192 kHz to 48 or 44.1 kHz, 109
    /// (0.57 ms) at 192 kHz to 96 or 88.2 kHz, 177 (2.01 ms) at 88.2 kHz
    /// to 44.1 or 48 kHz, and 367 (2.08 ms) at 176.4 kHz to 44.1 or
    /// 48 kHz.
    ///
    /// A block reads up to `2^k - 1` stream frames more, for `k`
    /// halvings (15 at 768 kHz to 44.1 kHz), which no frame it plays
    /// uses: a ring's underrun count can include them when the newest
    /// frame is less than that past the reach.
    pub fn reach_ahead(&self) -> u32 {
        self.factor * (TAPS / 2) as u32 + self.delay
    }

    /// Fills `out` (interleaved, the stream's channel count) with the audio
    /// that belongs at `target`: the source position, as a whole frame and
    /// a fraction, that should be playing when this block's first frame is.
    pub fn render<S: FrameSource>(&mut self, source: &mut S, target: (u32, f64), out: &mut [f32]) {
        self.render_inner(source, target, out, None);
    }

    /// [`Playout::render`], told the local time ([`crate::net::local_now_ns`]'s
    /// clock) at which the block's first frame reaches the converter, so
    /// that each run of silence says when it began. Renders exactly the
    /// same audio.
    pub fn render_timed<S: FrameSource>(
        &mut self,
        source: &mut S,
        target: (u32, f64),
        out: &mut [f32],
        play_local_ns: i64,
    ) {
        self.render_inner(source, target, out, Some(play_local_ns));
    }

    fn render_inner<S: FrameSource>(
        &mut self,
        source: &mut S,
        target: (u32, f64),
        out: &mut [f32],
        play_local_ns: Option<i64>,
    ) {
        let channels = self.channels;
        let frames = out.len() / channels;
        if frames == 0 {
            return;
        }
        let block_s = frames as f64 / self.device_rate;
        self.accountant.set_restarts(source.restarts());
        self.accountant
            .set_arrived_late(source.arrived_late_frames());

        // How far the read position is from where it should be: where the
        // target is, but for what is left of a glide.
        let glide = self.glide;
        let error_s = self.position.map(|(whole, fraction)| {
            (target.0.wrapping_sub(whole) as i32 as f64 + (target.1 - fraction) - glide)
                / self.stream_rate
        });
        self.off_blocks = match error_s {
            Some(error_s) if error_s.abs() > STEP_S => self.off_blocks + 1,
            _ => 0,
        };
        let (whole, fraction) = match (self.position, error_s) {
            (Some(position), Some(error_s))
                if error_s.abs() <= RESYNC_S && self.off_blocks < STEP_BLOCKS =>
            {
                // An error beyond timing noise is not drift: keep it out of
                // the loop until it either goes away or proves a step.
                if self.off_blocks == 0 {
                    let blend = 1.0 - (-block_s / SMOOTHING_S).exp();
                    self.smoothed_error_s += (error_s - self.smoothed_error_s) * blend;
                }
                position
            }
            _ => {
                // First block, or the clock or stream jumped. The rate
                // already learned is still right, so keep it.
                let rule = match error_s {
                    Some(error_s) if error_s.abs() > RESYNC_S => Some(ResyncRule::Jump),
                    Some(_) => Some(ResyncRule::Step),
                    None if self.count_jump => Some(ResyncRule::Asked),
                    None => None,
                };
                if let Some(rule) = rule {
                    self.stats.resyncs += 1;
                    self.last_resync = Some(Resync {
                        rule,
                        error_s: error_s.unwrap_or(0.0),
                    });
                }
                self.off_blocks = 0;
                self.glide = 0.0;
                self.count_jump = false;
                self.cache_usable = false;
                self.accountant.jumped();
                self.smoothed_error_s = 0.0;
                self.counted = None;
                target
            }
        };

        self.integral = (self.integral + KI * self.smoothed_error_s * block_s)
            .clamp(-MAX_CORRECTION, MAX_CORRECTION);
        let correction =
            (KP * self.smoothed_error_s + self.integral).clamp(-MAX_CORRECTION, MAX_CORRECTION);
        let nominal = self.stream_rate / self.device_rate;
        // This block's part of a glide.
        let most = GLIDE_RATE * nominal * frames as f64;
        let part = self.glide.clamp(-most, most);
        self.glide -= part;
        let step = nominal * (1.0 + correction) + part / frames as f64;
        self.read(source, (whole, fraction), step, out, play_local_ns);
        self.accountant.publish();
        self.stats.error_frames = self.smoothed_error_s * self.stream_rate;
        self.stats.correction_ppm = correction * 1e6;
        self.stats.glide_frames = self.glide;
    }

    /// Renders `out` from `source`, reading from `(whole, fraction)` at
    /// `step` stream frames for each output frame, and moves the read
    /// position past it: everything a block does once the rate is set.
    fn read<S: FrameSource>(
        &mut self,
        source: &mut S,
        (whole, fraction): (u32, f64),
        step: f64,
        out: &mut [f32],
        play_local_ns: Option<i64>,
    ) {
        let channels = self.channels;
        let frames = out.len() / channels;

        // The frames the kernel reads, with its reach on either side, on
        // a grid of every `factor`th stream frame (by timestamp, so that a
        // jump never moves it); and the source frames behind them, with
        // the halfbands' delay on either side. With no halfbands the two
        // are the same.
        let factor = self.factor;
        let end = fraction + frames as f64 * step;
        let phase = whole % factor;
        let kernel_start = (phase as f64 + fraction) / factor as f64;
        let kernel_step = step / factor as f64;
        let kernel_end = kernel_start + frames as f64 * kernel_step;
        let kernel_frames = kernel_end.ceil() as usize + TAPS;
        let source_frames = factor as usize * (kernel_frames - 1) + 2 * self.delay as usize + 1;
        self.block.resize(source_frames * channels, 0.0);
        let first = whole
            .wrapping_sub(phase)
            .wrapping_sub(factor * (TAPS / 2 - 1) as u32)
            .wrapping_sub(self.delay);
        // Where the read position is in what is read.
        let ahead_of_first = whole.wrapping_sub(first) as usize;
        self.marks.resize(source_frames, FrameState::Audio);
        // Said before the read, not after: a packet stored while this
        // block is rendered (0.6 ms in a debug build) came after the
        // frames it plays were read, so after their time, and its
        // receiver must see that when it stores it. Said after, it was
        // played as silence and never counted as having come late.
        source.played_to(whole.wrapping_add(end.floor() as u32));
        // Asked before the read: a frame before it is held, or known
        // lost, by the time it is read.
        let (newest, generation) = match self.stages.is_empty() {
            true => (None, None),
            false => (source.newest(), source.generation()),
        };
        // The halved audio kept from the last block goes with a jump, a
        // restart, a resync, a source that cannot say what it holds, late
        // audio, a stream restart, audio held changed (the generation
        // moved), or the newest frame going back.
        // An odd generation is a change under way: nothing read now is
        // kept.
        let mut tells = newest.is_some() && generation.is_some_and(|g| g % 2 == 0);
        let mut usable = false;
        if tells {
            let late = source.arrived_late_frames();
            let restarts = source.restarts().0;
            let forward = match (self.cache_newest, newest) {
                (Some(was), Some(now)) => now.wrapping_sub(was) as i32 >= 0,
                _ => false,
            };
            usable = self.cache_usable
                && forward
                && generation == self.cache_generation
                && late == self.cache_late
                && restarts == self.cache_restarts;
            (self.cache_late, self.cache_restarts) = (late, restarts);
        }
        (self.cache_newest, self.cache_generation) = (newest, generation);
        self.cache_usable = tells;
        // Source frames only what is kept was halved from: not read again,
        // but for the marks of those played.
        let skip = match usable {
            true => {
                let half = self.stages[0].half();
                let made = self.stages[0].output_frames(source_frames);
                let centre = first.wrapping_add(half as u32);
                2 * self.cache[0].kept(centre, 2, made).1
            }
            false => 0,
        };
        source.read_frames_marked(
            first.wrapping_add(skip as u32),
            &mut self.block[skip * channels..],
            &mut self.marks[skip..],
        );

        // Lost audio, looked for a fade's length either side of what was
        // read so that a gap just before or after this block still ramps.
        let fade = self.fade_frames;
        self.lost.resize(source_frames + 2 * fade, false);
        source.lost_frames(first.wrapping_sub(fade as u32), &mut self.lost);
        // Audio held changed while it was read: this block halves afresh
        // all it reads, keeps nothing, and the next starts afresh.
        if tells && source.generation() != generation {
            if skip > 0 {
                source.read_frames_marked(
                    first,
                    &mut self.block[..skip * channels],
                    &mut self.marks[..skip],
                );
            }
            (tells, usable, self.cache_usable) = (false, false, false);
        } else {
            // The played frames that are kept (not read again) are audio:
            // kept halved frames are made only of audio, and the check
            // just made shows none of it changed. Not read: a change after
            // the check must not mark as silence what this block plays,
            // and a block read again counts each underrun once.
            let played = ahead_of_first..(ahead_of_first + end.floor() as usize + 1).min(skip);
            if !played.is_empty() {
                self.marks[played].fill(FrameState::Audio);
            }
        }
        if self.lost.contains(&true) {
            fade_within(&mut self.block, channels, &self.lost, fade, fade);
        }
        // Count each run once, over the frames this block moves past.
        // After a jump, from the kernel's own reach behind the read
        // position (as with no halving), not from the further-back frames
        // only the halfbands read.
        let passed = end.floor() as usize + ahead_of_first;
        let from = match self.counted {
            Some(_) => 0,
            None => ahead_of_first - (TAPS / 2 - 1),
        };
        for (index, lost) in self.lost[fade + from..fade + passed].iter().enumerate() {
            let at = first.wrapping_add((from + index) as u32);
            match self.counted {
                Some((last, _)) if at.wrapping_sub(last) as i32 <= 0 => {}
                counted => {
                    if *lost && !counted.is_some_and(|(_, was_lost)| was_lost) {
                        self.stats.gaps += 1;
                    }
                    self.counted = Some((at, *lost));
                }
            }
        }

        // Halved, stage by stage, into what the kernel reads.
        if !self.stages.is_empty() {
            self.halve(first, newest.filter(|_| tells), usable);
        }
        let input = self.halved.last().unwrap_or(&self.block);
        debug_assert_eq!(input.len(), kernel_frames * channels);
        for (index, frame) in out.chunks_exact_mut(channels).enumerate() {
            let at = kernel_start + index as f64 * kernel_step;
            let base = at.floor();
            let source = &input[base as usize * channels..];
            self.kernel.interpolate(source, channels, at - base, frame);
        }

        // What was played, frame by frame: each output frame is what the
        // stream frame at (or just before) its read position was. Nearly
        // every block is all audio, with no silence to end, and is counted
        // in one step.
        let last = (fraction + (frames - 1) as f64 * step).floor() as usize;
        let read = &self.marks[ahead_of_first..=ahead_of_first + last];
        let all_audio = read.iter().all(|mark| *mark == FrameState::Audio);
        #[cfg(test)]
        let all_audio = all_audio && !self.kernel.as_before;
        let counted = all_audio
            && self
                .accountant
                .audio_run(frames as u64, whole.wrapping_add(last as u32));
        if !counted {
            for index in 0..frames {
                let at = fraction + index as f64 * step;
                let base = at.floor() as usize;
                let media = whole.wrapping_add(base as u32);
                match self.marks[base + ahead_of_first] {
                    FrameState::Audio => {
                        let arrivals = match self.accountant.open_range() {
                            Some((from, end)) => source.arrivals(from, end.wrapping_sub(from)),
                            None => None,
                        };
                        self.accountant.audio(media, arrivals);
                    }
                    _ => {
                        // The time is wanted only by a run's first frame.
                        let local_ns = match self.accountant.in_silence() {
                            true => None,
                            false => play_local_ns.map(|ns| {
                                ns + (index as f64 * 1e9 / self.device_rate).round() as i64
                            }),
                        };
                        self.accountant.silent(1, Some(media), local_ns);
                    }
                }
            }
        }

        self.position = Some((whole.wrapping_add(end.floor() as u32), end - end.floor()));
    }

    /// Halves `block` (read from `first`) through every stage into
    /// `halved`, taking from the last block's what is final (see
    /// [`StageCache`]) and halving only the rest.
    fn halve(&mut self, first: u32, newest: Option<u32>, usable: bool) {
        let channels = self.channels;
        let fade = self.fade_frames;
        let frames = self.block.len() / channels;

        // Running counts of source frames that are not final: around the
        // block (a fade's length either side), those that might yet fade
        // what is near them; then, within it, those that are not audio or
        // are near one of those.
        if let Some(newest) = newest {
            let held = |at: u32| newest.wrapping_sub(at) as i32 > 0;
            let around = first.wrapping_sub(fade as u32);
            self.unfinal.clear();
            self.unfinal.push(0);
            let mut count = 0;
            for (index, lost) in self.lost.iter().enumerate() {
                count += (*lost || !held(around.wrapping_add(index as u32))) as u32;
                self.unfinal.push(count);
            }
            self.unfinal_too.clear();
            self.unfinal_too.push(0);
            let mut count = 0;
            for (index, mark) in self.marks.iter().enumerate() {
                let near = self.unfinal[index + 2 * fade + 1] - self.unfinal[index];
                let at = first.wrapping_add(index as u32);
                count += (*mark != FrameState::Audio || !held(at) || near > 0) as u32;
                self.unfinal_too.push(count);
            }
        }

        let mut centre = first;
        let mut input_frames = frames;
        for index in 0..self.stages.len() {
            let stage = &self.stages[index];
            let half = stage.half();
            let span = 2 * half + 1;
            let spacing = 2u32 << index;
            centre = centre.wrapping_add((half as u32) << index);
            let made = stage.output_frames(input_frames);
            let (before, rest) = self.halved.split_at_mut(index);
            let buffer = &mut rest[0];
            let cache = &mut self.cache[index];

            // What the last block made that this one can take, moved to
            // the start.
            let (from, kept) = match usable {
                true => cache.kept(centre, spacing, made),
                false => (0, 0),
            };
            buffer.copy_within(from * channels..(from + kept) * channels, 0);
            buffer.resize(made * channels, 0.0);
            #[cfg(test)]
            {
                self.cache_hits += kept as u64;
            }
            let source = match index {
                0 => &self.block[..],
                _ => &before[index - 1][..],
            };
            stage.decimate_from(source, channels, buffer, kept);

            // Which of its frames are final: those kept, and those whose
            // input frames all are. The counts for the next stage replace
            // this one's.
            cache.first = centre;
            cache.fin.clear();
            match newest {
                None => cache.fin.resize(made, false),
                Some(_) => {
                    let counts = &self.unfinal_too;
                    cache.fin.resize(kept, true);
                    cache
                        .fin
                        .extend((kept..made).map(|j| counts[2 * j + span] == counts[2 * j]));
                    self.unfinal_too.clear();
                    self.unfinal_too.push(0);
                    let mut count = 0;
                    for fin in &cache.fin {
                        count += !*fin as u32;
                        self.unfinal_too.push(count);
                    }
                }
            }
            input_frames = made;
        }
    }

    /// [`Playout::read`] at a fixed `step`, with no steering, from the
    /// read position the last block left (or `start` for the first): for
    /// measuring the resampler at an exact ratio.
    #[cfg(test)]
    pub(crate) fn read_at_step<S: FrameSource>(
        &mut self,
        source: &mut S,
        start: (u32, f64),
        step: f64,
        out: &mut [f32],
    ) {
        let at = self.position.unwrap_or(start);
        self.read(source, at, step, out, None);
    }
}

/// How long the card is listened to before playing: long enough to see
/// its first blocks, which can play sooner than the rest.
const SETTLE_MS: u32 = 200;
/// Room left above what the card needs when an offset has to be raised:
/// enough for a packet's transit on a local network.
const HEADROOM_MS: u32 = 2;
/// Late audio raises the offset once it has lasted this long with the
/// stream still arriving.
const LATE_MS: u32 = 20;
/// No offset is raised beyond this on a card that needs at most 100 ms (its
/// own delay, its block and the resampler's reach together); the receiver's
/// buffer holds twice it. A slower card (Bluetooth, AirPlay) has the rest of
/// what it needs on top, up to 5 s: it asks that much sooner for what it
/// plays, so the buffer has to hold no more for it. That part is counted
/// once it has lasted for 200 ms, and goes when the card has needed less for
/// a second.
pub const MAX_OFFSET_MS: u32 = 250;
/// How much of an offset's ceiling is for the card, and the most a card is
/// taken to need.
const CARD_SHARE_MS: u32 = 100;
const MAX_CARD_MS: u32 = 5_000;
/// How much less a slow card has to need for its part to come down, and for
/// how long: at once ([`SETTLE_MS`]) where the buffer can't hold what is
/// asked for meanwhile.
const LESS_MS: u32 = 50;
const LESS_FOR_MS: u32 = 1_000;
/// The same for an offset that is told how late packets run, which is
/// what a receiver on Wi-Fi uses: stalls of 300 to 640 ms were measured
/// there. The receiver's buffer must hold twice it. A slow card's delay is
/// on top, as for [`MAX_OFFSET_MS`].
pub const MAX_TOLD_OFFSET_MS: u32 = 500;
/// What is allowed beyond the latest packets seen.
const SPARE_MS: u32 = 5;
/// After a discontinuity (see [`LinkOffset::discontinuity`]), late audio
/// raises nothing for this long: what the blocks see then is the jump,
/// not the network.
const HOLD_MS: u32 = 500;

/// `ms` milliseconds in frames at `sample_rate`, to the nearest frame: a
/// whole time at any rate, 44.1 kHz's included (whose millisecond is not
/// a whole number of frames).
fn ms_frames(ms: u32, sample_rate: u32) -> u32 {
    ((u64::from(ms) * u64::from(sample_rate) + 500) / 1000) as u32
}

/// The link offset: how far behind the network clock audio leaves the
/// sound card, in stream frames.
///
/// It must cover the card's own delay (from asking for a block to playing
/// it), the block, and the network. When it does not, the frames a block
/// needs have not arrived and part of every block is played as silence:
/// a tone comes out chopped at the block rate. So the offset is raised as
/// soon as the card's delay or late audio shows it is short, and each raise
/// asks the caller to [`Playout::restart`] once rather than play partial
/// blocks. It comes down only when told to ([`LinkOffset::lower_network`]),
/// which needs no restart.
#[derive(Debug, Clone)]
pub struct LinkOffset {
    frames: u32,
    /// Added to the card's delay to make an automatic offset; `None` when
    /// the offset was chosen.
    network: Option<u32>,
    settle_left: u32,
    settle_need: u32,
    /// The most the card has needed, settling included.
    card_most: u32,
    /// Stream frames the delay is still longer than `frames` (shorter, if
    /// negative) while a glide is under way: see [`LinkOffset::glide_left`].
    gliding: i32,
    /// What a raise adds to that glide, for the caller to take.
    glide_more: i32,
    headroom: u32,
    ceiling: u32,
    raises: u32,
    late: Late,
    late_window: u32,
    /// Allowed beyond the latest packets seen (see
    /// [`LinkOffset::cover_network`]).
    spare: u32,
    /// Whether lateness is told rather than judged from late audio.
    told: bool,
    /// Whether the network's allowance is fixed when the card is learned:
    /// neither late audio nor lateness told raises it (see
    /// [`LinkOffset::redundant`]).
    fixed_network: bool,
    /// Stream frames of blocks still to pass before late audio counts
    /// again, after a discontinuity.
    hold_left: u32,
    /// The last raise from late audio: the offset before it, and the
    /// stream frames of blocks played since.
    last_late_raise: Option<(u32, u32)>,
    hold_window: u32,
    /// The worst of the runs of late audio, since last taken, that were
    /// too late for any offset (see [`LinkOffset::take_beyond_ceiling`]).
    beyond_ceiling: u32,
    /// Windows of late audio in a row that were beyond the ceiling.
    beyond_streak: u32,
    /// The sample rate it was built for, in frames per second.
    sample_rate: u32,
    /// What it was made with, for one that was chosen.
    chosen: u32,
    slow: SlowCard,
    short: Short,
}

/// Whether the card and the packets together need more than the offset, of
/// one told how late packets run: the card may have become slower since the
/// network's part was added to it.
#[derive(Debug, Clone, Copy, Default)]
struct Short {
    /// How late packets run, as last told.
    late: u32,
    /// What the card needed for the last two blocks, the newer first.
    card: (u32, u32),
    /// Stream frames of blocks that needed more, less a quarter of those
    /// that did not, and the two of them whose card needed the most.
    blocks: u32,
    most_two: (u32, u32),
}

/// What a card needs beyond its share of the ceiling, weighed block by
/// block: a single block that says otherwise changes nothing.
#[derive(Debug, Clone, Copy, Default)]
struct SlowCard {
    /// What is allowed for it now.
    beyond: u32,
    /// Stream frames of blocks that needed more, less those that did not,
    /// and the two that needed the most.
    more_for: u32,
    most_two: (u32, u32),
    /// Stream frames of blocks in a row that needed clearly less, and the
    /// most any of them needed.
    less_for: u32,
    less_most: u32,
}

/// The run of late blocks being weighed by [`LinkOffset::after_block`].
#[derive(Debug, Clone, Copy, Default)]
struct Late {
    /// Stream frames the blocks covered.
    blocks: u32,
    /// Stream frames that arrived while they played.
    arrived: u32,
    /// The furthest any of them was behind, in frames.
    worst: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// What [`LinkOffset`] says to do with the next block.
pub enum OffsetStep {
    /// Still learning the card: play silence.
    Settling,
    /// Play at [`LinkOffset::frames`]; `raised` asks for a
    /// [`Playout::restart`].
    Play {
        /// True if the offset was just raised: the caller restarts the playout.
        raised: bool,
    },
}

impl LinkOffset {
    /// For how many milliseconds of its frames a new offset says
    /// [`OffsetStep::Settling`], learning the card: nothing of it is heard
    /// before, and it may be in the very block that ends them. Less by what
    /// it is told of the card beforehand ([`LinkOffset::card_was`]), so it
    /// does not say how long a feed of a mixer is silent: that depends on how
    /// long its card has run.
    pub const SETTLES_MS: u32 = SETTLE_MS;

    /// The card's delay, as learned while settling, plus `network_frames`
    /// for the audio's trip.
    pub fn automatic(sample_rate: u32, network_frames: u32) -> Self {
        Self::new(sample_rate, 0, Some(network_frames))
    }

    /// As [`LinkOffset::automatic`], for a caller that will say how late
    /// packets run (see [`LinkOffset::cover_network`]): late audio then
    /// raises nothing by itself.
    pub fn told(sample_rate: u32, network_frames: u32) -> Self {
        LinkOffset {
            told: true,
            ceiling: ms_frames(MAX_TOLD_OFFSET_MS, sample_rate),
            ..Self::automatic(sample_rate, network_frames)
        }
    }

    /// For a stream received on two or more legs (SMPTE ST 2022-7): as
    /// [`LinkOffset::automatic`], the card's delay plus `network_frames`,
    /// which should cover the faster leg's trip and the receiver class's
    /// bound on the difference between the legs
    /// ([`crate::receive_session::RedundancyOptions::network_allowance_ms`]),
    /// and no more than `ceiling_frames` in all (on a slow card more: see
    /// [`MAX_OFFSET_MS`]). The network's part is
    /// fixed once the card is learned: late audio raises nothing, nor does
    /// [`LinkOffset::cover_network`]. Late audio there shows only once
    /// every leg is late, by when a raise (and the restart it asks for)
    /// would be the very gap the second leg is there to prevent
    /// (ST 2022-7:2019 clause 7: the delay is set at the start). The
    /// card's own delay still raises it, as for any offset.
    pub fn redundant(sample_rate: u32, network_frames: u32, ceiling_frames: u32) -> Self {
        LinkOffset {
            fixed_network: true,
            ceiling: ceiling_frames,
            ..Self::automatic(sample_rate, network_frames)
        }
    }

    /// The offset given, raised only if the card cannot meet it.
    pub fn fixed(sample_rate: u32, frames: u32) -> Self {
        Self::new(sample_rate, frames, None)
    }

    fn new(sample_rate: u32, frames: u32, network: Option<u32>) -> Self {
        let ms = |ms: u32| ms_frames(ms, sample_rate);
        LinkOffset {
            frames,
            network,
            settle_left: ms(SETTLE_MS),
            settle_need: 0,
            card_most: 0,
            gliding: 0,
            glide_more: 0,
            headroom: ms(HEADROOM_MS),
            ceiling: ms(MAX_OFFSET_MS),
            raises: 0,
            late: Late::default(),
            late_window: ms(LATE_MS),
            spare: ms(SPARE_MS),
            told: false,
            fixed_network: false,
            hold_left: 0,
            last_late_raise: None,
            hold_window: ms(HOLD_MS),
            beyond_ceiling: 0,
            beyond_streak: 0,
            sample_rate,
            chosen: frames,
            slow: SlowCard::default(),
            short: Short::default(),
        }
    }

    /// The offset now, in frames at the sample rate the [`LinkOffset`] was built
    /// with. It is raised when the card cannot meet it, and lowered only by
    /// [`LinkOffset::lower_network`] and [`LinkOffset::discontinuity`].
    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// Times the offset was raised after it was set.
    pub fn raises(&self) -> u32 {
        self.raises
    }

    /// What the card needed for a block before this offset's first one, as
    /// [`LinkOffset::before_block`] takes it: told these, the oldest first,
    /// it goes on as if it had been there. What is left of the time it
    /// listens for ([`LinkOffset::SETTLES_MS`]) it listens itself, the first
    /// block it plays at least. Nothing once it plays.
    pub fn card_was(&mut self, card_frames: u32, block_frames: u32) {
        if self.settle_left == 0 {
            return;
        }
        let block = block_frames.max(1);
        self.card_most = self.card_most.max(card_frames);
        self.short.card = (card_frames, self.short.card.0);
        self.weigh_card(card_frames, block);
        self.settle_need = self.settle_need.max(card_frames);
        self.settle_left = self.settle_left.saturating_sub(block).max(1);
    }

    /// Before each block. `card_frames` is what the card needs, in stream
    /// frames: its delay from this request to playing the block's first
    /// frame, the block, and the resampler's reach ahead. `block_frames` is
    /// the block's length in stream frames.
    pub fn before_block(&mut self, card_frames: u32, block_frames: u32) -> OffsetStep {
        self.card_most = self.card_most.max(card_frames);
        self.short.card = (card_frames, self.short.card.0);
        let lowered = self.weigh_card(card_frames, block_frames.max(1));
        if self.settle_left > 0 {
            self.settle_need = self.settle_need.max(card_frames);
            self.settle_left = self.settle_left.saturating_sub(block_frames.max(1));
            if self.settle_left > 0 {
                return OffsetStep::Settling;
            }
            match self.network {
                Some(network) => self.frames = self.settle_need + network,
                None => {
                    if self.settle_need + self.headroom > self.frames {
                        self.frames = self.settle_need + self.headroom;
                        self.raises += 1;
                    }
                }
            }
            self.frames = self.frames.min(self.most());
            return OffsetStep::Play { raised: false };
        }
        if lowered {
            // The playout goes on nearer to now, as after a raise.
            return OffsetStep::Play { raised: true };
        }
        let enough = card_frames + self.headroom;
        if enough > self.frames {
            let more = self.network.unwrap_or(self.headroom);
            return OffsetStep::Play {
                raised: self.raise_to(card_frames + more, enough),
            };
        }
        // On the way up, and the card can't wait for it.
        let raised = self.gliding < 0 && enough > self.now();
        if raised {
            self.gliding = 0;
        }
        OffsetStep::Play {
            raised: raised || self.cover_both(card_frames, block_frames.max(1)),
        }
    }

    /// Raises an offset too short for a card that has become slower since
    /// it was learned and packets as late as told, together: after 20 ms
    /// (`LATE_MS`) of blocks, two at least, by the second worst of them, so
    /// that one odd block changes nothing. Returns whether the caller
    /// restarts for it.
    fn cover_both(&mut self, card: u32, block: u32) -> bool {
        let there = self.frames.min(self.now());
        let late = self.short.late;
        let short = &mut self.short;
        if late == 0 || card.saturating_add(late) <= there {
            short.blocks = short.blocks.saturating_sub(block.div_ceil(4));
            if short.blocks == 0 {
                short.most_two = (0, 0);
            }
            return false;
        }
        let (most, second) = short.most_two;
        short.most_two = (most.max(card), second.max(card.min(most)));
        short.blocks = short.blocks.saturating_add(block);
        let card = short.most_two.1;
        if short.blocks < self.late_window || card == 0 {
            return false;
        }
        (short.blocks, short.most_two) = (0, (0, 0));
        let enough = card.saturating_add(late);
        if enough <= self.frames {
            // Enough at the end of a glide up, which can't be waited for.
            let waits = enough > self.now();
            if waits {
                (self.gliding, self.glide_more) = (0, 0);
            }
            return waits;
        }
        let network = self.network.unwrap_or(0).max(late);
        self.raise_to(card.saturating_add(network), enough)
    }

    /// What the card needs, for adding the network's part to: what it needed
    /// while it was learned, or for both of the last two blocks if more.
    fn card_need(&self) -> u32 {
        let (last, before) = self.short.card;
        self.settle_need.max(last.min(before))
    }

    /// After each block: by how many frames the newest audio was ahead of
    /// the last frame the block needed. Negative means part of the block
    /// was silence. Returns whether the offset was raised.
    ///
    /// `arrived_frames` is how far the newest audio moved on since the
    /// block before, and `block_frames` the block's length, both in stream
    /// frames. Late audio counts against the offset only while the stream
    /// keeps arriving: a stream that has stopped, or a burst of lost
    /// packets, is late however large the offset, and raising for it would
    /// leave playout needlessly far behind for good. So the offset is
    /// raised after 20 ms (`LATE_MS`) of blocks that were all late and through
    /// which audio arrived at close to its usual rate, by the worst of them.
    ///
    /// Not every late block is lateness. Nothing is raised for blocks
    /// within 500 ms after a [`LinkOffset::discontinuity`]; nor for a run
    /// in which more than twice the audio it played arrived (a backlog
    /// emptied all at once after a stall: that lateness was the stall's,
    /// and is over); nor for one whose worst was beyond the ceiling (no
    /// offset could cover it: see [`LinkOffset::take_beyond_ceiling`]).
    pub fn after_block(
        &mut self,
        margin_frames: i32,
        arrived_frames: u32,
        block_frames: u32,
    ) -> bool {
        if let Some((_, since)) = &mut self.last_late_raise {
            *since = since.saturating_add(block_frames.max(1));
        }
        if self.hold_left > 0 {
            self.hold_left = self.hold_left.saturating_sub(block_frames.max(1));
            self.late = Late::default();
            return false;
        }
        if margin_frames >= 0 || self.settle_left > 0 || self.told || self.fixed_network {
            self.late = Late::default();
            self.beyond_streak = 0;
            return false;
        }
        self.late.blocks += block_frames.max(1);
        self.late.arrived = self.late.arrived.saturating_add(arrived_frames);
        self.late.worst = self.late.worst.max(margin_frames.unsigned_abs());
        if self.late.blocks < self.late_window {
            return false;
        }
        let late = std::mem::take(&mut self.late);
        // At least three quarters of the audio these blocks played arrived
        // while they did, and not more than twice of it.
        if (late.arrived as u64) * 4 < (late.blocks as u64) * 3
            || late.arrived as u64 > 2 * late.blocks as u64
        {
            self.beyond_streak = 0;
            return false;
        }
        if late.worst > self.ceiling {
            // Steady, but later than any offset: said (from the second
            // window in a row: one alone is the tail of a stall), not
            // covered.
            self.beyond_streak += 1;
            if self.beyond_streak >= 2 {
                self.beyond_ceiling = self.beyond_ceiling.max(late.worst);
            }
            return false;
        }
        self.beyond_streak = 0;
        let before = self.frames;
        // Late at the delay there is now, a glide's included: only a restart
        // helps.
        let needed = self.now().max(self.frames) + late.worst + self.headroom;
        let raised = self.raise_to(needed, needed);
        if raised {
            self.last_late_raise = Some((before, 0));
        }
        raised
    }

    /// Tells the offset that the stream or its timing jumped: the sender
    /// restarted, or the stream was held and re-anchored (see
    /// [`crate::anchor`]). `interval_frames` is how long the jump took,
    /// in stream frames played: the stall before a restart's first packet,
    /// or the time held. Late audio is not weighed for the next 500 ms,
    /// and a raise from late audio whose run ended within that interval
    /// is undone: it was made from the jump. A raise from before it is
    /// kept, as are raises for the card's delay and for lateness told (see
    /// [`LinkOffset::cover_network`]). Returns whether the offset came
    /// down.
    pub fn discontinuity(&mut self, interval_frames: u32) -> bool {
        self.late = Late::default();
        self.hold_left = self.hold_window;
        match self.last_late_raise {
            Some((before, since)) if since <= interval_frames && before < self.frames => {
                self.last_late_raise = None;
                self.frames = before;
                true
            }
            _ => false,
        }
    }

    /// The worst lateness, in frames, of the runs of late audio since last
    /// asked that kept arriving but were later than the ceiling, so that no
    /// offset could cover them; `None` if there were none. Their audio
    /// plays as silence, counted as late (see
    /// [`crate::delivery::SilenceCause::Late`]); this is for saying why.
    pub fn take_beyond_ceiling(&mut self) -> Option<u32> {
        (self.beyond_ceiling > 0).then(|| std::mem::take(&mut self.beyond_ceiling))
    }

    /// Told how late packets have been running, in frames (see
    /// [`crate::stream_clock::StreamClock::lateness_ns`]): an automatic
    /// offset that allows the network less grows to allow that much and
    /// 5 ms more. Late
    /// audio alone cannot show this when packets come in bunches, since
    /// nothing arrives while a block waits. A card that has become slower
    /// since it was learned, or becomes so later, has this on top of what it
    /// needs then. Returns whether the offset was raised.
    pub fn cover_network(&mut self, late_frames: u32) -> bool {
        let Some(network) = self.network.filter(|_| !self.fixed_network) else {
            return false;
        };
        self.short.late = late_frames;
        // Only once what is allowed has been outrun, and then with room,
        // so that a figure creeping up does not mean a raise each time.
        if late_frames <= network {
            return false;
        }
        let needed = late_frames + self.spare;
        self.network = Some(needed);
        // While the card is still being learned, the offset is yet to be
        // set and will take this into account.
        let enough = self.card_most + late_frames;
        self.settle_left == 0 && self.raise_to(self.card_need() + needed, enough)
    }

    /// Allows the network `network_frames` from now on, if that makes the
    /// offset shorter, and returns by how many frames it did: the caller
    /// hands them to [`Playout::glide`], and the delay comes down with no
    /// gap. Raises made for late audio come down with it. As
    /// [`LinkOffset::can_lower`] by all it says.
    pub fn lower_network(&mut self, network_frames: u32, late_frames: u32) -> u32 {
        let down = self.can_lower(network_frames, late_frames);
        self.lower_by(down);
        if let Some(network) = self.network.filter(|_| self.settle_left > 0) {
            self.network = Some(network.min(self.needed(network_frames, late_frames)));
        }
        down
    }

    /// By how many frames the offset could come down if the network were
    /// allowed `network_frames`.
    ///
    /// It stays long enough for what is known: the most the card has
    /// needed and 2 ms, and packets running `late_frames` late (as told to
    /// [`LinkOffset::cover_network`]) and 5 ms. 0 while the card is still
    /// being learned, and for a fixed offset ([`LinkOffset::fixed`]) or a
    /// redundant one ([`LinkOffset::redundant`]).
    pub fn can_lower(&self, network_frames: u32, late_frames: u32) -> u32 {
        if self.network.is_none() || self.fixed_network || self.settle_left > 0 {
            return 0;
        }
        let needed = self.needed(network_frames, late_frames);
        let frames = self.card_most.saturating_add(needed);
        self.frames.saturating_sub(frames)
    }

    fn needed(&self, network_frames: u32, late_frames: u32) -> u32 {
        let needed = match late_frames {
            0 => network_frames,
            late => network_frames.max(late.saturating_add(self.spare)),
        };
        needed.max(self.headroom)
    }

    /// Lowers the offset by `frames`, no more than
    /// [`LinkOffset::can_lower`] said: for feeds that come down together,
    /// each by what all of them can. The caller hands them to
    /// [`Playout::glide`]. Should the card or the network then need more,
    /// it is raised as ever.
    pub fn lower_by(&mut self, frames: u32) {
        if frames == 0 {
            return;
        }
        self.frames = self.frames.saturating_sub(frames);
        let left = self.frames.saturating_sub(self.card_most);
        self.network = self.network.map(|network| network.min(left));
        self.gliding = self.gliding.saturating_add(frames as i32);
        self.late = Late::default();
        self.last_late_raise = None;
    }

    /// Told before each block how much of a glide is left
    /// ([`PlayoutStats::glide_frames`]), so that a raise knows the delay
    /// there is now. A raise that this delay already covers asks for no
    /// restart: only the glide's end moves ([`LinkOffset::take_glide`]).
    pub fn glide_left(&mut self, frames: f64) {
        self.gliding = frames.floor() as i32;
    }

    /// What to hand to [`Playout::glide`] for a raise made during a glide
    /// that asked for no restart; 0 for none.
    pub fn take_glide(&mut self) -> i32 {
        std::mem::take(&mut self.glide_more)
    }

    /// The most the offset may be: the ceiling, and what a slow card needs
    /// beyond its share of it.
    fn most(&self) -> u32 {
        self.ceiling.saturating_add(self.slow.beyond)
    }

    /// Weighs what the card needs for this block ([`SlowCard`]). Returns
    /// whether the offset came down, for a card that needs less than it did.
    fn weigh_card(&mut self, card: u32, block: u32) -> bool {
        let ms = |ms| ms_frames(ms, self.sample_rate);
        let share = ms(CARD_SHARE_MS);
        let card = card.min(ms(MAX_CARD_MS));
        let slow = &mut self.slow;
        if card > share + slow.beyond {
            slow.more_for = slow.more_for.saturating_add(block);
            let (most, second) = slow.most_two;
            slow.most_two = (most.max(card), second.max(card.min(most)));
        } else {
            slow.more_for = slow.more_for.saturating_sub(block);
            if slow.more_for == 0 {
                slow.most_two = (0, 0);
            }
        }
        // Half of the time it is listened to, for the offset it begins with.
        let begins = self.settle_left > 0 && self.settle_left <= block;
        let long = if begins { SETTLE_MS / 2 } else { SETTLE_MS };
        if slow.more_for >= ms(long) && slow.most_two.1 > 0 {
            slow.beyond = slow.most_two.1 - share;
            (slow.more_for, slow.most_two) = (0, (0, 0));
        }
        if self.settle_left > 0 || card + ms(LESS_MS) > share + slow.beyond {
            (slow.less_for, slow.less_most) = (0, 0);
            return false;
        }
        slow.less_for = slow.less_for.saturating_add(block);
        slow.less_most = slow.less_most.max(card);
        // What is asked for is older than the buffer is made for.
        let too_old = self.frames.saturating_sub(slow.less_most) > self.ceiling;
        let long = if too_old { SETTLE_MS } else { LESS_FOR_MS };
        if slow.beyond == 0 || slow.less_for < ms(long) {
            return false;
        }
        let card = slow.less_most;
        let cut = slow.beyond - card.saturating_sub(share);
        slow.beyond -= cut;
        (slow.less_for, slow.less_most) = (0, 0);
        (self.card_most, self.settle_need) = (card, self.settle_need.min(card));
        let least = match self.network {
            Some(network) => card + network,
            None => self.chosen.max(card + self.headroom),
        };
        let frames = match self.network {
            Some(_) => self.frames.saturating_sub(cut).max(least),
            None => least,
        };
        self.frames = frames.min(self.frames).min(self.most());
        (self.gliding, self.glide_more) = (0, 0);
        self.late = Late::default();
        self.last_late_raise = None;
        true
    }

    /// The delay now, a glide's part included.
    fn now(&self) -> u32 {
        self.frames.saturating_add_signed(self.gliding)
    }

    /// Told how the stream is timed now (see
    /// [`crate::clock::ClockSource::stream_timed`]), so that an offset
    /// made for one timing plays a stream retimed to the other as one
    /// made for it would. Timed from its own packets, an automatic offset
    /// becomes a told one ([`LinkOffset::told`]): it allows the network at
    /// least [`STREAM_ALLOWANCE_MS`] (60 ms), late audio no longer raises
    /// it, and its ceiling is [`MAX_TOLD_OFFSET_MS`]. Timed by PTP again, a
    /// told one weighs late audio again, under [`MAX_OFFSET_MS`], and asks
    /// the network at least [`NETWORK_ALLOWANCE_MS`] (10 ms); it is not
    /// lowered, as no offset is. A fixed offset ([`LinkOffset::fixed`]) and
    /// a redundant one ([`LinkOffset::redundant`]) are left alone, as is
    /// one told what it is already. Returns whether the offset was raised:
    /// the caller restarts the playout.
    pub fn follow_timing(&mut self, stream_timed: bool) -> bool {
        let Some(network) = self.network.filter(|_| !self.fixed_network) else {
            return false;
        };
        if self.told == stream_timed {
            return false;
        }
        self.told = stream_timed;
        self.late = Late::default();
        self.beyond_streak = 0;
        let rate = self.sample_rate;
        let (ceiling, allowance) = if stream_timed {
            (MAX_TOLD_OFFSET_MS, STREAM_ALLOWANCE_MS)
        } else {
            (MAX_OFFSET_MS, NETWORK_ALLOWANCE_MS)
        };
        self.ceiling = ms_frames(ceiling, rate);
        let needed = network.max(ms_frames(allowance as u32, rate));
        self.network = Some(needed);
        // While the card is still being learned, the offset is yet to be
        // set and will take this into account.
        let frames = self.card_need() + needed;
        self.settle_left == 0 && self.raise_to(frames, frames)
    }

    /// Raises the offset to `frames`, if that is more. Returns whether the
    /// caller restarts for it: always, but for a raise made while the delay
    /// glides and is still `enough`. Then only the end of the glide moves.
    fn raise_to(&mut self, frames: u32, enough: u32) -> bool {
        // Any raise but one from late audio is kept for good.
        self.last_late_raise = None;
        let frames = frames.min(self.most());
        if frames <= self.frames {
            return false;
        }
        let more = (frames - self.frames) as i32;
        let covered = self.gliding != 0 && self.now() >= enough;
        self.frames = frames;
        self.raises += 1;
        if covered {
            self.gliding -= more;
            self.glide_more -= more;
            return false;
        }
        self.gliding = 0;
        self.glide_more = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream silent for `hours` that comes back, on a card that plays
    /// what is due now: the longest block, how many blocks took over 200
    /// ms, and how long after the first packet it sounds, in ms of the
    /// card's time. The hours are made by moving the numbers.
    fn back_after(rate: u32, hours: f64) -> (std::time::Duration, usize, u64) {
        use crate::proto::pcm::Encoding;
        use crate::receiver::{Receiver, ReceiverConfig};
        use crate::sender::Packetizer;
        use std::time::{Duration, Instant};

        let packet = rate / 1_000;
        let gap = (hours * 3_600.0 * f64::from(rate)) as u64 as u32;
        // As a receive timed by PTP sizes it.
        let config = ReceiverConfig::new(97, Encoding::L24, 1, rate, rate as usize / 2);
        let mut receiver = Receiver::new(config);
        let mut reader = receiver.reader();
        let audio = vec![0.5; packet as usize];
        let mut send = |sequence: u16, count: u32, first: u32| {
            let mut sender = Packetizer::new(97, Encoding::L24, 1, 7, sequence);
            for n in 0..count {
                let mut out = Vec::new();
                sender.packet(first.wrapping_add(n * packet), &audio, &mut out);
                receiver.push(&out, 0, None).unwrap();
            }
        };
        // The second it stopped at, `gap` before the first frame played here.
        let now = 4_000_000_000u32;
        send(0, 1_000, now.wrapping_sub(gap).wrapping_sub(rate));
        let mut playout = Playout::new(1, rate, 48_000);
        let frame = |ms: u64| now.wrapping_add((ms * u64::from(rate) / 1_000) as u32);
        let mut out = [0.0f32; 480];
        for block in 0..5 {
            playout.render(&mut reader, (frame(block * 10), 0.0), &mut out);
            assert_eq!(out, [0.0; 480]);
        }
        playout.accountant.began_earlier(gap);
        // It is back, 40 ms ahead of what plays.
        let (mut ms, mut sent) = (50u64, 0u64);
        let (mut longest, mut slow, mut sounds) = (Duration::ZERO, 0, None);
        while ms < 20_000 && sounds.is_none_or(|at| ms < at + 1_000) {
            // Packets one after another from the 50th ms on, with no hole.
            let due = (ms - 10) * u64::from(rate) / 1_000 / u64::from(packet);
            let first = frame(50).wrapping_add(sent as u32 * packet);
            send(
                40_000u64.wrapping_add(sent) as u16,
                (due - sent) as u32,
                first,
            );
            sent = due;
            let began = Instant::now();
            playout.render(&mut reader, (frame(ms), 0.0), &mut out);
            let took = began.elapsed();
            longest = longest.max(took);
            slow += usize::from(took > Duration::from_millis(200));
            // The card goes on at what is due when the block is done.
            ms += (took.as_millis() as u64).max(10);
            if sounds.is_none() && out[432..].iter().all(|s| *s > 0.4) {
                sounds = Some(ms);
            }
        }
        (longest, slow, sounds.expect("it never came back") - 50)
    }

    /// However long a stream was silent, the block it comes back in is as
    /// short as any: also past 2^31 stream frames (12.4 h at 48 kHz), from
    /// where a run is too long to compare its ends as wrapping numbers.
    #[test]
    fn a_stream_back_after_hours_of_silence_costs_no_long_block() {
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let round = 2f64.powi(32) / f64::from(rate) / 3_600.0;
            for part in [0.4, 0.501, 0.75, 0.999, 1.001, 1.6] {
                let hours = part * round;
                let (longest, slow, silent_ms) = back_after(rate, hours);
                println!(
                    "measured: {rate} Hz, back after {hours:.1} h: longest block {longest:?}, \
                     {slow} over 200 ms, sounds after {silent_ms} ms"
                );
                if slow > 0 {
                    // Or the machine held the test off: then not again.
                    assert_eq!(back_after(rate, hours).1, 0, "{rate} Hz, {hours} h");
                }
            }
        }
    }

    /// What a whole playout gives, with its counts, against the loops of
    /// before (one sum at a time, each frame noted by itself): random
    /// audio with losses and stalls, at every rate a stream or a card runs
    /// at, 1 to 9 channels, blocks of 48 to 480 frames, a card off by up
    /// to 100 ppm.
    #[test]
    fn a_playout_gives_the_bits_and_the_counts_of_the_loops_before() {
        let mut random = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random >> 11
        };
        let rates = [
            16_000, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
        ];
        let (mut audio, mut silent, mut gaps) = (0, 0, 0);
        for (pair, (from, to)) in rates
            .iter()
            .flat_map(|from| rates.iter().map(move |to| (*from, *to)))
            .enumerate()
        {
            for channels in [1 + pair % 9, 1 + (pair + 4) % 9, 2] {
                let (mut writer, reader) = crate::ring::ring(channels, from as usize / 2);
                let mut now = Playout::new(channels, from, to);
                let mut then = Playout::new(channels, from, to);
                then.kernel.as_before = true;
                let (mut one, mut two) = (reader.clone(), reader);
                let ppm = next() as f64 % 200.0 - 100.0;
                let ratio = from as f64 / to as f64 * (1.0 + ppm * 1e-6);
                let (mut wrote, mut at) = (0u32, from as f64 / 100.0);
                for block in 0..24 {
                    let frames = 48 + (next() % 433) as usize;
                    // Some blocks come before what they play has.
                    let ahead = match next() % 8 {
                        0 => 0.0,
                        _ => from as f64 / 50.0,
                    };
                    while f64::from(wrote) < at + frames as f64 * ratio + ahead {
                        let packet: Vec<f32> = (0..48 * channels)
                            .map(|_| (next() % (1 << 24)) as f32 / (1 << 23) as f32 - 1.0)
                            .collect();
                        if next() % 40 != 0 {
                            writer.put(wrote, &packet);
                        }
                        wrote += 48;
                    }
                    let target = (at as u32, at.fract());
                    let (mut a, mut b) =
                        (vec![0f32; frames * channels], vec![9f32; frames * channels]);
                    now.render_timed(&mut one, target, &mut a, block * 10_000_000);
                    then.render_timed(&mut two, target, &mut b, block * 10_000_000);
                    let same = a.iter().zip(&b).all(|(a, b)| a.to_bits() == b.to_bits());
                    let what = format!("{from} to {to}, {channels} channels, block {block}");
                    assert!(same, "other bits: {what}");
                    assert_eq!(now.position, then.position, "{what}");
                    let last = |playout: &Playout| playout.accountant.last_audio();
                    assert_eq!(last(&now), last(&then), "{what}");
                    let said = |playout: &Playout| format!("{:?}", playout.stats());
                    assert_eq!(said(&now), said(&then), "{what}");
                    assert_eq!(now.delivery().counts(), then.delivery().counts(), "{what}");
                    at += frames as f64 * ratio;
                }
                let counts = now.delivery().counts();
                for index in 0..counts.runs {
                    let (a, b) = (now.delivery().run(index), then.delivery().run(index));
                    assert_eq!(a, b, "run {index}");
                }
                audio += counts.audio_frames;
                silent += counts.silent_frames;
                gaps += now.stats().gaps;
            }
        }
        // The comparison met what it is for.
        assert!(audio > 10 * silent && silent > 1_000 && gaps > 100);
    }

    /// A ring of one channel at 1.0 from frame 0 to `end`, with the
    /// frames in `holes` (from, to) never written.
    fn steady_ring(end: u32, holes: &[(u32, u32)]) -> crate::ring::RingReader {
        let (mut writer, reader) = crate::ring::ring(1, 8192);
        let mut at = 0;
        for hole in holes {
            writer.put(at, &vec![1.0; (hole.0 - at) as usize]);
            at = hole.1;
        }
        writer.put(at, &vec![1.0; (end - at) as usize]);
        reader
    }

    /// Plays a stream of 1 kHz whose clock runs `ppm` fast against the
    /// card for `blocks` blocks of 480, its delay changed by `change`
    /// frames at block 1,000, and gives the output with the stats and
    /// position error (against the target, in frames) after each block.
    fn gliding(rate: u32, ppm: f64, change: i32, blocks: usize) -> (Playout, Vec<f32>, Vec<f64>) {
        struct Sine(f64);
        impl FrameSource for Sine {
            fn read_frames(&mut self, position: u32, out: &mut [f32]) {
                for (i, s) in out.iter_mut().enumerate() {
                    let at = f64::from(position.wrapping_add(i as u32)) / self.0;
                    *s = (at * 1000.0 * std::f64::consts::TAU).sin() as f32 * 0.5;
                }
            }
        }
        let mut source = Sine(f64::from(rate));
        let mut playout = Playout::new(1, rate, 48_000);
        let (mut heard, mut errors) = (Vec::new(), Vec::new());
        let per_block = 480.0 * f64::from(rate) / 48_000.0 * (1.0 + ppm * 1e-6);
        let mut out = vec![0.0; 480];
        for n in 0..blocks {
            let mut at = 100_000.0 + n as f64 * per_block;
            if n == 1_000 {
                playout.glide(change);
            }
            if n >= 1_000 {
                at += f64::from(change);
            }
            playout.render(&mut source, (at as u32, at.fract()), &mut out);
            heard.extend_from_slice(&out);
            let (whole, fraction) = playout.position().unwrap();
            let next = at + per_block;
            errors.push(next - f64::from(whole) - fraction);
        }
        (playout, heard, errors)
    }

    #[test]
    fn a_delay_glides_to_its_new_length_without_a_gap_or_a_jump() {
        for (rate, ppm, ms) in [
            (48_000, 0.0, 5),
            (48_000, 40.0, -5),
            (44_100, -40.0, 5),
            (96_000, 40.0, 5),
        ] {
            let change = ms * rate as i32 / 1000;
            // 10 s to settle, 10 s for 5 ms, and 2 s after it.
            let (playout, heard, errors) = gliding(rate, ppm, change, 2_200);
            let case = format!("{rate} Hz, {ppm} ppm, {ms} ms");
            assert_eq!(playout.stats().resyncs, 0, "{case}");
            assert_eq!(playout.stats().glide_frames, 0.0, "{case}");
            // Halfway there halfway through, and there at the end; the loop
            // never saw it, so its error is what it was before.
            let ms_of = |frames: f64| frames * 1000.0 / f64::from(rate);
            let half = ms_of(errors[1_499] - errors[999]);
            assert!((half - f64::from(ms) / 2.0).abs() < 0.02, "{case}: {half}");
            let left = ms_of(errors[2_199]);
            assert!(left.abs() < 0.02, "{case}: {left} ms off at the end");
            let found = playout.stats().correction_ppm;
            assert!((found - ppm).abs() < 2.0, "{case}: {found} ppm");
            // A 1 kHz tone of 0.5 moves no more in a sample than it does at
            // 0.06 % more than its pitch, throughout.
            let most = 0.5 * std::f64::consts::TAU / 48.0 * 1.001;
            for (n, pair) in heard[4_800..].windows(2).enumerate() {
                let step = f64::from((pair[1] - pair[0]).abs());
                assert!(step <= most, "{case}: a step of {step} at {n}");
            }
        }
    }

    #[test]
    fn a_restart_or_a_jump_ends_a_glide_at_the_target() {
        let mut source = steady_ring(8_000, &[]);
        let mut out = vec![0.0; 480];
        for restart in [true, false] {
            let mut playout = Playout::new(1, 48_000, 48_000);
            playout.render(&mut source, (1_000, 0.0), &mut out);
            playout.glide(240);
            playout.render(&mut source, (1_720, 0.0), &mut out);
            assert!(playout.stats().glide_frames > 239.0);
            let to = if restart {
                playout.restart();
                2_200
            } else {
                // More than 50 ms on: the clock jumped.
                6_000
            };
            playout.render(&mut source, (to, 0.0), &mut out);
            assert_eq!(playout.position(), Some((to + 480, 0.0)));
            assert_eq!(playout.stats().glide_frames, 0.0);
        }
    }

    #[test]
    fn an_offset_comes_down_when_told_to_and_never_below_what_is_needed() {
        let settled = |mut offset: LinkOffset| {
            for _ in 0..25 {
                offset.before_block(752, 480);
            }
            offset
        };
        let mut offset = settled(LinkOffset::automatic(48_000, 480));
        assert_eq!(offset.frames(), 752 + 480);
        assert_eq!(offset.lower_network(144, 0), 336);
        assert_eq!(offset.frames(), 752 + 144);
        // Not up, whatever is asked, and it then stays put.
        assert_eq!(offset.lower_network(960, 0), 0);
        assert_eq!(
            offset.before_block(752, 480),
            OffsetStep::Play { raised: false }
        );
        assert_eq!(offset.frames(), 752 + 144);
        // 2 ms over what the card needs, or its next block would raise it.
        assert_eq!(offset.lower_network(0, 0), 48);
        assert_eq!(
            offset.before_block(752, 480),
            OffsetStep::Play { raised: false }
        );
        // Late audio raises it as ever, and that can come down again.
        offset.glide_left(0.0);
        assert!((0..10).any(|_| offset.after_block(-480, 480, 480)));
        assert_eq!(offset.frames(), 752 + 96 + 480 + 96);
        assert_eq!(offset.lower_network(144, 0), 432 + 96);
        assert_eq!(offset.frames(), 752 + 144);

        // While it glides, a raise the delay still covers only moves the
        // glide's end; one it doesn't restarts, and is never made from
        // the end when there is more.
        offset.glide_left(200.4);
        assert_eq!(
            offset.before_block(900, 480),
            OffsetStep::Play { raised: false }
        );
        assert_eq!(offset.frames(), 900 + 96);
        assert_eq!((offset.take_glide(), offset.take_glide()), (-100, 0));
        offset.glide_left(52.0);
        assert!((0..10).any(|_| offset.after_block(-480, 480, 480)));
        assert_eq!(offset.frames(), 900 + 96 + 52 + 480 + 96);
        assert_eq!(offset.take_glide(), 0);

        // A card that needed more since it was learned.
        let mut offset = settled(LinkOffset::automatic(48_000, 480));
        offset.before_block(900, 480);
        assert_eq!(offset.lower_network(144, 0), 1_232 - 900 - 144);

        // Packets that run 8 ms late keep 13; told so again raises nothing.
        let mut offset = settled(LinkOffset::told(48_000, 2_880));
        assert_eq!(offset.lower_network(144, 384), 2_880 - 624);
        assert!(!offset.cover_network(384));

        // Before the card is learned, the allowance alone changes.
        let mut offset = LinkOffset::automatic(48_000, 480);
        assert_eq!(offset.lower_network(144, 0), 0);
        assert_eq!(settled(offset).frames(), 752 + 144);

        // One that was chosen, and one for two legs, stay.
        for offset in [
            LinkOffset::fixed(48_000, 2_400),
            LinkOffset::redundant(48_000, 960, 48_000),
        ] {
            let mut offset = settled(offset);
            assert_eq!(offset.lower_network(144, 0), 0);
        }
    }

    #[test]
    fn an_offset_told_how_late_packets_run_does_not_guess_from_late_audio() {
        // Late audio while the stream arrives raises an ordinary offset...
        let late_run = |offset: &mut LinkOffset| {
            for _ in 0..25 {
                offset.before_block(752, 480);
            }
            (0..10).any(|_| offset.after_block(-4800, 480, 480))
        };
        assert!(late_run(&mut LinkOffset::automatic(48_000, 2880)));
        // ...but not one that is told: a stream whose timestamps stepped
        // looks just the same, and no offset would cover that.
        let mut told = LinkOffset::told(48_000, 2880);
        assert!(!late_run(&mut told));
        assert_eq!(told.frames(), 752 + 2880);
        assert!(told.cover_network(5000));
        // Wi-Fi stalls for longer than a wire ever does (300 to 640 ms
        // measured), so its ceiling is twice as high.
        assert!(told.cover_network(48_000));
        assert_eq!(told.frames(), 24_000);
    }

    #[test]
    fn an_offset_follows_the_stream_retimed_from_ptp_to_its_own_packets_and_back() {
        let late_run = |offset: &mut LinkOffset| {
            for _ in 0..25 {
                offset.before_block(752, 480);
            }
            (0..10).any(|_| offset.after_block(-4800, 480, 480))
        };
        // Begun by PTP: 10 ms (480 frames) for the network.
        let mut offset = LinkOffset::automatic(48_000, 480);
        for _ in 0..25 {
            offset.before_block(752, 480);
        }
        assert_eq!(offset.frames(), 752 + 480);
        // Retimed from its packets: 60 ms, as if begun so, and told.
        assert!(offset.follow_timing(true));
        assert_eq!(offset.frames(), 752 + 2880);
        assert!(!offset.follow_timing(true), "told twice: no change");
        assert!(!late_run(&mut offset), "late audio raises a told one");
        assert!(offset.cover_network(48_000));
        assert_eq!(offset.frames(), 24_000, "the told ceiling");
        // By PTP again: not lowered, but late audio weighs again.
        assert!(!offset.follow_timing(false));
        assert_eq!(offset.frames(), 24_000);
        let mut back = LinkOffset::automatic(48_000, 480);
        back.follow_timing(true);
        back.follow_timing(false);
        assert!(late_run(&mut back));

        // Retimed before the card is learned: allowed for from the first
        // block played.
        let mut early = LinkOffset::automatic(48_000, 480);
        assert!(!early.follow_timing(true));
        for _ in 0..25 {
            early.before_block(752, 480);
        }
        assert_eq!(early.frames(), 752 + 2880);
        // Already allowing more: kept.
        let mut more = LinkOffset::automatic(48_000, 4800);
        for _ in 0..25 {
            more.before_block(752, 480);
        }
        assert!(!more.follow_timing(true));
        assert_eq!(more.frames(), 752 + 4800);

        // A given offset, and a redundant one, are left alone.
        let mut fixed = LinkOffset::fixed(48_000, 2000);
        let mut redundant = LinkOffset::redundant(48_000, 960, 48_000);
        for offset in [&mut fixed, &mut redundant] {
            for _ in 0..25 {
                offset.before_block(752, 480);
            }
            let before = offset.frames();
            assert!(!offset.follow_timing(true));
            assert_eq!(offset.frames(), before);
        }
    }

    #[test]
    fn a_redundant_offset_is_set_at_the_start_and_only_the_card_raises_it() {
        // Class A: 10 ms for the trip and 10 ms for the legs' difference.
        let mut offset = LinkOffset::redundant(48_000, 960, 48_000);
        for _ in 0..25 {
            offset.before_block(752, 480);
        }
        assert_eq!(offset.frames(), 752 + 960);
        // Late audio while the stream arrives: no raise.
        for _ in 0..25 {
            assert!(!offset.after_block(-480, 480, 480));
        }
        // Nor lateness told.
        assert!(!offset.cover_network(5000));
        assert_eq!((offset.frames(), offset.raises()), (752 + 960, 0));
        // The card needing more still raises it, to its ceiling at most.
        assert_eq!(
            offset.before_block(2000, 480),
            OffsetStep::Play { raised: true }
        );
        assert_eq!(offset.frames(), 2000 + 960);
        let mut capped = LinkOffset::redundant(48_000, 960, 1000);
        for _ in 0..25 {
            capped.before_block(752, 480);
        }
        assert_eq!(capped.frames(), 1000);
    }

    /// The card becomes slower and packets later, in either order: the
    /// offset covers both, with one raise for each. A single odd block, and
    /// a card that stays as it was, change nothing.
    #[test]
    fn a_slower_card_and_later_packets_are_covered_together() {
        let ms = |ms: u32| ms * 48;
        let settled = || {
            let mut offset = LinkOffset::told(48_000, ms(60));
            for _ in 0..25 {
                offset.before_block(ms(15), 480);
            }
            assert_eq!(offset.frames(), ms(75));
            offset
        };
        // Slower first, within what the offset has.
        let mut offset = settled();
        for _ in 0..50 {
            offset.before_block(ms(70), 480);
            assert!(!offset.cover_network(0));
        }
        assert_eq!(offset.frames(), ms(75));
        assert!(offset.cover_network(ms(120)));
        assert_eq!((offset.frames(), offset.raises()), (ms(195), 1));
        // Later packets first.
        let mut offset = settled();
        assert!(offset.cover_network(ms(120)));
        assert_eq!(offset.frames(), ms(140));
        let raised = |step| step == OffsetStep::Play { raised: true };
        assert!(!raised(offset.before_block(ms(70), 480)), "one block");
        for _ in 0..100 {
            assert!(!raised(offset.before_block(ms(15), 480)));
            assert!(!offset.cover_network(ms(120)));
        }
        assert_eq!(offset.raises(), 1);
        assert!(!raised(offset.before_block(ms(70), 480)));
        assert!(raised(offset.before_block(ms(70), 480)));
        assert_eq!((offset.frames(), offset.raises()), (ms(195), 2));
        // Retimed from its packets once the card is slower.
        let mut offset = LinkOffset::automatic(48_000, ms(10));
        for n in 0..50 {
            offset.before_block(ms(if n < 25 { 15 } else { 70 }), 480);
        }
        assert_eq!(offset.frames(), ms(80));
        assert!(offset.follow_timing(true));
        assert_eq!(offset.frames(), ms(130));
        // Two legs, and an offset set by hand: only the card counts.
        for mut offset in [
            LinkOffset::redundant(48_000, ms(20), ms(250)),
            LinkOffset::fixed(48_000, ms(100)),
        ] {
            for n in 0..50 {
                offset.before_block(ms(if n < 25 { 15 } else { 30 }), 480);
                offset.cover_network(ms(120));
            }
            let expected = if offset.network.is_some() { 35 } else { 100 };
            assert_eq!(offset.frames(), ms(expected));
        }
    }

    #[test]
    fn the_offset_grows_to_cover_how_late_packets_run() {
        let mut offset = LinkOffset::automatic(48_000, 2880);
        for _ in 0..25 {
            offset.before_block(752, 480);
        }
        assert_eq!(offset.frames(), 752 + 2880);
        // Within what is already allowed, with 5 ms to spare: no change.
        assert!(!offset.cover_network(2000));
        assert_eq!(offset.frames(), 752 + 2880);
        assert!(offset.cover_network(5000));
        assert_eq!(offset.frames(), 752 + 5000 + 240);
        assert_eq!(offset.raises(), 1);
        assert!(!offset.cover_network(5000));
        assert!(!offset.cover_network(100));
        // Never beyond the ceiling.
        assert!(offset.cover_network(48_000));
        assert_eq!(offset.frames(), 12_000);

        // Known before the card is: allowed for from the first block played.
        let mut early = LinkOffset::automatic(48_000, 2880);
        assert!(!early.cover_network(5000));
        for _ in 0..25 {
            early.before_block(752, 480);
        }
        assert_eq!(early.frames(), 752 + 5000 + 240);
        assert_eq!(early.raises(), 0);

        // An offset set by hand is left alone.
        let mut fixed = LinkOffset::fixed(48_000, 1920);
        for _ in 0..25 {
            fixed.before_block(752, 480);
        }
        assert!(!fixed.cover_network(5000));
        assert_eq!(fixed.frames(), 1920);
    }

    /// The offset's times are times at every rate: 250 ms is 11,025
    /// frames at 44.1 kHz and 44,100 at 176.4 kHz, not 250 times a whole
    /// number of frames per millisecond (44 or 176), which falls short.
    #[test]
    fn the_offset_limits_are_whole_times_at_rates_of_the_44_1_khz_family() {
        for (rate, ceiling, told_ceiling) in [
            (44_100, 11_025, 22_050),
            (88_200, 22_050, 44_100),
            (176_400, 44_100, 88_200),
            (48_000, 12_000, 24_000),
            (96_000, 24_000, 48_000),
        ] {
            let mut offset = LinkOffset::automatic(rate, 0);
            // Settling lasts 200 ms of the stream's frames, to the frame.
            let settle = rate / 5;
            for _ in 0..settle - 1 {
                assert_eq!(offset.before_block(10, 1), OffsetStep::Settling, "{rate}");
            }
            assert_ne!(offset.before_block(10, 1), OffsetStep::Settling, "{rate}");
            assert!(offset.cover_network(10 * rate));
            assert_eq!(offset.frames(), ceiling, "{rate} Hz");
            let mut told = LinkOffset::told(rate, 0);
            assert_ne!(told.before_block(10, settle), OffsetStep::Settling);
            assert!(told.cover_network(10 * rate));
            assert_eq!(told.frames(), told_ceiling, "{rate} Hz, told");
        }
    }

    #[test]
    fn a_gap_is_ramped_on_both_sides() {
        let mut samples = vec![1.0f32; 300];
        let mut lost = vec![false; 300];
        lost[100..148].fill(true);
        fade_gaps(&mut samples, 1, &lost, 48);
        assert!(samples[..52].iter().all(|s| *s == 1.0));
        assert!(samples[52..100].windows(2).all(|w| w[1] < w[0]));
        assert!(samples[100..148].iter().all(|s| *s == 0.0));
        assert!(samples[148..196].windows(2).all(|w| w[1] > w[0]));
        assert!(samples[196..].iter().all(|s| *s == 1.0));
        let step = samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step <= 1.0 / 48.0 + 1e-6, "step {step}");
    }

    #[test]
    fn audio_not_yet_received_is_not_faded() {
        // The ring ends with the last frame this block's resampler reads:
        // what lies beyond has not come yet, which is not a gap.
        let mut source = steady_ring(1000 + 480 + TAPS as u32 / 2 + 1, &[]);
        let mut playout = Playout::new(1, 48_000, 48_000);
        let mut out = vec![0.0; 480];
        playout.render(&mut source, (1000, 0.0), &mut out);
        assert!(out.iter().all(|s| (s - 1.0).abs() < 0.01), "{out:?}");
        assert_eq!(playout.stats().gaps, 0);
    }

    #[test]
    fn a_gap_at_a_block_edge_is_still_ramped() {
        let mut source = steady_ring(4000, &[(1480, 1528)]);
        let mut playout = Playout::new(1, 48_000, 48_000);
        let mut out = vec![0.0; 960];
        let (first, second) = out.split_at_mut(480);
        playout.render(&mut source, (1000, 0.0), first);
        playout.render(&mut source, (1480, 0.0), second);
        let step = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.05, "step {step}");
        assert!(out[500].abs() < 0.01, "the gap is silent: {}", out[500]);
        assert!((out[300] - 1.0).abs() < 0.01 && (out[700] - 1.0).abs() < 0.01);
    }

    #[test]
    fn what_is_played_is_counted_and_a_jump_in_silence_is_a_resync() {
        use crate::delivery::SilenceCause;
        let mut source = steady_ring(20_000, &[]);
        let mut playout = Playout::new(1, 48_000, 48_000);
        let log = playout.delivery();
        let mut out = vec![0.0; 480];
        // The card being learned: silence, not rendered.
        playout.deliver_silence(960, Some(0));
        playout.render_timed(&mut source, (12_000, 0.0), &mut out, 20_000_000);
        // Past the newest frame received, then a jump back to audio.
        playout.render(&mut source, (19_800, 0.0), &mut out);
        playout.render(&mut source, (20_280, 0.0), &mut out);
        playout.render(&mut source, (15_000, 0.0), &mut out);
        assert_eq!(playout.stats().resyncs, 2);
        let counts = log.counts();
        assert_eq!(counts.delivered_frames, 960 + 4 * 480);
        assert_eq!(counts.silent_frames, 960 + 280 + 480);
        assert_eq!(counts.open, None);
        let mut runs = log.cursor();
        let first = runs.next_run().unwrap();
        assert_eq!(
            (
                first.cause,
                first.start_frame,
                first.frames,
                first.media_start
            ),
            (SilenceCause::NotStarted, 0, 960, None)
        );
        assert_eq!(first.start_local_ns, Some(0));
        let second = runs.next_run().unwrap();
        assert_eq!(second.cause, SilenceCause::Resync);
        assert_eq!(
            (second.start_frame, second.frames, second.media_start),
            (960 + 480 + 200, 280 + 480, Some(20_000))
        );
        assert_eq!(second.media_frames, 0, "not one range");
        assert_eq!(runs.next_run(), None);
        // Each output frame is counted once, however the audio is read.
        assert_eq!(counts.audio_frames, 480 + 200 + 480);
    }

    #[test]
    fn a_long_run_is_20_ms_at_the_devices_rate_unless_the_host_says() {
        assert_eq!(
            Playout::new(2, 48_000, 44_100)
                .delivery()
                .long_run_threshold(),
            882
        );
        assert_eq!(
            Playout::new(2, 48_000, 96_000)
                .delivery()
                .long_run_threshold(),
            1920
        );
        let playout = Playout::new(2, 48_000, 48_000).with_long_run_threshold(240);
        assert_eq!(playout.delivery().long_run_threshold(), 240);
        assert_eq!(playout.delivery().counts().long_run_threshold, 240);
    }

    #[test]
    fn a_source_that_cannot_tell_is_all_audio() {
        // Capture's source says nothing of its frames.
        struct Plain;
        impl FrameSource for Plain {
            fn read_frames(&mut self, _position: u32, out: &mut [f32]) {
                out.fill(0.0);
            }
        }
        let mut playout = Playout::new(2, 44_100, 48_000);
        let mut out = vec![0.0; 2 * 512];
        for block in 0..10 {
            playout.render(&mut Plain, (block * 470, 0.0), &mut out);
        }
        let counts = playout.delivery().counts();
        assert_eq!(
            (counts.audio_frames, counts.silent_frames, counts.runs),
            (5120, 0, 0)
        );
    }

    #[test]
    fn gaps_are_counted_once_each() {
        let mut source = steady_ring(4000, &[(1200, 1210), (1900, 2000)]);
        let mut playout = Playout::new(1, 48_000, 48_000);
        let mut out = vec![0.0; 480];
        for block in 0..3 {
            playout.render(&mut source, (1000 + block * 480, 0.0), &mut out);
        }
        assert_eq!(playout.stats().gaps, 2);
    }
    use crate::receiver::{Receiver, ReceiverConfig};
    use crate::ring::RingReader;
    use crate::sender::Packetizer;
    use anyway_stream_proto::pcm::Encoding;

    const RATE: u32 = 48_000;
    const TONE_HZ: f64 = 1_000.0;
    const LINK_OFFSET: f64 = 480.0;

    /// A stream carrying a 1 kHz tone whose phase is zero at timestamp 0,
    /// delivered to a receiver just ahead of where playout reads.
    struct Stream {
        receiver: Receiver,
        reader: RingReader,
        packetizer: Packetizer,
        next: u32,
    }

    impl Stream {
        fn new() -> Self {
            let receiver = Receiver::new(ReceiverConfig {
                payload_type: 97,
                encoding: Encoding::L24,
                channels: 1,
                sample_rate: RATE,
                capacity_frames: 8192,
                used: crate::ring::ChannelSet::ALL,
            });
            Stream {
                reader: receiver.reader(),
                receiver,
                packetizer: Packetizer::new(97, Encoding::L24, 1, 1, 0),
                next: 0,
            }
        }

        fn deliver_until(&mut self, timestamp: f64) {
            let mut packet = Vec::new();
            while (self.next as f64) < timestamp {
                let audio: Vec<f32> = (0..48)
                    .map(|i| {
                        let n = (self.next + i) as f64;
                        (0.5 * (std::f64::consts::TAU * TONE_HZ * n / RATE as f64).sin()) as f32
                    })
                    .collect();
                self.packetizer.packet(self.next, &audio, &mut packet);
                self.receiver.push(&packet, 0, None).unwrap();
                self.next += 48;
            }
        }
    }

    /// Runs a sound card whose true rate is `device_true_hz` (it believes
    /// `device_nominal`), asking for blocks of 512 frames, with the caller's
    /// idea of "now" wrong by up to `timing_noise_s` each time.
    /// Returns the output and the playout.
    fn run(
        device_nominal: u32,
        device_true_hz: f64,
        timing_noise_s: f64,
        seconds: f64,
    ) -> (Vec<f32>, Playout) {
        let mut stream = Stream::new();
        let mut playout = Playout::new(1, RATE, device_nominal);
        let mut out = Vec::new();
        let mut block = [0f32; 512];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut played = 0u64;
        let start_s = 0.05;
        while (played as f64) < seconds * device_true_hz {
            let true_time = start_s + played as f64 / device_true_hz;
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let noise = ((seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 2.0 * timing_noise_s;
            let media = (true_time + noise) * RATE as f64;
            stream.deliver_until(true_time * RATE as f64 + 96.0);
            let target = media - LINK_OFFSET;
            playout.render(
                &mut stream.reader,
                (target.floor() as u32, target - target.floor()),
                &mut block,
            );
            out.extend_from_slice(&block);
            played += 512;
        }
        (out, playout)
    }

    /// Where playout should be reading after `played` device frames.
    fn true_target(played: usize, device_true_hz: f64) -> f64 {
        (0.05 + played as f64 / device_true_hz) * RATE as f64 - LINK_OFFSET
    }

    fn position_error_frames(playout: &Playout, played: usize, device_true_hz: f64) -> f64 {
        let (whole, fraction) = playout.position().unwrap();
        whole as f64 + fraction - true_target(played, device_true_hz)
    }

    /// Largest jump between consecutive samples, against what a pure tone
    /// of this level and frequency can do at this rate.
    fn worst_step_ratio(audio: &[f32], rate: f64) -> f64 {
        let limit = 0.5 * std::f64::consts::TAU * TONE_HZ / rate;
        let worst = audio
            .windows(2)
            .map(|w| (w[1] - w[0]).abs() as f64)
            .fold(0.0, f64::max);
        worst / limit
    }

    #[test]
    fn a_matched_clock_plays_the_stream_sample_for_sample() {
        let (out, playout) = run(RATE, RATE as f64, 0.0, 2.0);
        assert_eq!(playout.stats().resyncs, 0);
        assert!(playout.stats().correction_ppm.abs() < 0.01);
        // Output frame k is stream frame (start + k) exactly.
        let start = true_target(0, RATE as f64);
        for (k, sample) in out.iter().enumerate().skip(1000) {
            let n = start + k as f64;
            let exact = 0.5 * (std::f64::consts::TAU * TONE_HZ * n / RATE as f64).sin();
            assert!((*sample as f64 - exact).abs() < 2e-6, "frame {k}");
        }
    }

    #[test]
    fn follows_a_sound_card_that_runs_fast() {
        // The card's crystal is 150 ppm fast, and the callback's sense of
        // time is off by up to 0.3 ms each block.
        let device_true = RATE as f64 * (1.0 + 150e-6);
        let (out, playout) = run(RATE, device_true, 300e-6, 60.0);
        let stats = playout.stats();
        assert_eq!(stats.resyncs, 0);
        // A fast card consumes more frames per second, so each one must
        // advance the stream by less.
        assert!(
            (stats.correction_ppm + 150.0).abs() < 25.0,
            "{} ppm",
            stats.correction_ppm
        );
        let error = position_error_frames(&playout, out.len(), device_true);
        assert!(error.abs() < 4.0, "position off by {error:.2} frames");
        // And the audio is one unbroken tone throughout, settling included.
        assert!(worst_step_ratio(&out, device_true) < 1.01);
    }

    #[test]
    fn converts_to_a_different_sample_rate() {
        let (out, playout) = run(44_100, 44_100.0, 0.0, 3.0);
        assert_eq!(playout.stats().resyncs, 0);
        let error = position_error_frames(&playout, out.len(), 44_100.0);
        assert!(error.abs() < 0.01, "position off by {error:.4} frames");
        // The tone is still 1 kHz: count cycles over the last second.
        let tail = &out[out.len() - 44_100..];
        let cycles = tail
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        assert!((999..=1001).contains(&cycles), "{cycles} cycles");
        assert!(worst_step_ratio(&out[2000..], 44_100.0) < 1.01);
    }

    #[test]
    fn jumps_when_the_target_does() {
        let mut stream = Stream::new();
        stream.deliver_until(60_000.0);
        let mut playout = Playout::new(1, RATE, RATE);
        let mut block = [0f32; 512];
        playout.render(&mut stream.reader, (10_000, 0.0), &mut block);
        playout.render(&mut stream.reader, (10_512, 0.0), &mut block);
        assert_eq!(playout.stats().resyncs, 0);
        // The clock steps by half a second.
        playout.render(&mut stream.reader, (35_024, 0.25), &mut block);
        assert_eq!(playout.stats().resyncs, 1);
        assert_eq!(playout.position(), Some((35_536, 0.25)));
    }

    // ---- The link offset -------------------------------------------------

    const MS: u32 = 48; // stream frames per millisecond at 48 kHz

    fn settle(offset: &mut LinkOffset, card: &[u32]) -> OffsetStep {
        let mut step = OffsetStep::Settling;
        for &frames in card.iter().cycle().take(40) {
            step = offset.before_block(frames, 512);
        }
        step
    }

    #[test]
    fn plays_silence_while_it_learns_the_card() {
        let mut offset = LinkOffset::automatic(RATE, 10 * MS);
        assert_eq!(offset.before_block(1500, 512), OffsetStep::Settling);
    }

    #[test]
    fn an_automatic_offset_covers_the_card_and_the_network() {
        let mut offset = LinkOffset::automatic(RATE, 10 * MS);
        // The first block plays sooner than the rest, as PipeWire's does.
        let step = settle(&mut offset, &[1024 + 512, 1536 + 512, 1510 + 512]);
        assert_eq!(step, OffsetStep::Play { raised: false });
        assert_eq!(offset.frames(), 1536 + 512 + 10 * MS);
        assert_eq!(offset.raises(), 0);
    }

    /// Told what a card needed, an offset goes on as if it had listened: for
    /// what is left of the 200 ms, and for one block at least.
    #[test]
    fn an_offset_told_of_the_card_listens_for_the_rest() {
        let cards = |n: usize| 960 + (n as u32 * 37) % 200;
        for told in 0..30 {
            let mut listened = LinkOffset::automatic(48_000, 480);
            let mut offset = LinkOffset::automatic(48_000, 480);
            for n in 0..told {
                listened.before_block(cards(n), 480);
                offset.card_was(cards(n), 480);
            }
            let mut silent = 0;
            while offset.before_block(cards(told + silent), 480) == OffsetStep::Settling {
                assert_eq!(
                    listened.before_block(cards(told + silent), 480),
                    OffsetStep::Settling
                );
                silent += 1;
            }
            assert_eq!(silent, 19usize.saturating_sub(told));
            if told < 20 {
                listened.before_block(cards(told + silent), 480);
                assert_eq!(offset.frames(), listened.frames());
            }
            // Nothing once it plays.
            let frames = offset.frames();
            offset.card_was(9_000, 480);
            assert_eq!((offset.frames(), offset.raises()), (frames, 0));
        }
    }

    #[test]
    fn a_chosen_offset_is_kept_when_the_card_can_meet_it() {
        let mut offset = LinkOffset::fixed(RATE, 60 * MS);
        settle(&mut offset, &[2000]);
        assert_eq!(offset.frames(), 60 * MS);
        assert_eq!(offset.raises(), 0);
    }

    #[test]
    fn a_chosen_offset_the_card_cannot_meet_is_raised() {
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[2100]);
        assert!(offset.frames() > 2100, "{}", offset.frames());
        assert_eq!(offset.raises(), 1);
    }

    #[test]
    fn a_card_that_falls_further_behind_raises_the_offset_before_audio_is_late() {
        let mut offset = LinkOffset::automatic(RATE, 10 * MS);
        settle(&mut offset, &[2000]);
        let before = offset.frames();
        assert_eq!(
            offset.before_block(2000 + 5 * MS, 512),
            OffsetStep::Play { raised: false }
        );
        assert_eq!(
            offset.frames(),
            before,
            "still covered by the network allowance"
        );
        assert_eq!(
            offset.before_block(before + MS, 512),
            OffsetStep::Play { raised: true }
        );
        assert!(offset.frames() > before + MS);
    }

    #[test]
    fn late_audio_raises_the_offset_and_it_never_comes_down() {
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[1000]);
        assert!(!offset.after_block(5 * MS as i32, 512, 512));
        assert_eq!(offset.frames(), 40 * MS);
        // Late in every block while the stream keeps arriving: short.
        assert!(!offset.after_block(-(4 * MS as i32), 480, 512));
        assert!(offset.after_block(-(4 * MS as i32), 528, 512));
        assert!(offset.frames() > 44 * MS, "{}", offset.frames());
        let raised = offset.frames();
        assert!(!offset.after_block(30 * MS as i32, 512, 512));
        assert_eq!(offset.frames(), raised);
        assert_eq!(offset.raises(), 1);
    }

    #[test]
    fn the_offset_has_a_ceiling() {
        // Late by 240 ms, within the ceiling: the raise it asks for (to
        // 282 ms) stops at the ceiling. (This used to be 10 s late; a run
        // that late is now taken for a jump and raises nothing: see
        // `a_margin_beyond_the_ceiling_raises_nothing`.)
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[1000]);
        offset.after_block(-(240 * MS as i32), 512, 512);
        offset.after_block(-(240 * MS as i32), 512, 512);
        assert_eq!(offset.frames(), MAX_OFFSET_MS * MS);
    }

    #[test]
    fn a_margin_beyond_the_ceiling_raises_nothing() {
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[1000]);
        for _ in 0..20 {
            assert!(!offset.after_block(-(10_000 * MS as i32), 512, 512));
        }
        assert_eq!((offset.frames(), offset.raises()), (40 * MS, 0));
        // Said, so that the silence has a reason; once taken, gone.
        assert_eq!(offset.take_beyond_ceiling(), Some(10_000 * MS));
        assert_eq!(offset.take_beyond_ceiling(), None);
    }

    /// The burst seen on hardware: the stream stalls, then a backlog of
    /// some 50 packets well over a second old is read at once, then the
    /// stream is in time.
    #[test]
    fn a_backlog_burst_after_a_stall_raises_nothing() {
        for (worst_ms, backlog) in [(1400, 50u32), (120, 50), (60, 30)] {
            let mut offset = LinkOffset::automatic(RATE, 10 * MS);
            settle(&mut offset, &[1000]);
            let before = offset.frames();
            // The stall: blocks late, nothing arriving.
            for block in 0..30 {
                assert!(!offset.after_block(-(512 * block), 0, 512));
            }
            // The backlog, in one block, still behind.
            assert!(!offset.after_block(-(worst_ms * MS as i32), backlog * 48, 512));
            assert!(!offset.after_block(-(worst_ms * MS as i32) / 2, 48, 512));
            // In time again.
            for _ in 0..50 {
                assert!(!offset.after_block(5 * MS as i32, 512, 512));
            }
            assert_eq!(
                (offset.frames(), offset.raises()),
                (before, 0),
                "{worst_ms} ms"
            );
            assert_eq!(
                offset.take_beyond_ceiling(),
                None,
                "a burst is not lateness"
            );
        }
    }

    #[test]
    fn steady_lateness_still_raises_the_offset_after_a_discontinuity_has_passed() {
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[1000]);
        assert!(!offset.discontinuity(0));
        // Within the 500 ms after it, late audio counts for nothing.
        let mut blocks = 0;
        while !offset.after_block(-(4 * MS as i32), 512, 512) {
            blocks += 1;
            assert!(blocks < 100, "never raised");
        }
        // 500 ms is 46.9 blocks of 512, then 20 ms is 2 more.
        assert_eq!(blocks, 47 + 1);
        assert!(offset.frames() > 44 * MS);
        assert_eq!(offset.raises(), 1);
    }

    /// Raises 30 ms; then `then_blocks` blocks of 512 in time.
    fn raised_then(then_blocks: usize) -> (LinkOffset, u32) {
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[1000]);
        let mut tries = 0;
        while !offset.after_block(-(30 * MS as i32), 512, 512) {
            tries += 1;
            assert!(tries < 5);
        }
        let raised = offset.frames();
        assert!(raised > 70 * MS, "{raised}");
        for _ in 0..then_blocks {
            offset.after_block(5 * MS as i32, 512, 512);
        }
        (offset, raised)
    }

    #[test]
    fn only_a_raise_within_the_discontinuity_is_undone() {
        // Raised 100 ms (10 blocks) before a restart whose stall lasted
        // 300 ms: the raise was the stall's, and is undone.
        let (mut offset, _) = raised_then(10);
        assert!(offset.discontinuity(300 * MS));
        assert_eq!(offset.frames(), 40 * MS);
        // A genuine raise 1.8 s (169 blocks) before an unrelated restart
        // whose stall lasted 200 ms survives it.
        let (mut offset, raised) = raised_then(169);
        assert!(!offset.discontinuity(200 * MS));
        assert_eq!(offset.frames(), raised);
        // And one for the card is never undone.
        let mut offset = LinkOffset::automatic(RATE, 10 * MS);
        settle(&mut offset, &[1000]);
        assert_eq!(
            offset.before_block(3000, 512),
            OffsetStep::Play { raised: true }
        );
        let raised = offset.frames();
        assert!(!offset.discontinuity(u32::MAX));
        assert_eq!(offset.frames(), raised);
    }

    #[test]
    fn a_resync_asked_for_is_counted_once() {
        let mut stream = Stream::new();
        stream.deliver_until(60_000.0);
        let mut playout = Playout::new(1, RATE, RATE);
        let mut block = [0f32; 512];
        playout.render(&mut stream.reader, (10_000, 0.0), &mut block);
        playout.resync();
        playout.render(&mut stream.reader, (10_512, 0.0), &mut block);
        assert_eq!(playout.stats().resyncs, 1);
        assert_eq!(
            playout.last_resync(),
            Some(Resync {
                rule: ResyncRule::Asked,
                error_s: 0.0
            })
        );
        // A jump of 100 ms is the 50 ms rule; 3 ms for 3 blocks, the step.
        playout.render(&mut stream.reader, (11_024 + 4_800, 0.0), &mut block);
        let jump = playout.last_resync().unwrap();
        assert_eq!(jump.rule, ResyncRule::Jump);
        assert!((jump.error_s - 0.1).abs() < 0.001, "{jump:?}");
        let mut at = 11_024 + 4_800 + 512;
        for _ in 0..3 {
            at += 512;
            playout.render(&mut stream.reader, (at + 144, 0.0), &mut block);
        }
        assert_eq!(
            playout.last_resync().map(|r| r.rule),
            Some(ResyncRule::Step)
        );
        assert_eq!(playout.stats().resyncs, 3);
        playout.restart();
        playout.render(&mut stream.reader, (at + 10_000, 0.0), &mut block);
        assert_eq!(playout.stats().resyncs, 3, "a restart is not counted");
        // Held, nothing is read and nothing resyncs, however long.
        for _ in 0..1000 {
            playout.deliver_held(512, None);
        }
        assert_eq!(playout.stats().resyncs, 3);
        let counts = playout.delivery().counts();
        assert_eq!(
            counts.open.map(|open| (open.waiting, open.frames)),
            Some((true, 512_000))
        );
    }

    #[test]
    fn a_stream_that_stops_does_not_raise_the_offset() {
        // Found on the Mac: when the sender stopped, every block was "late"
        // and the offset climbed to its ceiling for good. Audio that is not
        // arriving is not an offset that is too short.
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[1000]);
        // The block the stream stops in gets part of its audio.
        assert!(!offset.after_block(-200, 312, 512));
        for block in 1..200 {
            assert!(!offset.after_block(-200 - 512 * block, 0, 512));
        }
        assert_eq!(offset.frames(), 40 * MS);
        assert_eq!(offset.raises(), 0);
    }

    #[test]
    fn a_burst_of_lost_packets_does_not_raise_the_offset() {
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[1000]);
        for _ in 0..3 {
            for block in 0..5 {
                assert!(!offset.after_block(-100 - 512 * block, 0, 512));
            }
            // The stream is back, all at once, and in time again.
            for _ in 0..20 {
                assert!(!offset.after_block(5 * MS as i32, 512, 512));
            }
        }
        assert_eq!(offset.raises(), 0);
    }

    #[test]
    fn late_audio_is_raised_by_the_worst_of_the_blocks_that_showed_it() {
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        settle(&mut offset, &[1000]);
        assert!(!offset.after_block(-(6 * MS as i32), 512, 512));
        assert!(offset.after_block(-(3 * MS as i32), 512, 512));
        assert!(offset.frames() >= 46 * MS, "{}", offset.frames());
    }

    #[test]
    fn a_restart_jumps_to_the_target_without_counting_a_resync() {
        let mut stream = Stream::new();
        stream.deliver_until(60_000.0);
        let mut playout = Playout::new(1, RATE, RATE);
        let mut block = [0f32; 512];
        playout.render(&mut stream.reader, (10_000, 0.0), &mut block);
        playout.restart();
        playout.render(&mut stream.reader, (10_100, 0.5), &mut block);
        assert_eq!(playout.position(), Some((10_612, 0.5)));
        assert_eq!(playout.stats().resyncs, 0);
    }

    /// The speaker case found on Linux: the card plays each block 31.3 ms
    /// after asking for it, blocks are 512 frames, and audio is in 1.1 ms
    /// after its timestamp. A 40 ms offset is about 4 ms short.
    fn speaker_case(mut offset: LinkOffset, seconds: f64) -> (u64, LinkOffset, Playout) {
        let (silence, playout) = speaker_case_with(&mut offset, seconds, true);
        (silence, offset, playout)
    }

    /// With `follow` false the offset is used as first set and never
    /// raised: how playout behaved before.
    fn speaker_case_with(offset: &mut LinkOffset, seconds: f64, follow: bool) -> (u64, Playout) {
        let mut stream = Stream::new();
        let mut playout = Playout::new(1, RATE, RATE);
        let mut block = [0f32; 512];
        let ahead = 31.3e-3 * RATE as f64;
        let transit = 1.1e-3 * RATE as f64;
        let mut callback = 1.0 * RATE as f64;
        let end = callback + seconds * RATE as f64;
        let mut silence_after_settling = 0u64;
        let mut settled = false;
        let mut previous: Option<u32> = None;
        while callback < end {
            stream.deliver_until(callback - transit);
            let card = (ahead + 512.0).ceil() as u32 + playout.reach_ahead();
            match offset.before_block(card, 512) {
                OffsetStep::Settling => block.fill(0.0),
                OffsetStep::Play { raised } => {
                    if raised || !settled {
                        playout.restart();
                    }
                    settled = true;
                    let used = if follow { offset.frames() } else { 40 * MS };
                    let target = callback + ahead - used as f64;
                    let before = stream.reader.underrun_frames();
                    playout.render(
                        &mut stream.reader,
                        (target.floor() as u32, target - target.floor()),
                        &mut block,
                    );
                    silence_after_settling += stream.reader.underrun_frames() - before;
                    let (next, _) = playout.position().unwrap();
                    let needed = next.wrapping_add(playout.reach_ahead());
                    let newest = stream.reader.head().unwrap();
                    let arrived = newest.wrapping_sub(previous.unwrap_or(newest));
                    previous = Some(newest);
                    if offset.after_block(newest.wrapping_sub(needed) as i32, arrived, 512)
                        && follow
                    {
                        playout.restart();
                    }
                }
            }
            callback += 512.0;
        }
        (silence_after_settling, playout)
    }

    #[test]
    fn the_speaker_case_at_a_fixed_40_ms_plays_silence_in_every_block() {
        // The behaviour this replaces, as a check on the harness.
        let mut offset = LinkOffset::fixed(RATE, 40 * MS);
        let (silence, _) = speaker_case_with(&mut offset, 5.0, false);
        let blocks = (5.0 * RATE as f64 / 512.0) as u64 - 20;
        assert!(
            silence >= blocks * 100,
            "{silence} frames of silence in {blocks} blocks"
        );
    }

    #[test]
    fn the_speaker_case_plays_no_silence_with_an_automatic_offset() {
        let (silence, offset, _) = speaker_case(LinkOffset::automatic(RATE, 10 * MS), 5.0);
        assert_eq!(silence, 0);
        assert_eq!(offset.raises(), 0);
    }

    #[test]
    fn the_speaker_case_with_40_ms_chosen_is_raised_before_it_plays() {
        let (silence, offset, _) = speaker_case(LinkOffset::fixed(RATE, 40 * MS), 5.0);
        assert_eq!(silence, 0);
        assert_eq!(offset.raises(), 1);
        assert!(offset.frames() >= 44 * MS, "{} frames", offset.frames());
    }

    /// Renders blocks of 512 at a target that advances with them, with
    /// `shift(block)` frames added to the target of each block.
    fn steady(blocks: usize, shift: impl Fn(usize) -> i64) -> (Playout, Vec<f64>) {
        let mut stream = Stream::new();
        stream.deliver_until(20_000.0 + 512.0 * (blocks as f64 + 10.0));
        let mut playout = Playout::new(1, RATE, RATE);
        let mut block = [0f32; 512];
        let mut corrections = Vec::new();
        for n in 0..blocks {
            let target = (10_000 + 512 * n as i64 + shift(n)) as u32;
            playout.render(&mut stream.reader, (target, 0.0), &mut block);
            corrections.push(playout.stats().correction_ppm);
        }
        (playout, corrections)
    }

    #[test]
    fn a_step_of_one_block_is_jumped_not_steered() {
        // PipeWire sometimes reports a start-up block as playing one block
        // early. Steered at the rate limit, that was 10 s of a tone 1 Hz
        // flat; it should cost one jump.
        let (playout, corrections) = steady(400, |n| if n >= 3 { -512 } else { 0 });
        assert_eq!(playout.stats().resyncs, 1);
        assert_eq!(playout.position(), Some((10_000 + 512 * 400 - 512, 0.0)));
        let worst = corrections.iter().fold(0f64, |w, c| w.max(c.abs()));
        assert!(worst < 50.0, "rate pushed to {worst:.0} ppm");
    }

    #[test]
    fn one_late_callback_is_neither_jumped_nor_steered() {
        let (playout, corrections) = steady(400, |n| if n == 100 { 240 } else { 0 });
        assert_eq!(playout.stats().resyncs, 0);
        let worst = corrections.iter().fold(0f64, |w, c| w.max(c.abs()));
        assert!(worst < 50.0, "rate pushed to {worst:.0} ppm");
    }
}

/// The resampler as a playout runs it, measured at fixed ratios: a tone
/// read at a clock 100 ppm fast and 1,000 ppm slow, fitted at the output.
#[cfg(test)]
mod response {
    use super::*;
    use std::f64::consts::TAU;

    /// A tone 1 dB below full scale at every stream position.
    struct Tone {
        rate: f64,
        frequency: f64,
    }

    const AMPLITUDE: f64 = 0.891_250_938_133_745_6;

    impl FrameSource for Tone {
        fn read_frames(&mut self, position: u32, out: &mut [f32]) {
            for (index, sample) in out.iter_mut().enumerate() {
                let n = position.wrapping_add(index as u32) as f64;
                *sample = (AMPLITUDE * (TAU * self.frequency * n / self.rate).sin()) as f32;
            }
        }

        // Held throughout, so that what is measured is what a stream's
        // ring gives: halved audio kept between blocks.
        fn newest(&mut self) -> Option<u32> {
            Some(1 << 30)
        }

        fn generation(&mut self) -> Option<u64> {
            Some(0)
        }
    }

    /// `frames` output frames of a tone at `frequency`, read from a
    /// `stream` Hz source into a `device` Hz output at 1 + `eps` times the
    /// nominal ratio, by `playout` (made for those rates), from a fresh
    /// start.
    fn play(
        playout: &mut Playout,
        stream: u32,
        device: u32,
        eps: f64,
        frequency: f64,
        frames: usize,
    ) -> Vec<f64> {
        playout.restart();
        let mut source = Tone {
            rate: stream as f64,
            frequency,
        };
        let step = stream as f64 / device as f64 * (1.0 + eps);
        let mut out = Vec::with_capacity(frames);
        let mut block = [0f32; 512];
        while out.len() < frames {
            playout.read_at_step(&mut source, (1_000_000, 0.3141), step, &mut block);
            out.extend(block.iter().map(|&s| s as f64));
        }
        out.truncate(frames);
        out
    }

    /// Least-squares amplitudes of sines at `frequencies` (cycles per
    /// output frame), and the RMS left.
    fn fit(x: &[f64], frequencies: &[f64]) -> (Vec<f64>, f64) {
        let m = 2 * frequencies.len();
        let basis = |n: usize, j: usize| {
            let w = TAU * frequencies[j / 2] * n as f64;
            if j.is_multiple_of(2) {
                w.sin()
            } else {
                w.cos()
            }
        };
        let mut a = vec![vec![0f64; m + 1]; m];
        for (n, &v) in x.iter().enumerate() {
            let b: Vec<f64> = (0..m).map(|j| basis(n, j)).collect();
            for i in 0..m {
                for j in 0..m {
                    a[i][j] += b[i] * b[j];
                }
                a[i][m] += b[i] * v;
            }
        }
        for c in 0..m {
            let p = (c..m)
                .max_by(|&i, &j| a[i][c].abs().total_cmp(&a[j][c].abs()))
                .unwrap();
            a.swap(c, p);
            for r in 0..m {
                if r != c {
                    let f = a[r][c] / a[c][c];
                    let pivot = a[c].clone();
                    for (v, &pv) in a[r].iter_mut().zip(&pivot).take(m + 1).skip(c) {
                        *v -= f * pv;
                    }
                }
            }
        }
        let coef: Vec<f64> = (0..m).map(|i| a[i][m] / a[i][i]).collect();
        let mut left = 0.0;
        for (n, &v) in x.iter().enumerate() {
            let mut e = v;
            for (j, c) in coef.iter().enumerate() {
                e -= c * basis(n, j);
            }
            left += e * e;
        }
        let amplitudes = (0..frequencies.len())
            .map(|j| coef[2 * j].hypot(coef[2 * j + 1]))
            .collect();
        (amplitudes, (left / x.len() as f64).sqrt())
    }

    fn db(x: f64) -> f64 {
        20.0 * x.max(1e-15).log10()
    }

    /// `f` folded into 0..=rate/2 by sampling at `rate`.
    fn fold(f: f64, rate: f64) -> f64 {
        let r = f.rem_euclid(rate);
        if r > rate / 2.0 {
            rate - r
        } else {
            r
        }
    }

    /// Where a source tone at `f` lands at the output: folded at each
    /// halving the playout makes, then at the output's rate.
    fn lands(stages: usize, stream: u32, device: u32, f: f64) -> f64 {
        let mut rate = stream as f64;
        let mut g = f;
        for _ in 0..stages {
            rate /= 2.0;
            g = fold(g, rate);
        }
        fold(g, device as f64)
    }

    /// What a path does: worst gain error over 997 Hz to the top of the
    /// band (dB), worst residual with the tone fitted out, and its first
    /// image where that lands at or above the top (dBFS, as a sine's
    /// peak), and the worst alias landing below the top (dBFS), with the
    /// tone that made it and how many tones were looked at.
    pub(super) struct Response {
        pub(super) gain_db: f64,
        pub(super) gain_20k_db: f64,
        pub(super) residual_dbfs: f64,
        pub(super) alias_dbfs: f64,
        pub(super) alias_from: f64,
        pub(super) alias_tones: usize,
    }

    pub(super) fn measure(stream: u32, device: u32) -> Response {
        measure_to(stream, device, 20_000.0)
    }

    /// [`measure`] with the band's top at `top` Hz rather than 20 kHz.
    pub(super) fn measure_to(stream: u32, device: u32, top: f64) -> Response {
        let mut playout = Playout::new(1, stream, device);
        let stages = playout.stages.len();
        let mid = stream as f64 / playout.factor as f64;
        let mut response = Response {
            gain_db: 0.0,
            gain_20k_db: 0.0,
            residual_dbfs: f64::MIN,
            alias_dbfs: f64::MIN,
            alias_from: 0.0,
            alias_tones: 0,
        };
        for eps in [100e-6, -1000e-6] {
            for frequency in
                [997.0, 0.5, 0.75, 0.9, 0.95, 0.975, 1.0].map(|f| if f > 1.0 { f } else { f * top })
            {
                let out = play(&mut playout, stream, device, eps, frequency, 20_000);
                let tone = frequency * (1.0 + eps) / device as f64;
                let image = fold((mid - frequency) * (1.0 + eps), device as f64) / device as f64;
                // An image below the top is left in, to be counted.
                let frequencies = if (image - tone).abs() > 1e-4 && image * device as f64 >= top {
                    vec![tone, image]
                } else {
                    vec![tone]
                };
                let (amplitudes, left) = fit(&out, &frequencies);
                let gain = db(amplitudes[0] / AMPLITUDE);
                if gain.abs() > response.gain_db.abs() {
                    response.gain_db = gain;
                }
                if frequency == top && gain.abs() > response.gain_20k_db.abs() {
                    response.gain_20k_db = gain;
                }
                response.residual_dbfs = response.residual_dbfs.max(db(left * 2f64.sqrt()));
            }
        }
        // Tones the output cannot carry: all that comes out is alias. Every
        // 50 Hz where it would land at 19.5 to 20 kHz (the worst, next to
        // each stop band's edge) and every 1 kHz elsewhere below 20 kHz.
        let mut f = device as f64 / 2.0 + 50.0;
        while f < stream as f64 / 2.0 - 100.0 {
            let at = lands(stages, stream, device, f);
            let near = (top - 500.0..top).contains(&at);
            if at < top && (near || ((f / 50.0).round() as u64).is_multiple_of(20)) {
                response.alias_tones += 1;
                for eps in [100e-6, -1000e-6] {
                    let out = play(&mut playout, stream, device, eps, f, 2_000);
                    let rms = (out.iter().map(|v| v * v).sum::<f64>() / out.len() as f64).sqrt();
                    let level = db(rms * 2f64.sqrt());
                    if level > response.alias_dbfs {
                        response.alias_dbfs = level;
                        response.alias_from = f;
                    }
                }
            }
            f += 50.0;
        }
        response
    }

    /// `source` read for an `output`: flat to 20 kHz within 0.01 dB and
    /// nothing above -110 dBFS below it, read 100 ppm fast and 1,000 ppm
    /// slow. Measured over every pair: -0.0000 dB, aliases -116.1 to
    /// -122.1 dBFS, residuals -121.2 dBFS or lower. The one exception is a
    /// 44.1 kHz family source for a 48 kHz output: it is halved to
    /// 44.1 kHz and read up by the 64-tap kernel that a 44.1 kHz stream on
    /// a 48 kHz card has always had (kept so that pair plays exactly what
    /// it did), at -0.0136 dB at 20 kHz.
    fn flat_with_no_alias(source: u32, output: u32) {
        let r = measure(source, output);
        let at = format!("{source} Hz to {output} Hz");
        let flat = if output == 48_000 && source.is_multiple_of(44_100) {
            0.0137
        } else {
            0.01
        };
        assert!(r.gain_db.abs() <= flat, "{at}: {:+.4} dB", r.gain_db);
        assert!(
            r.residual_dbfs <= -110.0,
            "{at}: residual {:.1} dBFS",
            r.residual_dbfs
        );
        assert!(
            r.alias_dbfs <= -110.0,
            "{at}: alias {:.1} dBFS from {:.2} kHz",
            r.alias_dbfs,
            r.alias_from / 1e3
        );
        if !Playout::new(1, source, output).stages.is_empty() {
            assert!(r.alias_tones > 0, "{at}: no tone could alias");
        }
    }

    #[test]
    fn the_hardest_pairs_are_flat_with_no_alias() {
        // The worst measured: the narrowest stop band's alias, the one
        // pair outside 0.01 dB, the most halvings.
        for (source, output) in [(176_400, 44_100), (88_200, 48_000), (768_000, 48_000)] {
            flat_with_no_alias(source, output);
        }
    }

    /// Every standard source (a stream's, or a capture card's up to
    /// 768 kHz) for every standard output: about a minute in a debug
    /// build, so run in release (the Linux CI job does).
    #[test]
    #[ignore = "every pair: run in release"]
    fn every_pair_is_flat_with_no_alias() {
        let sources = [
            44_100u32, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
        ];
        for output in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            for source in sources.into_iter().filter(|&s| s >= output) {
                flat_with_no_alias(source, output);
            }
        }
    }

    /// A card under 44.1 kHz: a 44.1 or 48 kHz source is halved by
    /// Kaiser's formula's halfband (it passes to 10.8 kHz at 48 kHz), so
    /// the band is taken to `top`, about 0.4 of the card's rate. Measured
    /// (release, both drifts): -0.0000 dB; residuals -122.5 to
    /// -130.3 dBFS; aliases -121.9 to -129.9 dBFS.
    fn low_card_flat_with_no_alias(source: u32, output: u32, top: f64) {
        let r = measure_to(source, output, top);
        let at = format!("{source} Hz to {output} Hz, to {top} Hz");
        assert!(r.gain_db.abs() <= 0.01, "{at}: {:+.4} dB", r.gain_db);
        assert!(
            r.residual_dbfs <= -110.0,
            "{at}: residual {:.1} dBFS",
            r.residual_dbfs
        );
        assert!(
            r.alias_dbfs <= -110.0,
            "{at}: alias {:.1} dBFS",
            r.alias_dbfs
        );
        assert!(r.alias_tones > 0, "{at}: no tone could alias");
    }

    #[test]
    fn a_card_under_44_1_khz_is_flat_with_no_alias_in_its_band() {
        low_card_flat_with_no_alias(48_000, 16_000, 6_000.0);
        low_card_flat_with_no_alias(48_000, 22_050, 9_000.0);
    }

    #[test]
    #[ignore = "every pair: run in release"]
    fn every_card_under_44_1_khz_is_flat_with_no_alias_in_its_band() {
        for (source, output, top) in [
            (48_000u32, 16_000u32, 6_000.0),
            (48_000, 22_050, 9_000.0),
            (44_100, 16_000, 6_000.0),
            (44_100, 22_050, 9_000.0),
            (48_000, 24_000, 9_000.0),
            (48_000, 32_000, 12_000.0),
            (96_000, 32_000, 12_000.0),
        ] {
            low_card_flat_with_no_alias(source, output, top);
        }
    }

    /// A source that remembers the furthest frame read.
    struct Furthest(Option<u32>);

    impl FrameSource for Furthest {
        fn read_frames(&mut self, position: u32, out: &mut [f32]) {
            out.fill(0.0);
            let last = position.wrapping_add(out.len() as u32 - 1);
            self.0 = Some(self.0.map_or(last, |f| {
                if last.wrapping_sub(f) as i32 > 0 {
                    last
                } else {
                    f
                }
            }));
        }
    }

    #[test]
    fn the_reach_ahead_is_what_a_block_reads_past_its_end() {
        // (stream, output, reach ahead in stream frames): TAPS / 2 with no
        // halving; then 2^k * TAPS / 2 and the halfbands' delay.
        for (stream, output, reach) in [
            (48_000, 48_000, 48),
            (44_100, 48_000, 48),
            (48_000, 44_100, 48),
            (96_000, 96_000, 48),
            (96_000, 48_000, 2 * 48 + 45),
            (96_000, 44_100, 2 * 48 + 45),
            (192_000, 48_000, 4 * 48 + 13 + 2 * 45),
            (192_000, 44_100, 4 * 48 + 13 + 2 * 45),
            (88_200, 44_100, 2 * 48 + 81),
            (88_200, 48_000, 2 * 48 + 81),
            (176_400, 44_100, 4 * 48 + 13 + 2 * 81),
            (768_000, 44_100, 16 * 48 + 9 + 2 * 9 + 4 * 13 + 8 * 45),
        ] {
            let mut playout = Playout::new(1, stream, output);
            assert_eq!(playout.reach_ahead(), reach, "{stream} to {output}");
            // Blocks of 333 at several starting fractions: the furthest
            // frame read is the reach past the block's end, and less than
            // one more frame of what the kernel reads (2^k stream frames),
            // which no output frame uses: the kernel's last frame of the
            // grid, read whole.
            let step = stream as f64 / output as f64;
            for start in [0.0, 0.25, 0.5, 0.99] {
                playout.restart();
                let mut source = Furthest(None);
                let mut out = [0f32; 333];
                playout.read_at_step(&mut source, (1_000_001, start), step, &mut out);
                let (next, fraction) = playout.position().unwrap();
                let end = next as f64 + fraction;
                let furthest = source.0.unwrap() as f64;
                let past = furthest - end;
                let factor = playout.factor as f64;
                assert!(past >= reach as f64, "{stream} to {output}: {past} past");
                assert!(
                    past < reach as f64 + factor,
                    "{stream} to {output}: {past} past"
                );
            }
        }
    }

    #[test]
    #[ignore = "a measurement: prints every path's figures"]
    fn print_every_path() {
        let streams = [44_100u32, 48_000, 88_200, 96_000, 176_400, 192_000];
        let sources = [
            44_100u32, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
        ];
        for output in streams {
            for source in sources {
                if source as f64 >= output as f64 * 1.5 {
                    let r = measure(source, output);
                    println!(
                        "{source} -> {output} ({} stages): gain {:+.4} dB (20 kHz {:+.4}), residual {:.1} dBFS, alias < 20 kHz {:.1} dBFS (from {:.2} kHz)",
                        Playout::new(1, source, output).stages.len(),
                        r.gain_db, r.gain_20k_db, r.residual_dbfs, r.alias_dbfs, r.alias_from / 1e3
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod cache {
    //! The halved audio a playout keeps between blocks: never a frame made
    //! before audio it depends on had come.

    use super::*;

    /// A stream's ring, by hand: audio for every frame, which is held
    /// once written; a head; and whether it says what it holds (a playout
    /// keeps halved audio only from a source that does).
    #[derive(Clone)]
    struct Ring {
        channels: usize,
        base: u32,
        written: Vec<bool>,
        head: u32,
        tells: bool,
        late: u64,
        restarts: u64,
        /// Its generation (see [`FrameSource::generation`]).
        generation: u64,
        /// Frames given other audio, by index: 0 for the first.
        versions: Vec<u8>,
        /// Loads of the generation until it forgets all it held, just
        /// after that load (a reset between a block's first load and its
        /// reads); 0 for never.
        reset_after: u32,
        /// Every frame read, audio or marks only, while it was not yet
        /// there: what a ring counts as an underrun.
        not_yet: Vec<u32>,
    }

    impl Ring {
        fn sample(at: u32, channel: usize) -> f32 {
            let mut x = at.wrapping_mul(0x9e37_79b9) ^ (channel as u32).wrapping_mul(0x85eb_ca6b);
            x ^= x >> 15;
            x = x.wrapping_mul(0x2c1b_3c6d);
            x ^= x >> 12;
            (x as f32 / u32::MAX as f32 - 0.5) * 0.9
        }

        fn index(&self, at: u32) -> Option<usize> {
            let index = at.wrapping_sub(self.base) as usize;
            (index < self.written.len()).then_some(index)
        }

        fn state(&self, at: u32) -> FrameState {
            if self.head.wrapping_sub(at) as i32 <= 0 {
                FrameState::NotYet
            } else if self.index(at).is_some_and(|i| self.written[i]) {
                FrameState::Audio
            } else {
                FrameState::Lost
            }
        }
    }

    impl FrameSource for Ring {
        fn read_frames(&mut self, position: u32, out: &mut [f32]) {
            let mut marks = vec![FrameState::Audio; out.len() / self.channels];
            self.read_frames_marked(position, out, &mut marks);
        }

        fn read_frames_marked(&mut self, position: u32, out: &mut [f32], marks: &mut [FrameState]) {
            for (index, (frame, mark)) in out.chunks_exact_mut(self.channels).zip(marks).enumerate()
            {
                let at = position.wrapping_add(index as u32);
                *mark = self.state(at);
                if *mark == FrameState::NotYet {
                    self.not_yet.push(at);
                }
                for (channel, sample) in frame.iter_mut().enumerate() {
                    *sample = match *mark {
                        FrameState::Audio => Ring::sample(
                            at ^ (self.versions[self.index(at).unwrap()] as u32) << 24,
                            channel,
                        ),
                        _ => 0.0,
                    };
                }
            }
        }

        fn lost_frames(&mut self, position: u32, lost: &mut [bool]) {
            for (index, lost) in lost.iter_mut().enumerate() {
                *lost = self.state(position.wrapping_add(index as u32)) == FrameState::Lost;
            }
        }

        fn read_marks(&mut self, position: u32, marks: &mut [FrameState]) {
            for (index, mark) in marks.iter_mut().enumerate() {
                let at = position.wrapping_add(index as u32);
                *mark = self.state(at);
                if *mark == FrameState::NotYet {
                    self.not_yet.push(at);
                }
            }
        }

        fn newest(&mut self) -> Option<u32> {
            self.tells.then_some(self.head)
        }

        fn generation(&mut self) -> Option<u64> {
            let generation = self.tells.then_some(self.generation);
            if self.reset_after > 0 {
                self.reset_after -= 1;
                if self.reset_after == 0 {
                    self.generation += 2;
                    self.head = self.base;
                }
            }
            generation
        }

        fn arrived_late_frames(&mut self) -> u64 {
            self.late
        }

        fn restarts(&mut self) -> (u64, Option<u32>) {
            (self.restarts, None)
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// Plays the same stream through a playout that keeps halved audio and
    /// one that halves every block afresh, with packets that go missing and
    /// come late (none after its time, so the source never says late),
    /// and audio read close behind the newest frame: every block must come
    /// out the same, bit for bit.
    fn the_same_as_halving_afresh(stream: u32, output: u32, block: usize, seed: u64) -> u64 {
        let channels = 3;
        let start = 0xffff_f000u32; // 4,096 frames before the wrap: every case crosses it
        let packet = stream / 1000;
        let step = stream as f64 / output as f64;
        let blocks = (150.0f64).min(6e5 / (block as f64 * step)) as usize;
        let frames = 100_000 + (blocks as f64 * block as f64 * step) as usize + 100_000;
        let mut ring = Ring {
            channels,
            base: start.wrapping_sub(100_000),
            written: vec![false; frames],
            head: start.wrapping_sub(100_000),
            tells: true,
            late: 0,
            restarts: 0,
            generation: 0,
            versions: vec![0; frames],
            reset_after: 0,
            not_yet: Vec::new(),
        };
        let mut afresh = ring.clone();
        afresh.tells = false;
        let mut kept = Playout::new(channels, stream, output);
        let mut plain = Playout::new(channels, stream, output);
        let mut random = Random(seed);
        let mut missing: Vec<u32> = Vec::new();
        let mut target = start as f64;
        let reach = kept.reach_ahead() as f64;
        let mut out_kept = vec![0f32; block * channels];
        let mut out_plain = vec![0f32; block * channels];
        let mut wrapped = false;
        for _ in 0..blocks {
            // Packets up to somewhere around what this block needs: now
            // short of it, now well past it.
            let end = target + block as f64 * step + reach;
            let wanted =
                (end as i64 + random.below(6 * packet as u64) as i64 - 3 * packet as i64) as u32;
            while wanted.wrapping_sub(ring.head) as i32 > 0 {
                let first = ring.head;
                ring.head = first.wrapping_add(packet);
                if random.below(6) == 0 {
                    missing.push(first);
                } else {
                    for at in 0..packet {
                        let index = ring.index(first.wrapping_add(at)).unwrap();
                        ring.written[index] = true;
                    }
                }
            }
            // Some missing packets come, out of order, while still ahead.
            missing.retain(|&first| {
                let played = (target as i64 - first as i64) as i32 >= 0;
                if !played && random.below(3) == 0 {
                    for at in 0..packet {
                        let index = ring.index(first.wrapping_add(at)).unwrap();
                        ring.written[index] = true;
                    }
                    return false;
                }
                true
            });
            afresh.written.copy_from_slice(&ring.written);
            afresh.head = ring.head;
            let whole = target.floor();
            let at = (whole as i64 as u32, target - whole);
            kept.render(&mut ring, at, &mut out_kept);
            plain.render(&mut afresh, at, &mut out_plain);
            assert!(
                out_kept
                    .iter()
                    .zip(&out_plain)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "{stream} to {output} Hz, {block}-frame blocks: kept audio differs"
            );
            target += block as f64 * step * (1.0 + 30e-6);
            if target >= u32::MAX as f64 {
                target -= 4_294_967_296.0;
                wrapped = true;
            }
        }
        assert!(
            wrapped,
            "{stream} to {output} Hz, {block}-frame blocks: never wrapped"
        );
        assert_eq!(plain.cache_hits, 0);
        kept.cache_hits
    }

    #[test]
    fn kept_halved_audio_is_never_older_than_audio_that_came_late() {
        for (stream, output) in [
            (96_000, 48_000),
            (192_000, 48_000),
            (176_400, 44_100),
            (88_200, 48_000),
            (768_000, 44_100),
        ] {
            for (block, seed) in [(32, 1), (256, 2), (1024, 3)] {
                let hits = the_same_as_halving_afresh(stream, output, block, seed);
                assert!(hits > 0, "{stream} to {output} Hz: nothing was kept");
            }
        }
    }

    /// A ring's reader that does not say what it holds: a playout reading
    /// it halves every block afresh.
    struct Afresh(crate::ring::RingReader);

    impl FrameSource for Afresh {
        fn read_frames(&mut self, position: u32, out: &mut [f32]) {
            FrameSource::read_frames(&mut self.0, position, out);
        }

        fn lost_frames(&mut self, position: u32, lost: &mut [bool]) {
            FrameSource::lost_frames(&mut self.0, position, lost);
        }

        fn read_frames_marked(&mut self, position: u32, out: &mut [f32], marks: &mut [FrameState]) {
            FrameSource::read_frames_marked(&mut self.0, position, out, marks);
        }

        fn played_to(&mut self, end: u32) {
            FrameSource::played_to(&mut self.0, end);
        }

        fn arrivals(&mut self, position: u32, frames: u32) -> Option<(u32, u32)> {
            FrameSource::arrivals(&mut self.0, position, frames)
        }

        fn restarts(&mut self) -> (u64, Option<u32>) {
            FrameSource::restarts(&mut self.0)
        }

        fn arrived_late_frames(&mut self) -> u64 {
            FrameSource::arrived_late_frames(&mut self.0)
        }
    }

    /// What happens to the stream once the kept audio is warm.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Event {
        /// The ring forgets the stream and a new one is put at the same
        /// timestamps, with no restart counted (a restart whose packets
        /// all lay too far back, counted earlier).
        Reset,
        /// Frames held and not yet played are put again with other audio
        /// (an old stream's packet over a new one's).
        Rewrite,
        /// The same audio again (a duplicate, a second leg).
        Duplicate,
        /// A missing packet comes after part of it played.
        LateFill,
        /// A restart counted, then the ring forgotten.
        Restart,
        /// The target jumps 100 ms ahead.
        Jump,
    }

    fn ring_sample(at: u32, channel: usize, version: u32) -> f32 {
        Ring::sample(at ^ version.wrapping_mul(0x5bd1_e995), channel)
    }

    /// The same stream through a real ring, read by a playout that keeps
    /// halved audio and one that halves afresh: every block the same, bit
    /// for bit, through `event`. Returns the frames the first kept.
    fn through_a_ring(stream: u32, output: u32, block: usize, event: Event) -> u64 {
        let channels = 2;
        let packet = stream / 1000;
        let (mut writer, reader) = crate::ring::ring(channels, 1 << 17);
        let mut kept_source = reader.clone();
        let mut afresh = Afresh(reader);
        let mut kept = Playout::new(channels, stream, output);
        let mut plain = Playout::new(channels, stream, output);
        let step = stream as f64 / output as f64;
        let reach = kept.reach_ahead() as f64;
        // Starts a few blocks short of the u32 wrap, so most cases cross it.
        let start = u32::MAX - (6.0 * block as f64 * step) as u32 - 2_000;
        let mut target = start as f64;
        let mut next = start.wrapping_sub(20 * packet);
        let mut version = 0u32;
        let mut random = Random(0x2545_f491 ^ stream as u64 ^ block as u64);
        let mut missing: Vec<u32> = Vec::new();
        let audio = |first: u32, version: u32| -> Vec<f32> {
            (0..packet * channels as u32)
                .map(|i| {
                    ring_sample(
                        first.wrapping_add(i / channels as u32),
                        (i % channels as u32) as usize,
                        version,
                    )
                })
                .collect()
        };
        let event_at = 40;
        let mut out_kept = vec![0f32; block * channels];
        let mut out_plain = vec![0f32; block * channels];
        let mut hits_before = 0;
        for n in 0..80 {
            if n == event_at {
                hits_before = kept.cache_hits;
                let at = target as i64 as u32;
                match event {
                    Event::Reset | Event::Restart => {
                        if event == Event::Restart {
                            writer.note_restart();
                        }
                        writer.reset();
                        version += 1;
                        // The new stream from a little behind where
                        // playing is, as its packets arrive.
                        next = at.wrapping_sub(4 * packet);
                    }
                    Event::Rewrite | Event::Duplicate => {
                        // Every packet from the read position to the newest.
                        let mut first = at.wrapping_sub(at % packet);
                        let head = writer.head().unwrap();
                        while head.wrapping_sub(first.wrapping_add(packet)) as i32 >= 0 {
                            let v = match event {
                                Event::Rewrite => version + 7,
                                _ => version,
                            };
                            if !missing.contains(&first) {
                                writer.put(first, &audio(first, v));
                            }
                            first = first.wrapping_add(packet);
                        }
                    }
                    Event::LateFill => {
                        // The packet being played now, kept back since the
                        // start, comes; what of it played is late.
                        let first = at.wrapping_sub(at % packet);
                        writer.put(first, &audio(first, version));
                        let played = writer.played().unwrap();
                        let late = played.wrapping_sub(first) as i32;
                        writer.note_late(late.clamp(0, packet as i32) as u64);
                        missing.retain(|&m| m != first);
                    }
                    Event::Jump => target += stream as f64 * 0.1,
                }
            }
            // Packets up to around what this block needs.
            let end = target + block as f64 * step + reach;
            let wanted =
                (end as i64 + random.below(6 * packet as u64) as i64 - 3 * packet as i64) as u32;
            while wanted.wrapping_sub(next) as i32 > 0 {
                let first = next;
                next = next.wrapping_add(packet);
                // The packet the late fill brings is kept back.
                let late_one = event == Event::LateFill && n < event_at && {
                    let at = (start as f64 + event_at as f64 * block as f64 * step) as i64 as u32;
                    let due = at.wrapping_sub(at % packet);
                    first.wrapping_sub(due.wrapping_sub(2 * packet)) <= 4 * packet
                };
                if late_one || random.below(8) == 0 {
                    missing.push(first);
                } else {
                    writer.put(first, &audio(first, version));
                }
            }
            // Some missing packets come, out of order, before they play.
            let played = writer.played();
            missing.retain(|&first| {
                let ahead = played.is_none_or(|p| first.wrapping_sub(p) as i32 > 0);
                if ahead && random.below(3) == 0 && event != Event::LateFill {
                    writer.put(first, &audio(first, version));
                    return false;
                }
                true
            });
            let whole = target.floor();
            let at = (whole as i64 as u32, target - whole);
            kept.render(&mut kept_source, at, &mut out_kept);
            plain.render(&mut afresh, at, &mut out_plain);
            assert!(
                out_kept
                    .iter()
                    .zip(&out_plain)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "{stream} to {output} Hz, {block}-frame blocks, {event:?}: block {n} differs"
            );
            target += block as f64 * step * (1.0 + 30e-6);
            if target >= 4_294_967_296.0 {
                target -= 4_294_967_296.0;
            }
        }
        assert_eq!(plain.cache_hits, 0);
        assert!(
            hits_before > 0,
            "{stream} to {output} Hz, {event:?}: nothing kept before"
        );
        kept.cache_hits
    }

    #[test]
    fn through_a_ring_kept_audio_plays_what_halving_afresh_does() {
        for event in [
            Event::Reset,
            Event::Rewrite,
            Event::Duplicate,
            Event::LateFill,
            Event::Restart,
            Event::Jump,
        ] {
            for (stream, output, block) in [
                (192_000, 48_000, 32),
                (768_000, 44_100, 32),
                (96_000, 48_000, 256),
                (176_400, 44_100, 1024),
            ] {
                through_a_ring(stream, output, block, event);
            }
        }
    }

    #[test]
    fn nothing_read_while_a_change_is_under_way_is_kept() {
        // A writer stopped halfway through giving held frames other
        // audio: the generation stays odd over two blocks while the
        // frames change bit by bit. Kept or not, every block must be what
        // halving afresh gives.
        let frames = 400_000;
        let mut ring = Ring {
            channels: 2,
            base: 0,
            written: vec![true; frames],
            head: 300_000,
            tells: true,
            late: 0,
            restarts: 0,
            generation: 0,
            versions: vec![0; frames],
            reset_after: 0,
            not_yet: Vec::new(),
        };
        let (stream, output, block) = (192_000, 48_000, 32);
        let step = stream as f64 / output as f64;
        let mut kept = Playout::new(2, stream, output);
        let mut plain = Playout::new(2, stream, output);
        let mut out_kept = vec![0f32; block * 2];
        let mut out_plain = vec![0f32; block * 2];
        let mut target: f64 = 100_000.0;
        for n in 0..40 {
            let ahead = target as usize + 200;
            match n {
                // The change starts: odd, and the first half stored.
                20 => {
                    ring.generation += 1;
                    ring.versions[ahead..ahead + 100].fill(1);
                }
                // Still under way: the rest stored, still odd.
                21 => ring.versions[ahead - 128..ahead + 400].fill(1),
                // Done: even.
                22 => ring.generation += 1,
                _ => {}
            }
            let mut afresh = ring.clone();
            afresh.tells = false;
            let whole = target.floor();
            let at = (whole as u32, target - whole);
            kept.render(&mut ring, at, &mut out_kept);
            plain.render(&mut afresh, at, &mut out_plain);
            assert!(
                out_kept
                    .iter()
                    .zip(&out_plain)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "block {n} differs"
            );
            target += block as f64 * step;
        }
        assert!(kept.cache_hits > 0);
    }

    /// The room a mixer feed's playout reserves, for each pair of rates a
    /// receiver takes, at 64 channels and at the most its ring allows.
    #[test]
    #[ignore]
    fn print_reserved_bytes() {
        let streams = [
            44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
        ];
        let devices = [
            8_000, 16_000, 22_050, 32_000, 44_100, 48_000, 96_000, 192_000,
        ];
        for stream in streams {
            let most = (16usize << 20) / (stream as usize).next_power_of_two();
            for channels in [64, most.min(256)] {
                for device in devices {
                    let bytes = Playout::new(channels, stream, device).reserved_bytes();
                    println!(
                        "{stream} -> {device}, {channels} ch: {:.1} MiB",
                        bytes as f64 / (1 << 20) as f64
                    );
                }
            }
        }
    }

    #[test]
    fn a_block_read_again_counts_each_underrun_once() {
        // The ring forgets all it held just after a block's first load of
        // the generation: the block reads frames it kept as not yet there,
        // finds the generation moved, and reads them again.
        let frames = 200_000;
        let mut ring = Ring {
            channels: 1,
            base: 0,
            written: vec![true; frames],
            head: 150_000,
            tells: true,
            late: 0,
            restarts: 0,
            generation: 0,
            versions: vec![0; frames],
            reset_after: 0,
            not_yet: Vec::new(),
        };
        let (stream, output, block) = (192_000, 48_000, 32);
        let mut playout = Playout::new(1, stream, output);
        let mut out = vec![0f32; block];
        let mut target: f64 = 100_000.0;
        for n in 0..30 {
            if n == 20 {
                assert!(playout.cache_hits > 0);
                // Just after this block's first load.
                ring.reset_after = 1;
            }
            ring.not_yet.clear();
            let whole = target.floor();
            playout.render(&mut ring, (whole as u32, target - whole), &mut out);
            let mut read = ring.not_yet.clone();
            read.sort_unstable();
            let before = read.len();
            read.dedup();
            assert_eq!(read.len(), before, "block {n} counts a frame twice");
            if n == 20 {
                assert!(before > 0, "the reset is read");
            }
            target += block as f64 * stream as f64 / output as f64;
        }
    }

    #[test]
    fn kept_played_frames_are_audio_whatever_comes_after_the_check() {
        // The ring forgets everything just after a block's second load of
        // the generation: what the block plays was kept, and was audio
        // when checked, so nothing it plays is read as not yet there.
        let frames = 200_000;
        let mut ring = Ring {
            channels: 1,
            base: 0,
            written: vec![true; frames],
            head: 150_000,
            tells: true,
            late: 0,
            restarts: 0,
            generation: 0,
            versions: vec![0; frames],
            reset_after: 0,
            not_yet: Vec::new(),
        };
        let (stream, output, block) = (192_000, 48_000, 32);
        let mut playout = Playout::new(1, stream, output);
        let mut out = vec![0f32; block];
        let mut target: f64 = 100_000.0;
        for _ in 0..20 {
            let whole = target.floor();
            playout.render(&mut ring, (whole as u32, target - whole), &mut out);
            target += block as f64 * stream as f64 / output as f64;
        }
        let hits = playout.cache_hits;
        assert!(hits > 0);
        ring.reset_after = 2;
        ring.not_yet.clear();
        let whole = target.floor();
        playout.render(&mut ring, (whole as u32, target - whole), &mut out);
        assert!(playout.cache_hits > hits, "the block kept audio");
        assert_eq!(ring.head, ring.base, "the ring forgot after the check");
        assert!(
            ring.not_yet.is_empty(),
            "read after the check: {:?}",
            &ring.not_yet[..1]
        );
    }

    #[test]
    fn a_gap_behind_where_playing_starts_is_not_counted() {
        // A halved source is read from further behind the read position
        // (up to 294 frames at 192 kHz, 47 when not halved); a gap there,
        // before the kernel's own reach behind, is never played.
        for stream in [48_000, 192_000] {
            let mut ring = Ring {
                channels: 1,
                base: 0,
                written: vec![true; 100_000],
                head: 100_000,
                tells: true,
                late: 0,
                restarts: 0,
                generation: 0,
                versions: vec![0; 100_000],
                reset_after: 0,
                not_yet: Vec::new(),
            };
            ring.written[9_800..9_900].fill(false);
            let mut playout = Playout::new(1, stream, 48_000);
            let mut out = [0f32; 256];
            playout.render(&mut ring, (10_000, 0.0), &mut out);
            assert_eq!(playout.stats().gaps, 0, "{stream} Hz");
        }
    }

    #[test]
    fn a_jump_a_restart_or_late_audio_drops_what_was_kept() {
        let mut playout = Playout::new(1, 192_000, 48_000);
        let mut ring = Ring {
            channels: 1,
            base: 0,
            written: vec![true; 200_000],
            head: 200_000,
            tells: true,
            late: 0,
            restarts: 0,
            generation: 0,
            versions: vec![0; 200_000],
            reset_after: 0,
            not_yet: Vec::new(),
        };
        let mut out = [0f32; 256];
        playout.render(&mut ring, (10_000, 0.0), &mut out);
        playout.render(&mut ring, (11_024, 0.0), &mut out);
        assert!(playout.cache_hits > 0);
        // The same audio after a restart, read afresh.
        let hits = playout.cache_hits;
        playout.restart();
        playout.render(&mut ring, (12_048, 0.0), &mut out);
        assert_eq!(playout.cache_hits, hits);
        // A jump well past the steering's reach.
        playout.render(&mut ring, (100_000, 0.0), &mut out);
        assert_eq!(playout.cache_hits, hits);
        playout.render(&mut ring, (101_024, 0.0), &mut out);
        assert!(playout.cache_hits > hits);
        // Audio stored after its time, and a restart of the stream.
        for (late, restarts) in [(1, 0), (1, 1)] {
            (ring.late, ring.restarts) = (late, restarts);
            let hits = playout.cache_hits;
            let at = playout.position().unwrap();
            playout.render(&mut ring, at, &mut out);
            assert_eq!(playout.cache_hits, hits);
            let at = playout.position().unwrap();
            playout.render(&mut ring, at, &mut out);
            assert!(playout.cache_hits > hits);
        }
    }
}
