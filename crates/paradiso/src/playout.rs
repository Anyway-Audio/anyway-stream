// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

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
use crate::resample::{SincKernel, TAPS};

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
/// An error this large is a discontinuity, not drift: jump instead of slew.
const RESYNC_S: f64 = 0.05;
/// An error this large is more than callback timing noise (under 1 ms
/// measured): it is left out of the loop, and if it lasts [`STEP_BLOCKS`]
/// blocks it is a step, jumped instead of steered out. Steered at the rate
/// limit, a 10 ms step takes 10 s, all of it 1000 ppm off pitch.
const STEP_S: f64 = 0.002;
const STEP_BLOCKS: u32 = 3;

/// Source frames of working space set aside up front.
const RESERVED_FRAMES: usize = 16_384;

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

/// Reads a stream's frames out at a sound card's pace: resamples from the
/// stream's rate to the card's, steering its read rate to keep the read
/// position at a target on the media clock, and counts what it could not play
/// (see [`PlayoutStats`] and [`crate::delivery`]).
pub struct Playout {
    kernel: SincKernel,
    channels: usize,
    stream_rate: f64,
    device_rate: f64,
    /// Read position: the timestamp of a whole frame plus a fraction.
    position: Option<(u32, f64)>,
    integral: f64,
    smoothed_error_s: f64,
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
    pub fn new(channels: usize, stream_rate: u32, device_rate: u32) -> Self {
        let cutoff = (device_rate as f64 / stream_rate as f64).min(1.0);
        Playout {
            kernel: SincKernel::new(cutoff),
            channels,
            stream_rate: stream_rate as f64,
            device_rate: device_rate as f64,
            position: None,
            integral: 0.0,
            smoothed_error_s: 0.0,
            off_blocks: 0,
            // Room for any block a sound card is likely to ask for, so
            // that rendering does not have to ask for memory.
            block: Vec::with_capacity(RESERVED_FRAMES * channels),
            lost: Vec::with_capacity(RESERVED_FRAMES),
            fade_frames: stream_rate as usize / 1000,
            counted: None,
            stats: PlayoutStats::default(),
            marks: Vec::with_capacity(RESERVED_FRAMES),
            accountant: Accountant::new(device_rate as u64 / 50),
            count_jump: false,
            last_resync: None,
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
    }

    /// Jumps to the next block's target, as [`Playout::restart`] does, and
    /// counts it as one resync: for a target known to have moved, such as
    /// a stream re-anchored on a new media clock offset.
    pub fn resync(&mut self) {
        self.position = None;
        self.count_jump = true;
    }

    /// The stream position of the next frame to be produced.
    pub fn position(&self) -> Option<(u32, f64)> {
        self.position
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

        // How far the read position is from where it should be.
        let error_s = self.position.map(|(whole, fraction)| {
            (target.0.wrapping_sub(whole) as i32 as f64 + (target.1 - fraction)) / self.stream_rate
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
                self.count_jump = false;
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
        let step = self.stream_rate / self.device_rate * (1.0 + correction);

        // The source frames this block touches, with the kernel's reach on
        // either side.
        let end = fraction + frames as f64 * step;
        let source_frames = end.ceil() as usize + TAPS;
        self.block.resize(source_frames * channels, 0.0);
        let first = whole.wrapping_sub((TAPS / 2 - 1) as u32);
        self.marks.resize(source_frames, FrameState::Audio);
        // Said before the read, not after: a packet stored while this
        // block is rendered (0.6 ms in a debug build) came after the
        // frames it plays were read, so after their time, and its
        // receiver must see that when it stores it. Said after, it was
        // played as silence and never counted as having come late.
        source.played_to(whole.wrapping_add(end.floor() as u32));
        source.read_frames_marked(first, &mut self.block, &mut self.marks);

        // Lost audio, looked for a fade's length either side of what was
        // read so that a gap just before or after this block still ramps.
        let fade = self.fade_frames;
        self.lost.resize(source_frames + 2 * fade, false);
        source.lost_frames(first.wrapping_sub(fade as u32), &mut self.lost);
        if self.lost.contains(&true) {
            fade_within(&mut self.block, channels, &self.lost, fade, fade);
        }
        // Count each run once, over the frames this block moves past.
        let passed = end.floor() as usize + TAPS / 2 - 1;
        for (index, lost) in self.lost[fade..fade + passed].iter().enumerate() {
            let at = first.wrapping_add(index as u32);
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

        for (index, frame) in out.chunks_exact_mut(channels).enumerate() {
            let at = fraction + index as f64 * step;
            let base = at.floor();
            let source = &self.block[base as usize * channels..];
            self.kernel.interpolate(source, channels, at - base, frame);
        }

        // What was played, frame by frame: each output frame is what the
        // stream frame at (or just before) its read position was.
        for index in 0..frames {
            let at = fraction + index as f64 * step;
            let base = at.floor() as usize;
            let media = whole.wrapping_add(base as u32);
            match self.marks[base + TAPS / 2 - 1] {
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
                        false => play_local_ns
                            .map(|ns| ns + (index as f64 * 1e9 / self.device_rate).round() as i64),
                    };
                    self.accountant.silent(1, Some(media), local_ns);
                }
            }
        }

        self.position = Some((whole.wrapping_add(end.floor() as u32), end - end.floor()));
        self.accountant.publish();
        self.stats.error_frames = self.smoothed_error_s * self.stream_rate;
        self.stats.correction_ppm = correction * 1e6;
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
/// No offset is raised beyond this; the receiver's buffer holds twice it.
pub const MAX_OFFSET_MS: u32 = 250;
/// The same for an offset that is told how late packets run, which is
/// what a receiver on Wi-Fi uses: stalls of 300 to 640 ms were measured
/// there. The receiver's buffer must hold twice it.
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
/// soon as the card's delay or late audio shows it is short, never lowered,
/// and each raise asks the caller to [`Playout::restart`] once rather than
/// play partial blocks.
#[derive(Debug, Clone)]
pub struct LinkOffset {
    frames: u32,
    /// Added to the card's delay to make an automatic offset; `None` when
    /// the offset was chosen.
    network: Option<u32>,
    settle_left: u32,
    settle_need: u32,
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
    /// and no more than `ceiling_frames` in all. The network's part is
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
        }
    }

    /// The offset now, in frames at the sample rate the [`LinkOffset`] was built
    /// with. It is raised when the card cannot meet it, and never lowered.
    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// Times the offset was raised after it was set.
    pub fn raises(&self) -> u32 {
        self.raises
    }

    /// Before each block. `card_frames` is what the card needs, in stream
    /// frames: its delay from this request to playing the block's first
    /// frame, the block, and the resampler's reach ahead. `block_frames` is
    /// the block's length in stream frames.
    pub fn before_block(&mut self, card_frames: u32, block_frames: u32) -> OffsetStep {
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
            self.frames = self.frames.min(self.ceiling);
            return OffsetStep::Play { raised: false };
        }
        if card_frames + self.headroom > self.frames {
            let more = self.network.unwrap_or(self.headroom);
            return OffsetStep::Play {
                raised: self.raise_to(card_frames + more),
            };
        }
        OffsetStep::Play { raised: false }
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
        let raised = self.raise_to(self.frames + late.worst + self.headroom);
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
    /// nothing arrives while a block waits. Returns whether the offset was
    /// raised.
    pub fn cover_network(&mut self, late_frames: u32) -> bool {
        let Some(network) = self.network.filter(|_| !self.fixed_network) else {
            return false;
        };
        // Only once what is allowed has been outrun, and then with room,
        // so that a figure creeping up does not mean a raise each time.
        if late_frames <= network {
            return false;
        }
        let needed = late_frames + self.spare;
        self.network = Some(needed);
        // While the card is still being learned, the offset is yet to be
        // set and will take this into account.
        self.settle_left == 0 && self.raise_to(self.settle_need + needed)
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
        self.settle_left == 0 && self.raise_to(self.settle_need + needed)
    }

    fn raise_to(&mut self, frames: u32) -> bool {
        // Any raise but one from late audio is kept for good.
        self.last_late_raise = None;
        let frames = frames.min(self.ceiling);
        if frames <= self.frames {
            return false;
        }
        self.frames = frames;
        self.raises += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    use paradiso_proto::pcm::Encoding;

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
            let card = (ahead + 512.0).ceil() as u32 + (TAPS / 2) as u32;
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
                    let needed = next.wrapping_add((TAPS / 2) as u32);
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
