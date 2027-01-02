// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Sound card input and output through the system's audio API.

#![deny(missing_docs)]

use std::error::Error;
use std::fmt::Display;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};

use anyway_stream::anchor::MediaAnchor;
use anyway_stream::capture::{self, CaptureReader};
use anyway_stream::clock::{ClockSource, MediaClock};
use anyway_stream::delivery::{DeliveryCounts, DeliveryLog, RunCursor};
use anyway_stream::levels::{Levels, Tap};
use anyway_stream::net::local_now_ns;
use anyway_stream::output_guard::{GuardCounters, GuardCounts, OutputLimit};
use anyway_stream::playout::{LinkOffset, ResyncRule};
use anyway_stream::ring::RingReader;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{FromSample, InputCallbackInfo, OutputCallbackInfo, SampleFormat, SizedSample, I24};

mod blocks;
mod card;
mod input_priority;
pub mod mixer;
mod outputs;
// Public for the allocation tests only: its tuning is not part of the API.
#[doc(hidden)]
pub mod pace;

use blocks::{Blocks, Grown, Lent};
use pace::{Direction, Pacer};

pub use input_priority::InputPriority;

pub use mixer::{
    feed_state, FeedConfig, FeedId, FeedSet, FeedState, Mixer, MixerCommand, MAX_FEEDS,
};

pub use outputs::{default_output, output_holds, outputs, OutputInfo};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

fn device_id(device: &cpal::Device) -> String {
    device
        .id()
        .map(|id| id.to_string())
        .unwrap_or_else(|_| "unknown".into())
}

/// What tells devices apart when their names are the same: on Linux, ALSA
/// offers one card under many names (hw, plughw, front, surround51, ...),
/// all described alike, and the second line of the description says which
/// one this is.
fn device_hint(device: &cpal::Device) -> Option<String> {
    let description = device.description().ok()?;
    let hint = description.extended().nth(1)?.to_string();
    (hint != description.name()).then_some(hint)
}

/// A device as `--device` sees it.
#[derive(Debug, Clone, PartialEq)]
struct Candidate {
    name: String,
    /// Unique and stable, such as `alsa:hw:CARD=1,DEV=0`.
    id: String,
    hint: Option<String>,
}

impl Candidate {
    fn of(device: &cpal::Device) -> Self {
        Candidate {
            name: device_name(device),
            id: device_id(device),
            hint: device_hint(device),
        }
    }
}

/// Which device `wanted` means: an id, whole or without its `host:`
/// prefix, or else part of exactly one device's name. A part that fits
/// several devices is refused, with their ids, rather than guessed at.
fn choose(candidates: &[Candidate], wanted: &str) -> std::result::Result<usize, String> {
    let without_host = |id: &str| {
        id.split_once(':')
            .map_or(id.to_string(), |(_, rest)| rest.to_string())
    };
    if let Some(index) = candidates
        .iter()
        .position(|c| c.id == wanted || without_host(&c.id) == wanted)
    {
        return Ok(index);
    }
    let part = wanted.to_lowercase();
    let matches: Vec<usize> = (0..candidates.len())
        .filter(|&i| candidates[i].name.to_lowercase().contains(&part))
        .collect();
    match matches.as_slice() {
        [] => Err(format!(
            "no device named like \"{wanted}\" (see `anyway devices`)"
        )),
        [only] => Ok(*only),
        several => {
            let mut message = format!(
                "\"{wanted}\" fits {} devices; name one by its id:",
                several.len()
            );
            for &i in several {
                let c = &candidates[i];
                message.push_str(&format!("\n  {}  \"{}\"", c.id, c.name));
                if let Some(hint) = &c.hint {
                    message.push_str(&format!("  ({hint})"));
                }
            }
            Err(message)
        }
    }
}

fn find_device(
    devices: impl Iterator<Item = cpal::Device>,
    wanted: &str,
    direction: &str,
) -> Result<cpal::Device> {
    let mut devices: Vec<cpal::Device> = devices.collect();
    let candidates: Vec<Candidate> = devices.iter().map(Candidate::of).collect();
    let index = choose(&candidates, wanted).map_err(|e| format!("{direction}: {e}"))?;
    Ok(devices.swap_remove(index))
}

/// Prints the host's sound devices to standard output, outputs then inputs,
/// one per line: direction, id, name, the device's default sample rate and
/// channel count (or `unavailable`), and `(default)` on the default of each
/// direction. A device whose name does not tell it from another gets a hint
/// from the system's longer description. A last line says that `--device` and
/// `--input-device` take an id, or part of a name that fits one device.
///
/// # Errors
///
/// The system's error if it cannot list the devices.
pub fn list_devices() -> Result<()> {
    let host = cpal::default_host();
    let show = |direction: &str, device: &cpal::Device, config, default: &Option<String>| {
        let c = Candidate::of(device);
        let config = match config {
            Ok(c) => {
                let c: &cpal::SupportedStreamConfig = &c;
                format!("{} Hz, {} channels", c.sample_rate(), c.channels())
            }
            Err(_) => "unavailable".to_string(),
        };
        let mark = if Some(&c.id) == default.as_ref() {
            "  (default)"
        } else {
            ""
        };
        let hint = c.hint.map(|h| format!("  ({h})")).unwrap_or_default();
        println!(
            "{direction:<6}  {:<40}  \"{}\"  {config}{mark}{hint}",
            c.id, c.name
        );
    };
    let default = host.default_output_device().map(|d| device_id(&d));
    for device in host.output_devices()? {
        show("output", &device, device.default_output_config(), &default);
    }
    let default = host.default_input_device().map(|d| device_id(&d));
    for device in host.input_devices()? {
        show("input", &device, device.default_input_config(), &default);
    }
    println!("\n--device and --input-device take an id, or part of a name that fits one device.");
    Ok(())
}

/// In [`PlayerStats`]' resync figures: there was nothing to measure.
pub(crate) const NOT_KNOWN: i64 = i64::MIN;

/// A counted resync, with what the card's callback and the clock did in
/// the block it was made in, to tell the PTP model moving from the card's
/// callback timing moving (see [`PlayerStats::last_resync_detail`]).
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct ResyncDetail {
    /// Which rule made the playout jump.
    pub rule: ResyncRule,
    /// How far off the read position was, in ms.
    pub error_ms: f64,
    /// How far ahead of the converter the callback said the block was, in
    /// ms.
    pub ahead_ms: f64,
    /// How far the block's local time moved since the block before, less
    /// the time of the frames that block played, in ms: nought for a
    /// callback that keeps time with its frames. `None` with no block
    /// before.
    pub callback_moved_ms: Option<f64>,
    /// How far the clock model, republished since the block before, moved
    /// PTP time at this block's local time, in ms. `None` when it was not
    /// republished.
    pub model_moved_ms: Option<f64>,
    /// The rate correction at that moment, in ppm.
    pub correction_ppm: f64,
}

impl Display for ResyncDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ahead {:.3} ms; callback ", self.ahead_ms)?;
        match self.callback_moved_ms {
            Some(ms) => write!(f, "{ms:+.3} ms against its frames")?,
            None => write!(f, "first block")?,
        }
        match self.model_moved_ms {
            Some(ms) => write!(f, "; clock model republished, PTP time {ms:+.3} ms")?,
            None => write!(f, "; clock model unchanged")?,
        }
        write!(f, "; correction {:+.1} ppm", self.correction_ppm)
    }
}

/// Whether a feed has begun to sound ([`PlayerStats::start`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeedStart {
    /// It is not there yet: the feeds before it are still heard on its
    /// outputs, and must stay with their channels. It may begin in any block,
    /// also before this is acted on, or be in the middle of its fade.
    #[default]
    Waiting,
    /// It has taken its outputs over: its fade in (5 ms) is done, and nothing
    /// of the feeds before it is heard there any more. They and the channels
    /// they read can go now, in the same moment. This stays so once the feed
    /// is gone.
    Began,
    /// It was let go without having begun (taken back, refused, or gone with
    /// the output, once that is dropped): the feeds before it kept their
    /// outputs. An output whose card stands still says nothing until then.
    Never,
}

/// What the playout loop is doing, readable from another thread.
///
/// A feed that waits ([`FeedStart::Waiting`]) is played all the same, unheard:
/// all that is counted here (audio, silence, gaps, resyncs, raises) is then of
/// audio nobody hears, and says nothing of the output.
#[derive(Default)]
pub struct PlayerStats {
    pub(crate) correction_ppb: AtomicI64,
    pub(crate) error_us: AtomicI64,
    pub(crate) resyncs: AtomicU64,
    /// Smallest gap seen between the last frame a block needed and the
    /// newest frame received, in microseconds; negative means silence was
    /// played. `i64::MAX` when no block has run since it was last read.
    pub(crate) margin_us: AtomicI64,
    /// Stream frames read before they had arrived (see
    /// [`PlayerStats::underrun_frames`]).
    pub(crate) underrun_frames: AtomicU64,
    /// The link offset in use, in microseconds; 0 while the card is still
    /// being learned.
    pub(crate) offset_us: AtomicI64,
    /// Times the offset had to be raised.
    pub(crate) offset_raises: AtomicU64,
    /// [`FeedStart`], as a number.
    pub(crate) start: AtomicU8,
    /// Runs of lost audio played, faded at their edges.
    pub(crate) gaps: AtomicU64,
    /// The worst lateness beyond what any delay covers, in microseconds,
    /// since last taken; 0 for none (see [`PlayerStats::take_late_beyond_ms`]).
    pub(crate) late_beyond_us: AtomicI64,
    /// The last counted resync: its rule's code ([`ResyncRule::code`]; 0
    /// for none yet) and how far off the read position was.
    pub(crate) last_resync_rule: AtomicU8,
    pub(crate) last_resync_error_us: AtomicI64,
    /// With it, what the callback and the clock did (see
    /// [`ResyncDetail`]): its `ahead`; how far its local time moved beyond
    /// the frames played since the block before ([`NOT_KNOWN`] for no block
    /// before); how far the clock model's PTP time moved, if it was
    /// republished since ([`NOT_KNOWN`] if not); the rate correction, in
    /// parts per billion. Written before the rule, which is released.
    pub(crate) resync_ahead_us: AtomicI64,
    pub(crate) resync_callback_ns: AtomicI64,
    pub(crate) resync_model_ns: AtomicI64,
    pub(crate) resync_ppb: AtomicI64,
    /// What the feed's playout handed to the card.
    pub(crate) delivery: Arc<DeliveryLog>,
}

impl PlayerStats {
    /// Whether the feed has begun to sound. One load.
    ///
    /// How long that takes from [`Output::add`] is not fixed: on a card that
    /// has run for 200 ms, a stream received already begins in the next
    /// block, one that is new once its delay's worth has come. So don't take
    /// a young feed for a silent one: to take back a feed nobody has heard,
    /// use [`Output::remove_unheard`].
    ///
    /// Nor is there a longest: while another feed is heard on one of its
    /// outputs, a feed waits until its stream is there. A stream of which
    /// nothing comes in time to be heard never takes over; one that comes with holes does, after
    /// 2 s at most of packets with no gap, and after 200 ms from a feed whose
    /// own stream has brought nothing for 5 s (a feed whose stream has
    /// brought no packet since it was added counts as gone at once, not
    /// after 5 s). Alone on its outputs a feed
    /// begins after 200 ms, silent or not.
    pub fn start(&self) -> FeedStart {
        match self.start.load(Ordering::Acquire) {
            0 => FeedStart::Waiting,
            1 => FeedStart::Began,
            _ => FeedStart::Never,
        }
    }

    /// Its feed is done with: [`FeedStart::Never`] unless it had begun.
    pub(crate) fn never_began(&self) {
        if self.start() == FeedStart::Waiting {
            self.set_start(FeedStart::Never);
        }
    }

    pub(crate) fn set_start(&self, start: FeedStart) {
        let start = match start {
            FeedStart::Waiting => 0,
            FeedStart::Began => 1,
            FeedStart::Never => 2,
        };
        self.start.store(start, Ordering::Release);
    }

    /// (rate correction in ppm, distance from target in ms, resyncs)
    pub fn read(&self) -> (f64, f64, u64) {
        (
            self.correction_ppb.load(Ordering::Relaxed) as f64 / 1e3,
            self.error_us.load(Ordering::Relaxed) as f64 / 1e3,
            self.resyncs.load(Ordering::Relaxed),
        )
    }

    /// How late audio has been arriving, in ms, at worst, since last asked,
    /// when it was later than any delay can cover (250 ms): it plays as
    /// silence, counted as packets late. `None` when it has not been.
    pub fn take_late_beyond_ms(&self) -> Option<f64> {
        let us = self.late_beyond_us.swap(0, Ordering::Relaxed);
        (us > 0).then_some(us as f64 / 1e3)
    }

    /// The last counted resync of [`PlayerStats::read`]: which rule made
    /// the playout jump, and how far off its read position was, in ms.
    pub fn last_resync(&self) -> Option<(ResyncRule, f64)> {
        let rule = ResyncRule::from_code(self.last_resync_rule.load(Ordering::Acquire))?;
        Some((
            rule,
            self.last_resync_error_us.load(Ordering::Relaxed) as f64 / 1e3,
        ))
    }

    /// The last counted resync as [`PlayerStats::last_resync`], with what
    /// the callback and the clock did in its block.
    pub fn last_resync_detail(&self) -> Option<ResyncDetail> {
        let rule = ResyncRule::from_code(self.last_resync_rule.load(Ordering::Acquire))?;
        let ms = |ns: i64| (ns != NOT_KNOWN).then_some(ns as f64 / 1e6);
        Some(ResyncDetail {
            rule,
            error_ms: self.last_resync_error_us.load(Ordering::Relaxed) as f64 / 1e3,
            ahead_ms: self.resync_ahead_us.load(Ordering::Relaxed) as f64 / 1e3,
            callback_moved_ms: ms(self.resync_callback_ns.load(Ordering::Relaxed)),
            model_moved_ms: ms(self.resync_model_ns.load(Ordering::Relaxed)),
            correction_ppm: self.resync_ppb.load(Ordering::Relaxed) as f64 / 1e3,
        })
    }

    /// (link offset in ms, times raised), once the card has been learned.
    pub fn offset(&self) -> Option<(f64, u64)> {
        let us = self.offset_us.load(Ordering::Relaxed);
        (us > 0).then(|| (us as f64 / 1e3, self.offset_raises.load(Ordering::Relaxed)))
    }

    /// Runs of lost audio played so far: holes behind the newest frame
    /// received, each counted once and faded at its edges. A stream that
    /// stops or stalls is not a gap here, and the length of a gap is not
    /// counted; [`PlayerStats::delivery`] counts both.
    pub fn gaps(&self) -> u64 {
        self.gaps.load(Ordering::Relaxed)
    }

    /// Stream frames the playout read before they had arrived, as it
    /// always has: every frame of each read counts, the resampler's reach
    /// of 48 frames ahead and the overlap between one block's read and the
    /// next included, so it runs high while audio is late; and frames lost
    /// behind the newest one received do not count at all. Not the frames
    /// played as silence: see [`PlayerStats::delivery`] for those.
    pub fn underrun_frames(&self) -> u64 {
        self.underrun_frames.load(Ordering::Relaxed)
    }

    /// Every device frame this feed's playout has handed to the card since
    /// the feed was added, counted once as audio or as silence (see
    /// [`anyway_stream::delivery`]), with the run of silence under way. Frames
    /// played while the card was being learned, or before there was a
    /// clock, are silence too. Counted before the mixer's gains: a feed
    /// fading in or out, or whose outputs a later feed took, still counts
    /// its audio as audio. Its long runs are those of 20 ms or more at the
    /// card's rate. Read without a lock, though it waits out a block being
    /// published (see [`DeliveryLog::try_counts`]); for how to count
    /// dropouts from it, see [`anyway_stream::delivery`].
    pub fn delivery(&self) -> DeliveryCounts {
        self.delivery.counts()
    }

    /// The runs of silence this feed has played, from its first, in order,
    /// as each ends (see [`RunCursor`]). Each call gives a cursor of its own.
    pub fn silence_runs(&self) -> RunCursor {
        self.delivery.cursor()
    }

    /// Where [`PlayerStats::delivery`] and [`PlayerStats::silence_runs`]
    /// are read from.
    pub fn delivery_log(&self) -> Arc<DeliveryLog> {
        self.delivery.clone()
    }

    /// The tightest margin, in ms, since this was last called: how long
    /// before it was needed the audio arrived. Negative means it was late.
    pub fn take_margin_ms(&self) -> Option<f64> {
        let margin = self.margin_us.swap(i64::MAX, Ordering::Relaxed);
        (margin != i64::MAX).then_some(margin as f64 / 1e3)
    }
}

/// A running output stream playing one feed. Playback stops when this is
/// dropped.
pub struct Player {
    output: Output,
    /// The playout loop's counters, readable while it runs.
    pub stats: Arc<PlayerStats>,
    /// The device and its format, as a line to show: name, sample rate,
    /// channels and sample format.
    pub description: String,
}

impl Player {
    /// The last error the device reported, such as its being unplugged;
    /// `None` while it is healthy.
    pub fn failed(&self) -> Option<String> {
        self.output.failed()
    }

    /// The device's sample rate: the rate of the frames counted by
    /// [`PlayerStats::delivery`].
    pub fn device_rate(&self) -> u32 {
        self.output.rate()
    }

    /// What the guard at the card changed (see [`Output::guarded`]).
    pub fn guarded(&self) -> GuardCounts {
        self.output.guarded()
    }
}

/// The largest block, in device frames, that space is set aside for. A
/// larger one still plays, but the callback has to ask for memory once.
const RESERVED_FRAMES: usize = 8192;

/// Writes float samples to a sound card's own sample type, as `cpal`'s
/// conversion does, with no guard: for 16- and 32-bit integers values
/// beyond full scale saturate, but for 24-bit ones +1.0 and above wrap
/// (see [`anyway_stream::output_guard`]). Only [`to_card`] calls it.
fn to_device<T: FromSample<f32>>(floats: &[f32], out: &mut [T]) {
    for (out, float) in out.iter_mut().zip(floats) {
        *out = T::from_sample_(*float);
    }
}

/// What an output may do beyond the defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OutputOptions {
    /// Let samples beyond full scale through to a float card unclamped, for
    /// a card or a program after it that has headroom. Refused for an
    /// integer card, which is always clamped to its full scale. Samples
    /// that are not numbers are silenced either way. Off by default.
    pub card_headroom: bool,
}

impl OutputOptions {
    /// [`OutputOptions::card_headroom`] set to `on`.
    pub fn with_card_headroom(mut self, on: bool) -> OutputOptions {
        self.card_headroom = on;
        self
    }
}

/// The guard's limit for a card of `format`: its full scale, or none for a
/// float card given headroom. Refused for a format no output plays, and
/// for headroom on an integer card.
fn card_limit(
    format: SampleFormat,
    options: OutputOptions,
) -> std::result::Result<OutputLimit, String> {
    let bits = match format {
        SampleFormat::F32 if options.card_headroom => return Ok(OutputLimit::FLOAT_HEADROOM),
        SampleFormat::F32 => return Ok(OutputLimit::FLOAT),
        SampleFormat::I32 => 32,
        SampleFormat::I24 => 24,
        SampleFormat::I16 => 16,
        other => {
            return Err(format!(
                "output device uses {other} samples; float and 16-, 24- and 32-bit integer are supported"
            ))
        }
    };
    if options.card_headroom {
        return Err(format!(
            "headroom above full scale needs a float card; this one takes {format} samples, \
             and is always clamped to its full scale"
        ));
    }
    Ok(OutputLimit::integer(bits))
}

/// Writes one block to a card: guards the floats in place for the card
/// (`limit`, counted in `counters`), then converts them to its own sample
/// type. Asks for no memory and takes no lock.
fn to_card<T: FromSample<f32>>(
    floats: &mut [f32],
    out: &mut [T],
    limit: OutputLimit,
    counters: &GuardCounters,
) {
    let n = floats.len().min(out.len());
    counters.guard(&mut floats[..n], limit);
    to_device(&floats[..n], out);
}

/// The last thing done to a block on its way to a card: guarded to the
/// card's full scale, then measured as the card gets it, if its output is
/// measured at all and somebody watches. Asks for no memory and takes no
/// lock.
struct CardEnd {
    guard: Arc<GuardCounters>,
    tap: Option<Tap>,
}

impl CardEnd {
    /// For a float card, whose own block `data` is.
    fn floats(&mut self, data: &mut [f32], limit: OutputLimit) {
        self.guard.guard(data, limit);
        self.measure(data);
    }

    /// For an integer card: `floats` converted into its block `out`.
    fn convert<T: FromSample<f32>>(
        &mut self,
        floats: &mut [f32],
        out: &mut [T],
        limit: OutputLimit,
    ) {
        to_card(floats, out, limit, &self.guard);
        self.measure(floats);
    }

    fn measure(&mut self, block: &[f32]) {
        if let Some(tap) = &mut self.tap {
            tap.measure(block);
        }
    }
}

/// Reads a sound card's own sample type as floats.
fn from_device<T: Copy>(samples: &[T], out: &mut [f32])
where
    f32: FromSample<T>,
{
    for (out, sample) in out.iter_mut().zip(samples) {
        *out = f32::from_sample_(*sample);
    }
}

/// The block to open a card at first. Left to itself a raw ALSA device can
/// choose blocks of 16,384 frames (a third of a second), far more than any
/// link offset should cover, so on Linux a block of about 10 ms is asked
/// for ([`blocks::first_block`]), and a larger one if the card runs over at
/// it (see [`blocks`]). PipeWire already uses that and is unchanged by the
/// request. Elsewhere the system chooses: `None`.
fn first_block(supported: &cpal::SupportedStreamConfig) -> Option<u32> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    blocks::first_block(supported.sample_rate(), supported.buffer_size())
}

/// `config`, at blocks of `frames` (`None`: the system's choice).
fn at_block(mut config: cpal::StreamConfig, frames: Option<u32>) -> cpal::StreamConfig {
    if let Some(frames) = frames {
        config.buffer_size = cpal::BufferSize::Fixed(frames);
    }
    config
}

/// How long after its capture audio read in short blocks can be sent, in ms: a
/// block of about 5 ms, the resampler's reach (1 ms) and a spare. Two USB cards
/// had handed a block over 6.7 ms after its first frame at worst in five
/// minutes, and 9.0 ms with every processor busy and no real-time priority
/// (2026-12-31).
const SHORT_CAPTURE_DELAY_MS: f64 = 12.0;

/// The block to open an input at first, and the delay after capture its audio
/// can be sent at. With `short`, blocks of about 5 ms, half of what
/// [`first_block`] asks for, if the card would take them; else as ever, at the
/// default delay.
fn input_block(supported: &cpal::SupportedStreamConfig, short: bool) -> (Option<u32>, f64) {
    let rate = supported.sample_rate();
    // It asks for 10 ms at the rate it is given.
    let frames = blocks::first_block(rate / 2, supported.buffer_size());
    match frames.filter(|f| u64::from(*f) * 1000 <= u64::from(rate) * 6) {
        Some(frames) if short => (Some(frames), SHORT_CAPTURE_DELAY_MS),
        _ => (first_block(supported), capture::DEFAULT_CAPTURE_DELAY_MS),
    }
}

/// Whether the input of this id is a USB sound card's own hardware, by Linux's
/// list of cards at `cards` (`/proc/asound`). Short blocks were measured on
/// these alone. cpal keeps two blocks in a card's buffer, and the kernel's
/// loopback card, which runs by the system's 4 ms tick, overran 1,508 times in
/// 25 s at two of 256 frames (Raspberry Pi 5, 2026-12-31).
fn is_usb_card(id: &str, cards: &std::path::Path) -> bool {
    let Some(card) = id.strip_prefix("alsa:hw:CARD=") else {
        return false;
    };
    let card = card.split(',').next().unwrap_or_default();
    // A card is named by its number or by its short name, which is a link there.
    let folder = match card.parse::<u32>() {
        Ok(number) => format!("card{number}"),
        Err(_) => card.to_string(),
    };
    !folder.is_empty() && !folder.contains(['/', '.']) && cards.join(folder).join("usbid").exists()
}

/// The inputs that did not keep up at short blocks since this program started,
/// by id: they are opened as ever from then on.
static NOT_SHORT: Mutex<std::collections::BTreeSet<String>> =
    Mutex::new(std::collections::BTreeSet::new());

fn lock_not_short() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<String>> {
    NOT_SHORT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether the input of this id is to be read in short blocks: asked for, on a
/// USB card's own hardware on Linux, and not one that did not keep up so.
fn reads_short(asked: bool, id: &str, cards: &std::path::Path) -> bool {
    asked && cfg!(target_os = "linux") && is_usb_card(id, cards) && !lock_not_short().contains(id)
}

/// What becomes of an input that keeps running over at the largest block it may
/// have.
#[derive(Debug, PartialEq)]
enum KeepsOverrunning {
    /// It was read in short blocks: it has failed, with these words. Opened
    /// again it is not read so, at the default delay, which covers longer ones.
    OpenAgain(String),
    /// It runs on, with breaks, and its owner is told these words; `raise` when
    /// a longer capture delay would let its block grow.
    Alert { words: String, raise: bool },
}

/// What becomes of the input of this id, opened for `delay`, that keeps running
/// over at `frames`, where `limit` keeps its block from growing. One read in
/// short blocks is not read so again while this program runs.
fn keeps_overrunning(
    id: &str,
    delay: Delay,
    frames: u32,
    rate: u32,
    limit: blocks::Limit,
) -> KeepsOverrunning {
    let ms = blocks::block_ms(frames, rate);
    match (delay, limit) {
        (Delay::Short, _) => {
            lock_not_short().insert(id.to_string());
            KeepsOverrunning::OpenAgain(format!(
                "the sound card can't keep up at short blocks of {frames} frames ({ms:.1} ms): \
                 opened again it is read in longer ones, at a longer capture delay"
            ))
        }
        (Delay::Given(delay_ms, setting), blocks::Limit::Most) => KeepsOverrunning::Alert {
            words: delay_short_words(delay_ms, setting),
            raise: true,
        },
        (Delay::Given(..), blocks::Limit::Card) => KeepsOverrunning::Alert {
            words: format!(
                "the sound card can't keep up at blocks of {frames} frames ({ms:.1} ms), \
                 the longest it can be read in"
            ),
            raise: false,
        },
    }
}

/// The words for a card opened again at larger blocks, as an input's report
/// tells them.
fn grown_words(grown: Grown, rate: u32) -> String {
    format!(
        "the card ran over its buffer {} times within {} s at blocks of {} frames \
         ({:.1} ms), and was opened again at {} frames ({:.1} ms)",
        blocks::OVERRUNS,
        blocks::OVERRUN_WINDOW_NS / 1_000_000_000,
        grown.from,
        blocks::block_ms(grown.from, rate),
        grown.to,
        blocks::block_ms(grown.to, rate),
    )
}

/// Whether an error a device reports means it has stopped playing for
/// good: it is gone, its host is, or its stream must be built again.
/// Everything else (a buffer underrun, a route that changed and was
/// followed, real-time scheduling refused, an error cpal cannot classify)
/// passes, and the device carries on.
fn is_fatal(kind: cpal::ErrorKind) -> bool {
    matches!(
        kind,
        cpal::ErrorKind::DeviceNotAvailable
            | cpal::ErrorKind::StreamInvalidated
            | cpal::ErrorKind::HostUnavailable
    )
}

/// The last fatal error a device reported, kept for its owner to
/// read rather than printed, and a count of the passing ones. Written from
/// the device's error callback, which is not the audio callback and may
/// lock and allocate.
#[derive(Clone, Default)]
struct DeviceFailure(Arc<Mutex<Option<String>>>, Arc<AtomicU64>);

impl DeviceFailure {
    /// Its stream could not be built again: as a fatal error with these
    /// words.
    fn fail(&self, why: String) {
        self.record(cpal::Error::with_message(
            cpal::ErrorKind::StreamInvalidated,
            why,
        ));
    }

    fn record(&self, error: cpal::Error) {
        if !is_fatal(error.kind()) {
            self.1.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let text = error.to_string();
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(text);
    }

    /// How many passing errors were reported.
    fn passed(&self) -> u64 {
        self.1.load(Ordering::Relaxed)
    }

    /// The last error reported, or `None` while the device is healthy.
    fn last(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// An error a sound device reported, as [`Input::open_reporting`] tells
/// it: fatal (the device has stopped for good) or passing (it carries on),
/// and displayed as the system's audio layer words it.
#[non_exhaustive]
pub struct DeviceError<'a> {
    error: &'a cpal::Error,
    grown: Option<Grown>,
    delay_short: bool,
}

impl DeviceError<'_> {
    /// Whether the device has stopped for good: it is gone, its host is,
    /// or its stream must be built again. An overrun, a route followed,
    /// or a condition the audio layer cannot classify passes.
    pub fn is_fatal(&self) -> bool {
        is_fatal(self.error.kind())
    }

    /// When this tells that the card kept running over its buffer and was
    /// opened again at larger blocks: the block's frames before and after
    /// (see [`Input::block_frames`]). It passes: the card captures on.
    pub fn block_grown(&self) -> Option<(u32, u32)> {
        self.grown.map(|grown| (grown.from, grown.to))
    }

    /// When this is the alert that the card keeps running over at the
    /// largest block the capture delay covers: the delay has to be raised
    /// (see [`Input::alert`]). It passes: the card captures on, with
    /// breaks.
    pub fn capture_delay_short(&self) -> bool {
        self.delay_short
    }
}

impl Display for DeviceError<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

/// The `report` an input's owner gave, shared by the streams its card is
/// opened with (see [`blocks`]).
type Report = Arc<Mutex<dyn FnMut(&DeviceError) + Send + 'static>>;

fn lock_report(
    report: &Report,
) -> std::sync::MutexGuard<'_, dyn FnMut(&DeviceError) + Send + 'static> {
    report
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A device error callback that tells `report` of each error the moment
/// the device reports it, then records it in `failure`. Telling asks for
/// no memory.
fn reporting(failure: DeviceFailure, report: Report) -> impl FnMut(cpal::Error) + Send + 'static {
    move |error| {
        lock_report(&report)(&DeviceError {
            error: &error,
            grown: None,
            delay_short: false,
        });
        failure.record(error);
    }
}

/// Tells `report` that the card was opened again at larger blocks.
fn report_grown(report: &Report, grown: Grown, rate: u32) {
    let error = cpal::Error::with_message(cpal::ErrorKind::Xrun, grown_words(grown, rate));
    lock_report(report)(&DeviceError {
        error: &error,
        grown: Some(grown),
        delay_short: false,
    });
}

/// The alert for a card that keeps running over at the largest block a
/// capture delay of `delay_ms` covers, naming the `setting` that sets it.
fn delay_short_words(delay_ms: f64, setting: &str) -> String {
    format!("the sound card can't keep up at {delay_ms} ms: raise the capture delay ({setting})")
}

/// An output stream on a card of any supported sample type. `fill` always
/// writes floats; every block is guarded to the card's full scale
/// (`options`), counted and measured by `end` and, for an integer card, converted on
/// the way out, through space set aside here so the callback asks for no
/// memory. The device's errors go to `failure`.
#[allow(clippy::too_many_arguments)]
fn output_stream<F>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: SampleFormat,
    options: OutputOptions,
    mut end: Lent<CardEnd>,
    failure: DeviceFailure,
    watch: blocks::Watch,
    mut fill: F,
) -> Result<cpal::Stream>
where
    F: FnMut(&mut [f32], &OutputCallbackInfo) + Send + 'static,
{
    fn converting<T, F>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        limit: OutputLimit,
        mut end: Lent<CardEnd>,
        failure: DeviceFailure,
        watch: blocks::Watch,
        mut fill: F,
    ) -> Result<cpal::Stream>
    where
        T: SizedSample + FromSample<f32>,
        F: FnMut(&mut [f32], &OutputCallbackInfo) + Send + 'static,
    {
        let mut floats: Vec<f32> = Vec::with_capacity(RESERVED_FRAMES * config.channels as usize);
        Ok(device.build_output_stream(
            config,
            move |data: &mut [T], info: &OutputCallbackInfo| {
                floats.resize(data.len(), 0.0);
                fill(&mut floats, info);
                end.convert(&mut floats, data, limit);
            },
            move |error| {
                watch.error(error.kind());
                failure.record(error);
            },
            None,
        )?)
    }
    let limit = card_limit(format, options)?;
    match format {
        SampleFormat::F32 => Ok(device.build_output_stream(
            config,
            move |data: &mut [f32], info: &OutputCallbackInfo| {
                fill(data, info);
                end.floats(data, limit);
            },
            move |error| {
                watch.error(error.kind());
                failure.record(error);
            },
            None,
        )?),
        SampleFormat::I32 => converting::<i32, F>(device, config, limit, end, failure, watch, fill),
        SampleFormat::I24 => converting::<I24, F>(device, config, limit, end, failure, watch, fill),
        SampleFormat::I16 => converting::<i16, F>(device, config, limit, end, failure, watch, fill),
        // card_limit refused every other format.
        other => Err(format!("output device uses {other} samples").into()),
    }
}

/// An input stream on a card of any supported sample type; `take` always
/// reads floats. The device's errors go to `error`.
fn input_stream<F, E>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: SampleFormat,
    watch: blocks::Watch,
    mut error: E,
    mut take: F,
) -> Result<cpal::Stream>
where
    F: FnMut(&[f32], &InputCallbackInfo) + Send + 'static,
    E: FnMut(cpal::Error) + Send + 'static,
{
    let error = move |e: cpal::Error| {
        watch.error(e.kind());
        error(e);
    };
    fn converting<T, F, E>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        error: E,
        mut take: F,
    ) -> Result<cpal::Stream>
    where
        T: SizedSample,
        f32: FromSample<T>,
        F: FnMut(&[f32], &InputCallbackInfo) + Send + 'static,
        E: FnMut(cpal::Error) + Send + 'static,
    {
        let mut floats: Vec<f32> = Vec::with_capacity(RESERVED_FRAMES * config.channels as usize);
        Ok(device.build_input_stream(
            config,
            move |data: &[T], info: &InputCallbackInfo| {
                floats.resize(data.len(), 0.0);
                from_device(data, &mut floats);
                take(&floats, info);
            },
            error,
            None,
        )?)
    }
    match format {
        SampleFormat::F32 => Ok(device.build_input_stream(
            config,
            move |data: &[f32], info: &InputCallbackInfo| take(data, info),
            error,
            None,
        )?),
        SampleFormat::I32 => converting::<i32, F, _>(device, config, error, take),
        SampleFormat::I24 => converting::<I24, F, _>(device, config, error, take),
        SampleFormat::I16 => converting::<i16, F, _>(device, config, error, take),
        other => Err(format!(
            "input device uses {other} samples; float and 16-, 24- and 32-bit integer are supported"
        )
        .into()),
    }
}

/// Why an [`Output`] refused a feed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AddError {
    /// The feed's map has the wrong length for the device, or names a
    /// channel the stream does not have; the text says which.
    Map(String),
    /// The output already holds [`MAX_FEEDS`] feeds.
    Full,
    /// The command channel is full; try again.
    Busy,
}

impl Display for AddError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddError::Map(why) => f.write_str(why),
            AddError::Full => write!(f, "the output already holds {MAX_FEEDS} feeds"),
            AddError::Busy => f.write_str("the output is busy; try again"),
        }
    }
}

impl Error for AddError {}

/// The control side of a [`Mixer`]: what the thread that owns an
/// [`Output`] uses to add and remove feeds. It uses the two channels as
/// [`Mixer::new`] says: `try_send` for commands, `try_recv` for feeds
/// the mixer is done with.
struct Control {
    channels: usize,
    rate: u32,
    commands: SyncSender<MixerCommand>,
    retired: Receiver<Box<FeedState>>,
    /// Every feed sent and not yet seen retired, and whether its removal
    /// has been sent.
    held: Vec<(FeedId, bool)>,
    /// Removals the command channel had no room for, oldest first.
    removals: Vec<FeedId>,
    next_id: u32,
}

/// Room in each channel: more than the most feeds there can be.
const CHANNEL_CAPACITY: usize = 128;

impl Control {
    /// A control and the mixer it commands, for a device of `channels`
    /// channels at `rate`.
    fn with_mixer(channels: usize, rate: u32) -> (Control, Mixer) {
        let (commands, command_rx) = sync_channel(CHANNEL_CAPACITY);
        let (retired_tx, retired) = sync_channel(CHANNEL_CAPACITY);
        let control = Control {
            channels,
            rate,
            commands,
            retired,
            held: Vec::new(),
            removals: Vec::new(),
            next_id: 0,
        };
        (control, Mixer::new(channels, rate, command_rx, retired_tx))
    }

    /// Lets go of the feeds the mixer is done with, and sends the removals
    /// that had to wait.
    fn collect(&mut self) {
        while let Ok(feed) = self.retired.try_recv() {
            if let Some(id) = feed.id() {
                self.held.retain(|(held, _)| *held != id);
                self.removals.retain(|waiting| *waiting != id);
            }
            drop(feed);
        }
        while let Some(&id) = self.removals.first() {
            if self.commands.try_send(MixerCommand::Remove(id)).is_err() {
                break;
            }
            self.removals.remove(0);
        }
    }

    fn add(
        &mut self,
        config: FeedConfig,
    ) -> std::result::Result<(FeedId, Arc<PlayerStats>), AddError> {
        self.add_with(config, None)
    }

    fn add_with(
        &mut self,
        config: FeedConfig,
        anchor: Option<MediaAnchor>,
    ) -> std::result::Result<(FeedId, Arc<PlayerStats>), AddError> {
        self.collect();
        if self.held.len() >= MAX_FEEDS {
            return Err(AddError::Full);
        }
        let mut state = feed_state(config, self.rate, self.channels).map_err(AddError::Map)?;
        if let Some(anchor) = anchor {
            state.anchor_to(anchor);
        }
        let stats = state.stats();
        let id = FeedId(self.next_id);
        self.next_id = self.next_id.checked_add(1).ok_or(AddError::Full)?;
        if self
            .commands
            .try_send(MixerCommand::Add(id, state))
            .is_err()
        {
            return Err(AddError::Busy);
        }
        self.held.push((id, false));
        Ok((id, stats))
    }

    fn remove(&mut self, id: FeedId) {
        self.collect();
        let Some((_, removed)) = self.held.iter_mut().find(|(held, _)| *held == id) else {
            return;
        };
        if std::mem::replace(removed, true) {
            return;
        }
        self.removals.push(id);
        self.collect();
    }

    /// Whether it was sent.
    fn remove_unheard(&mut self, id: FeedId) -> bool {
        self.collect();
        self.held.contains(&(id, false))
            && self
                .commands
                .try_send(MixerCommand::RemoveUnheard(id))
                .is_ok()
    }

    /// Feeds sent and not yet retired.
    fn held(&self) -> usize {
        self.held.len()
    }

    #[cfg(test)]
    fn waiting_removals(&self) -> usize {
        self.removals.len()
    }
}

/// A sound device playing a [`Mixer`]'s feeds. Playback stops when this is
/// dropped.
pub struct Output {
    // The stream comes first so that the callback has stopped before the
    // channels' other ends are let go.
    blocks: Blocks,
    control: Control,
    failure: DeviceFailure,
    guard: Arc<GuardCounters>,
    levels: Arc<Levels>,
    paced: Arc<AtomicBool>,
    /// The device and its format, as a line to show: name, sample rate,
    /// channels and sample format.
    pub description: String,
    channels: usize,
    rate: u32,
}

impl Output {
    /// Opens an output device (the default one, or the one `device_name_part`
    /// names) and starts it playing silence. The device's callback takes no
    /// lock and, once running, asks for no memory. What it plays is
    /// guarded to the card's full scale (see [`Output::guarded`]).
    /// [`Output::open_id`] is the strict way to choose a device: this one
    /// follows the system's default on macOS and Windows.
    pub fn open(device_name_part: Option<&str>) -> Result<Output> {
        Output::open_with(device_name_part, OutputOptions::default())
    }

    /// [`Output::open`], with `options`. Refused when they ask for
    /// headroom on a card whose samples are integers.
    pub fn open_with(device_name_part: Option<&str>, options: OutputOptions) -> Result<Output> {
        let host = cpal::default_host();
        let device = match device_name_part {
            Some(part) => find_device(host.output_devices()?, part, "output")?,
            None => host
                .default_output_device()
                .ok_or("no default output device")?,
        };
        Output::on(device, options)
    }

    /// Opens the output with the ID `id`, of those [`outputs`] lists, as
    /// [`Output::open`] does. That device and no other: it stays there
    /// when the system's default output changes, also when it is the
    /// default one itself, and once unplugged it fails
    /// ([`Output::failed`]) rather than play on another. Blocks for as
    /// long as the system takes, which may be seconds (Bluetooth).
    /// What the ID promises and what it does not: see [`OutputInfo::id`].
    ///
    /// # Errors
    ///
    /// No output with that ID is there; two have it (neither is opened);
    /// with ALSA (Linux) always: "choosing an output by ID isn't possible
    /// with ALSA: its names follow whichever card has them"; or the
    /// system's error, also if the system panics while it lists or opens.
    pub fn open_id(id: &str) -> Result<Output> {
        outputs::at_the_edge(|| Output::on(outputs::device_by_id(id)?, OutputOptions::default()))
    }

    fn on(device: cpal::Device, options: OutputOptions) -> Result<Output> {
        let supported = device.default_output_config()?;
        let format = supported.sample_format();
        let (first, allowed) = (first_block(&supported), *supported.buffer_size());
        let config: cpal::StreamConfig = supported.into();
        let channels = config.channels as usize;
        let rate = config.sample_rate;
        if channels == 0 {
            return Err("the output device has no output channels".into());
        }
        let description = format!(
            "\"{}\" at {rate} Hz, {channels} channels, {format} samples",
            device_name(&device)
        );
        let (control, mut mixer) = Control::with_mixer(channels, rate);
        let failure = DeviceFailure::default();
        let guard = Arc::new(GuardCounters::new());
        let (levels, tap) = Levels::new(channels);
        let paced = Arc::new(AtomicBool::new(false));
        let mut pacer = Pacer::new(rate, Direction::Output);
        let marked = paced.clone();
        // Lent to each stream the card is opened with (see `blocks`).
        let end = Lent::home(CardEnd {
            guard: guard.clone(),
            tap: Some(tap),
        });
        let fill = Lent::home(move |data: &mut [f32], info: &OutputCallbackInfo| {
            // A device with no clock is held to its rate first (see `pace`).
            pace_callback(&mut pacer, Some(&marked), data.len() / channels);
            // When this block's first frame reaches the converter.
            let timestamp = info.timestamp();
            let ahead = timestamp
                .playback
                .duration_since(timestamp.callback)
                .as_nanos() as i64;
            let play_local = local_now_ns() + ahead;
            mixer.render(data, play_local, ahead);
        });
        let errors = failure.clone();
        let build: blocks::Build = Box::new(move |frames, watch| {
            let end = Lent::take(&end).ok_or("the card's last stream still holds its callback")?;
            let mut fill =
                Lent::take(&fill).ok_or("the card's last stream still holds its callback")?;
            output_stream(
                &device,
                at_block(config, frames),
                format,
                options,
                end,
                errors.clone(),
                watch,
                move |data: &mut [f32], info: &OutputCallbackInfo| (*fill)(data, info),
            )
        });
        let failing = failure.clone();
        // An output's delay is measured, not set: only the 50 ms bound.
        let blocks = Blocks::start(
            first,
            rate,
            allowed,
            u32::MAX,
            build,
            |_| {},
            move |why| failing.fail(why),
            |_, _| {},
        )?;
        Ok(Output {
            blocks,
            control,
            failure,
            guard,
            levels,
            paced,
            description,
            channels,
            rate,
        })
    }

    /// The last fatal error the device reported (it was unplugged, its
    /// host went, its stream must be built again); `None` while it plays.
    /// Passing conditions, such as an underrun, are not failures: see
    /// [`Output::passing_errors`].
    pub fn failed(&self) -> Option<String> {
        self.failure.last()
    }

    /// How many feeds the output holds: added and not yet retired by the
    /// mixer, those fading out after a removal included. Call
    /// [`Output::collect`] first to count only those still held.
    pub fn feeds(&self) -> usize {
        self.control.held()
    }

    /// How many passing errors the device has reported (underruns, a
    /// route followed, conditions cpal cannot classify): it played on.
    pub fn passing_errors(&self) -> u64 {
        self.failure.passed()
    }

    /// The frames of each block the card is asked for, now: on Linux about
    /// 10 ms at first, more after the card kept running under at that (it
    /// is then opened again at larger blocks, and its audio stops for the
    /// time that takes); `None` where the system chooses. The delay it
    /// adds is measured on every block whatever it is (see
    /// [`start_playback`]).
    pub fn block_frames(&self) -> Option<u32> {
        Some(self.blocks.frames()).filter(|&frames| frames > 0)
    }

    /// What the guard at the card changed since it opened: samples beyond
    /// the card's full scale clamped to it (+1.0 included on an integer
    /// card, whose largest value is just below it), and samples that were
    /// not numbers made silence. Words for a status line:
    /// [`anyway_stream::output_guard::guard_words`].
    pub fn guarded(&self) -> GuardCounts {
        self.guard.read()
    }

    /// The levels of what the card is given, by output channel, after the
    /// guard. Measured only while somebody holds a
    /// [`anyway_stream::levels::LevelWatch`] on them: otherwise the
    /// callback loads one flag a block.
    ///
    /// They are this `Output`'s. One opened in its place (the device was
    /// lost, or its rate changed) has levels of its own: ask it again. A
    /// watch on the old ones reads `None` for ever.
    pub fn levels(&self) -> Arc<Levels> {
        self.levels.clone()
    }

    /// The device's output channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Whether the device is found to have no clock of its own (ALSA's `null` device, say: its
    /// callbacks come far faster than its rate), and is held to its rate by the local clock.
    /// A device is found so after three half-second windows running at more than 1.5 times its
    /// rate plus 0.75 s of frames, so a card whose buffer is up to 0.75 s never is. A paced
    /// device is let go once none of its callbacks has needed to wait more than half its block
    /// for two seconds.
    pub fn paced(&self) -> bool {
        self.paced.load(Ordering::Relaxed)
    }

    /// The device's sample rate.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Starts playing a feed. Refused when the output already holds
    /// [`MAX_FEEDS`], or is too busy to take it. Feeds the output has let
    /// go of are dropped here.
    ///
    /// Once the output has run for 200 ms it knows its card, and a feed
    /// begins as soon as its delay's worth of the stream is there: in the next
    /// block, if that was received already. Before, or when the card has just
    /// changed, the feed listens to the card first, for up to 200 ms.
    pub fn add(
        &mut self,
        config: FeedConfig,
    ) -> std::result::Result<(FeedId, Arc<PlayerStats>), AddError> {
        self.control.add(config)
    }

    /// [`Output::add`], the stream played by `anchor` (see
    /// [`FeedState::anchor_to`]): the media clock offset a receiving
    /// session re-anchors on after its sender restarts, and silence while
    /// it holds playback.
    pub fn add_anchored(
        &mut self,
        config: FeedConfig,
        anchor: MediaAnchor,
    ) -> std::result::Result<(FeedId, Arc<PlayerStats>), AddError> {
        self.control.add_with(config, Some(anchor))
    }

    /// Drops every feed the mixer has retired, and sends the removals that
    /// had to wait. Never blocks. `add` and `remove` do this too; call it
    /// when neither is coming and retired feeds should not linger.
    pub fn collect(&mut self) {
        self.control.collect();
    }

    /// Fades a feed out and lets it go. If the output is too busy to take
    /// this now, it is sent on the next call to this or `add`.
    pub fn remove(&mut self, id: FeedId) {
        self.control.remove(id);
    }

    /// Takes a feed back if nothing of it has been heard yet; one that has
    /// begun to sound plays on, as if this had not been called. Which it was,
    /// its [`PlayerStats::start`] says later, once the output has played its
    /// next block or, if it was just fading in, 5 ms and a block:
    /// [`FeedStart::Never`] or [`FeedStart::Began`]. Until it does, keep the
    /// feeds before it, and the channels of both. False if it was not asked,
    /// the output being too busy (try again) or the feed gone or removed.
    pub fn remove_unheard(&mut self, id: FeedId) -> bool {
        self.control.remove_unheard(id)
    }
}

/// The map of a feed that plays a stream of `stream_channels` on a device
/// of `device_channels`: stream channels to outputs in order, a mono
/// stream to every output, outputs beyond the stream's channels left alone.
fn single_feed_map(stream_channels: usize, device_channels: usize) -> Vec<Option<u16>> {
    (0..device_channels)
        .map(|output| {
            if stream_channels == 1 {
                Some(0)
            } else {
                (output < stream_channels).then_some(output as u16)
            }
        })
        .collect()
}

/// Starts playing a stream on an output device, reading it through
/// `receiver`. The device's callback takes no lock and, once running, asks
/// for no memory.
///
/// The frame with timestamp T leaves the converter `link_offset` frames
/// after T on `clock`: the network's clock, or one recovered from the
/// stream. The offset has to cover the network, the card's own buffering
/// and one block. The card's part is measured on every block from the time
/// it says the block will play, and the offset is raised, never lowered,
/// when that or late audio shows it is short (see [`LinkOffset`]), or
/// when `running_late` (frames; zero when the clock is the network's) says
/// packets are running later than it allows. Until
/// the clock has given a time, silence is played.
///
/// This is an [`Output`] with one feed: stream channels play on the
/// device's channels in order, and a mono stream on every channel.
pub fn start_playback(
    device_name_part: Option<&str>,
    receiver: RingReader,
    clock: Arc<dyn ClockSource>,
    running_late: Arc<AtomicU32>,
    media: MediaClock,
    link_offset: LinkOffset,
    stream_channels: usize,
) -> Result<Player> {
    start(
        device_name_part,
        receiver,
        clock,
        running_late,
        media,
        link_offset,
        stream_channels,
        None,
        OutputOptions::default(),
    )
}

/// [`start_playback`], with the stream's media clock offset, and whether
/// it may be played, taken from `anchor` (see
/// [`anyway_stream::receive_session::ReceiveSession::anchor`]) block by block:
/// silence while it holds playback, one jump each time it re-anchors.
#[allow(clippy::too_many_arguments)]
pub fn start_playback_anchored(
    device_name_part: Option<&str>,
    receiver: RingReader,
    clock: Arc<dyn ClockSource>,
    running_late: Arc<AtomicU32>,
    media: MediaClock,
    link_offset: LinkOffset,
    stream_channels: usize,
    anchor: MediaAnchor,
) -> Result<Player> {
    start(
        device_name_part,
        receiver,
        clock,
        running_late,
        media,
        link_offset,
        stream_channels,
        Some(anchor),
        OutputOptions::default(),
    )
}

/// [`start_playback`], with the output's `options` (see
/// [`Output::open_with`]).
#[allow(clippy::too_many_arguments)]
pub fn start_playback_with(
    device_name_part: Option<&str>,
    receiver: RingReader,
    clock: Arc<dyn ClockSource>,
    running_late: Arc<AtomicU32>,
    media: MediaClock,
    link_offset: LinkOffset,
    stream_channels: usize,
    options: OutputOptions,
) -> Result<Player> {
    start(
        device_name_part,
        receiver,
        clock,
        running_late,
        media,
        link_offset,
        stream_channels,
        None,
        options,
    )
}

/// [`start_playback_anchored`], with the output's `options` (see
/// [`Output::open_with`]).
#[allow(clippy::too_many_arguments)]
pub fn start_playback_anchored_with(
    device_name_part: Option<&str>,
    receiver: RingReader,
    clock: Arc<dyn ClockSource>,
    running_late: Arc<AtomicU32>,
    media: MediaClock,
    link_offset: LinkOffset,
    stream_channels: usize,
    anchor: MediaAnchor,
    options: OutputOptions,
) -> Result<Player> {
    start(
        device_name_part,
        receiver,
        clock,
        running_late,
        media,
        link_offset,
        stream_channels,
        Some(anchor),
        options,
    )
}

#[allow(clippy::too_many_arguments)]
fn start(
    device_name_part: Option<&str>,
    receiver: RingReader,
    clock: Arc<dyn ClockSource>,
    running_late: Arc<AtomicU32>,
    media: MediaClock,
    link_offset: LinkOffset,
    stream_channels: usize,
    anchor: Option<MediaAnchor>,
    options: OutputOptions,
) -> Result<Player> {
    let mut output = Output::open_with(device_name_part, options)?;
    let config = FeedConfig {
        reader: receiver,
        clock,
        running_late,
        media,
        link_offset,
        stream_channels,
        map: single_feed_map(stream_channels, output.channels()),
    };
    let (_, stats) = output.control.add_with(config, anchor)?;
    Ok(Player {
        stats,
        description: output.description.clone(),
        output,
    })
}

/// A running input stream. Capture stops when this is dropped.
pub struct Recorder {
    blocks: Blocks,
    _watchdog: input_priority::Watchdog,
    priority: input_priority::Shared,
    /// Where the captured audio is read from, at `device_rate`.
    pub buffer: CaptureReader,
    /// The device's sample rate, in frames per second.
    pub device_rate: u32,
    /// The device and its format, as a line to show: name, sample rate,
    /// channels and sample format.
    pub description: String,
}

impl Recorder {
    /// The priority of the thread that takes the audio, as [`Input::priority`].
    pub fn priority(&self) -> InputPriority {
        self.priority.get()
    }

    /// The frames of each block the card is asked for, now, as
    /// [`Input::block_frames`].
    pub fn block_frames(&self) -> Option<u32> {
        Some(self.blocks.frames()).filter(|&frames| frames > 0)
    }
}

/// Starts capturing an input device into a buffer of `stream_channels`
/// channels. Device channels map to stream channels in order; a mono
/// device feeds every channel. The device's callback takes no lock.
pub fn start_capture(device_name_part: Option<&str>, stream_channels: usize) -> Result<Recorder> {
    let host = cpal::default_host();
    let device = match device_name_part {
        Some(part) => find_device(host.input_devices()?, part, "input")?,
        None => host
            .default_input_device()
            .ok_or("no default input device")?,
    };
    let supported = device.default_input_config()?;
    let format = supported.sample_format();
    let (first, allowed) = (first_block(&supported), *supported.buffer_size());
    let config: cpal::StreamConfig = supported.into();
    let device_channels = config.channels as usize;
    let device_rate = config.sample_rate;
    let description = format!(
        "\"{}\" at {device_rate} Hz, {device_channels} channels, {format} samples",
        device_name(&device)
    );

    // Two seconds of audio: far more than any capture delay.
    let (mut writer, buffer) =
        capture::buffer(stream_channels, device_rate, device_rate as usize * 2);
    let mut scratch: Vec<f32> = Vec::with_capacity(RESERVED_FRAMES * stream_channels);
    let mut pacer = Pacer::new(device_rate, Direction::Input);
    let (priority, mut watch, watchdog) = input_priority::start();
    let failing = priority.clone();

    // Lent to each stream the card is opened with (see `blocks`).
    let take = Lent::home(move |data: &[f32], info: &InputCallbackInfo| {
        // A device with no clock is held to its rate first (see `pace`). A paced block is
        // stamped with its first frame's time: the device cannot say it.
        let captured_at = pace_callback(&mut pacer, None, data.len() / device_channels.max(1))
            .unwrap_or_else(|| captured_at(info));
        scratch.clear();
        for frame in data.chunks_exact(device_channels) {
            for channel in 0..stream_channels {
                scratch.push(*frame.get(channel).unwrap_or(&frame[0]));
            }
        }
        writer.write(&scratch, captured_at);
        watch.block(local_now_ns(), pacer.paced());
    });
    let build: blocks::Build = Box::new(move |frames, watch| {
        let mut take =
            Lent::take(&take).ok_or("the card's last stream still holds its callback")?;
        // Another stream is another thread, watched afresh.
        failing.moved();
        let failing = failing.clone();
        input_stream(
            &device,
            at_block(config, frames),
            format,
            watch,
            // The error is counted, not printed: this runs on the device's thread, and a
            // terminal that is full or paused would hold that thread up.
            move |_error| failing.error(),
            move |data: &[f32], info: &InputCallbackInfo| (*take)(data, info),
        )
    });
    // A recorder tells nobody of its errors; one opened again is told by its block.
    // Under the default capture delay.
    let most = blocks::largest_within(capture::DEFAULT_CAPTURE_DELAY_MS, device_rate);
    let blocks = Blocks::start(
        first,
        device_rate,
        allowed,
        most,
        build,
        |_| {},
        |_| {},
        |_, _| {},
    )?;
    Ok(Recorder {
        blocks,
        _watchdog: watchdog,
        priority,
        buffer,
        device_rate,
        description,
    })
}

/// Paces a callback of `frames` frames by `pacer` (see [`pace`]): waits, while the device is
/// found to have no clock, until the block's time, and marks `paced` (when given) with whether
/// it is. Returns when the block's first frame is due, in local time, while it is paced: for
/// an input, the time to stamp the block with, which the device cannot say. A card's callback
/// does not wait here.
fn pace_callback(pacer: &mut Pacer, paced: Option<&AtomicBool>, frames: usize) -> Option<i64> {
    let wait = pacer.wait_ns(local_now_ns(), frames);
    if let Some(paced) = paced {
        if pacer.paced() != paced.load(Ordering::Relaxed) {
            paced.store(pacer.paced(), Ordering::Relaxed);
        }
    }
    if wait > 0 {
        std::thread::sleep(std::time::Duration::from_nanos(wait as u64));
    }
    pacer.block_start_ns()
}

/// When the first frame of an input block left the converter, in local
/// time.
fn captured_at(info: &InputCallbackInfo) -> i64 {
    let timestamp = info.timestamp();
    let behind = timestamp
        .callback
        .duration_since(timestamp.capture)
        .as_nanos() as i64;
    local_now_ns() - behind
}

/// One configuration a device offers, as [`choose_input_config`] weighs
/// it: its channels, its rates (`min_rate` to `max_rate`) and its sample
/// type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offered {
    /// Channels.
    pub channels: u16,
    /// The lowest rate, in Hz.
    pub min_rate: u32,
    /// The highest rate, in Hz.
    pub max_rate: u32,
    /// The sample type.
    pub format: SampleFormat,
}

impl Offered {
    fn of(range: &cpal::SupportedStreamConfigRange) -> Offered {
        Offered {
            channels: range.channels(),
            min_rate: range.min_sample_rate(),
            max_rate: range.max_sample_rate(),
            format: range.sample_format(),
        }
    }

    fn of_default(config: &cpal::SupportedStreamConfig) -> Offered {
        Offered {
            channels: config.channels(),
            min_rate: config.sample_rate(),
            max_rate: config.sample_rate(),
            format: config.sample_format(),
        }
    }
}

/// Which of the configurations a device `offered` to open it with so that
/// it runs at `rate`, given its `default` (whose `min_rate` is its rate):
/// none when its default already runs at `rate` (open that), or when none
/// offered takes `rate` in a sample type an input is read in (float, or
/// 16-, 24- or 32-bit integer): then the device is opened at its default
/// and the stream converted from its rate. Of those that do, the one most
/// like the default: its channel count first, then its sample type, then
/// float samples, then the most channels.
pub fn choose_input_config(default: &Offered, offered: &[Offered], rate: u32) -> Option<usize> {
    if default.min_rate == rate {
        return None;
    }
    let readable = |format: SampleFormat| {
        matches!(
            format,
            SampleFormat::F32 | SampleFormat::I32 | SampleFormat::I24 | SampleFormat::I16
        )
    };
    offered
        .iter()
        .enumerate()
        .filter(|(_, o)| o.min_rate <= rate && rate <= o.max_rate && o.channels > 0)
        .filter(|(_, o)| readable(o.format))
        .max_by_key(|(index, o)| {
            (
                o.channels == default.channels,
                o.format == default.format,
                o.format == SampleFormat::F32,
                o.channels,
                // The first offered of equals.
                usize::MAX - index,
            )
        })
        .map(|(index, _)| index)
}

/// A sound device's input, every channel of it, captured into a buffer
/// that senders read through [`Input::reader`] (see
/// [`anyway_stream::capture::CaptureSource`], which picks the channels to
/// send). Capture stops when this is dropped.
pub struct Input {
    // The stream comes first so that the callback has stopped before the
    // buffer's other end is let go.
    blocks: Blocks,
    alert: Arc<Mutex<Option<String>>>,
    reader: CaptureReader,
    failure: DeviceFailure,
    paced: Arc<AtomicBool>,
    _watchdog: input_priority::Watchdog,
    priority: input_priority::Shared,
    /// The device and its format, as a line to show: name, sample rate,
    /// channels and sample format.
    pub description: String,
    channels: usize,
    rate: u32,
    delay_ms: f64,
    hardware: bool,
    listed: bool,
}

/// Whether a device of this id (as cpal writes it, `host:device`) is known
/// to be a card's own hardware: an ALSA `hw:` device, which offers only
/// what the card runs at and converts nothing.
pub fn known_hardware(id: &str) -> bool {
    id.starts_with("alsa:hw:")
}

/// What [`Input::probe`] reads of an input device without opening it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputProbe {
    /// Its channels at its default configuration: what [`Input::open`] would capture.
    pub channels: usize,
    /// The device and its default format, as [`Input::description`] would say it.
    pub description: String,
}

/// The default input device, or the one `part` names (an id, or part of exactly one device's
/// name).
fn input_device(part: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    Ok(match part {
        Some(part) => find_device(host.input_devices()?, part, "input")?,
        None => host
            .default_input_device()
            .ok_or("no default input device")?,
    })
}

impl Input {
    /// Reads how many channels an input device (the default one, or the one `part` names, as
    /// [`Input::open`] finds it) has at its default configuration, building and starting no
    /// stream: its input stays off (on a Mac, no microphone indicator). For a program that
    /// needs to know a device's inputs before any send takes them. Fails as `Input::open` does
    /// when the device is not found, will not give its configuration or has no input channels.
    pub fn probe(part: Option<&str>) -> Result<InputProbe> {
        let device = input_device(part)?;
        let default = device.default_input_config()?;
        let format = default.sample_format();
        let config: cpal::StreamConfig = default.into();
        let channels = config.channels as usize;
        if channels == 0 {
            return Err("the input device has no input channels".into());
        }
        let description = format!(
            "\"{}\" at {} Hz, {channels} channels, {format} samples",
            device_name(&device),
            config.sample_rate
        );
        Ok(InputProbe {
            channels,
            description,
        })
    }

    /// Opens an input device (the default one, or the one `part` names:
    /// an id, or part of exactly one device's name) and starts capturing
    /// all its channels into two seconds of buffer. The device's callback
    /// takes no lock. A fatal error the device reports later is kept for
    /// [`Input::failed`].
    ///
    /// Fails when there is no default input device, when `part` fits no
    /// input device or several (the message lists their ids), when the
    /// device will not give its configuration, has no input channels or
    /// uses a sample type other than float or 16-, 24- or 32-bit integer,
    /// or when the system refuses to build or start its stream.
    pub fn open(part: Option<&str>) -> Result<Input> {
        Input::open_reporting(part, |_| {})
    }

    /// [`Input::open`], also telling `report` of each error the device
    /// reports, fatal or passing (see [`DeviceError`]), the moment it does.
    ///
    /// `report` may run on the audio thread: with cpal 0.18, ALSA calls it
    /// from the thread that delivers the audio, and Core Audio's overload
    /// notices come on the real-time thread. Keep it short and do not
    /// block; printing a line, as the command does, is about the most it
    /// should do.
    pub fn open_reporting<R>(part: Option<&str>, report: R) -> Result<Input>
    where
        R: FnMut(&DeviceError) + Send + 'static,
    {
        Input::open_choosing(part, None, DEFAULT_DELAY, report)
    }

    /// [`Input::open_reporting`], opening the device at `rate` when it
    /// offers that rate (see [`choose_input_config`]): then a stream at
    /// `rate` reads it with no rate conversion, only the two clocks'
    /// difference steered out. When it does not offer it, or will not list
    /// what it offers, it is opened at its default configuration, as
    /// [`Input::open_reporting`] opens it; [`Input::rate`] says which.
    ///
    /// The device decides what "offers" means: on Linux the default device
    /// is often PipeWire's (or PulseAudio's) ALSA plug-in, which offers
    /// every rate and converts to its own graph's rate itself, so opening
    /// it at `rate` moves the conversion into the sound server rather than
    /// removing it. A hardware device (`hw:` ids) offers only what the card
    /// runs at.
    pub fn open_at_rate<R>(part: Option<&str>, rate: u32, report: R) -> Result<Input>
    where
        R: FnMut(&DeviceError) + Send + 'static,
    {
        Input::open_choosing(part, Some(rate), DEFAULT_DELAY, report)
    }

    /// [`Input::open_reporting`], reading a USB sound card's own hardware on
    /// Linux (an ALSA `hw:` device) in blocks of about 5 ms, not 10, so that its
    /// audio can be sent sooner: [`Input::capture_delay_ms`] says when. Every
    /// other input is opened as `open_reporting` opens it.
    ///
    /// The card's buffer is half as long then, and that delay covers hardly any
    /// longer block. So a card that overruns three times within ten seconds, and
    /// may have no longer block under it, has failed ([`Input::failed`] and the
    /// report say so), and opened again by this call it is read as
    /// `open_reporting` reads it, until the program ends: for a program that
    /// opens a failed input again, and asks for the delay anew.
    pub fn open_short<R>(part: Option<&str>, report: R) -> Result<Input>
    where
        R: FnMut(&DeviceError) + Send + 'static,
    {
        Input::open_choosing(part, None, Delay::Short, report)
    }

    /// [`Input::open_at_rate`], for audio sent `delay_ms` after it was
    /// captured (the capture delay, set by `setting`, which the alert names:
    /// `--capture-delay-ms`, say). The card's blocks grow only as far as
    /// that delay covers (see [`Input::block_frames`]); the delay is never
    /// changed. The other ways to open an input take
    /// [`DEFAULT_CAPTURE_DELAY_MS`](anyway_stream::capture::DEFAULT_CAPTURE_DELAY_MS).
    pub fn open_at_rate_within<R>(
        part: Option<&str>,
        rate: u32,
        delay_ms: f64,
        setting: &str,
        report: R,
    ) -> Result<Input>
    where
        R: FnMut(&DeviceError) + Send + 'static,
    {
        Input::open_choosing(part, Some(rate), Delay::Given(delay_ms, setting), report)
    }

    fn open_choosing<R>(
        part: Option<&str>,
        rate: Option<u32>,
        delay: Delay,
        report: R,
    ) -> Result<Input>
    where
        R: FnMut(&DeviceError) + Send + 'static,
    {
        let device = input_device(part)?;
        let default = device.default_input_config()?;
        let id = device_id(&device);
        let hardware = known_hardware(&id);
        let asked = matches!(delay, Delay::Short);
        let short = reads_short(asked, &id, std::path::Path::new("/proc/asound"));
        let mut listed = true;
        let supported = match rate {
            Some(rate) if rate != default.sample_rate() => {
                let ranges: Vec<cpal::SupportedStreamConfigRange> =
                    match device.supported_input_configs() {
                        Ok(configs) => configs.collect(),
                        Err(_) => {
                            listed = false;
                            Vec::new()
                        }
                    };
                let offered: Vec<Offered> = ranges.iter().map(Offered::of).collect();
                match choose_input_config(&Offered::of_default(&default), &offered, rate) {
                    Some(index) => ranges[index].with_sample_rate(rate),
                    None => default,
                }
            }
            _ => default,
        };
        let format = supported.sample_format();
        let (first, block_delay_ms) = input_block(&supported, short);
        let (delay, delay_ms) = match delay {
            Delay::Given(ms, _) => (delay, ms),
            // Only blocks that did come out short are given up.
            Delay::Short if block_delay_ms == SHORT_CAPTURE_DELAY_MS => (delay, block_delay_ms),
            Delay::Short => (DEFAULT_DELAY, block_delay_ms),
        };
        let allowed = *supported.buffer_size();
        let config: cpal::StreamConfig = supported.into();
        let channels = config.channels as usize;
        let rate = config.sample_rate;
        if channels == 0 {
            return Err("the input device has no input channels".into());
        }
        let description = format!(
            "\"{}\" at {rate} Hz, {channels} channels, {format} samples",
            device_name(&device)
        );
        // Two seconds of audio: far more than any capture delay.
        let (mut writer, reader) = capture::buffer(channels, rate, rate as usize * 2);
        let failure = DeviceFailure::default();
        let recorded = failure.clone();
        let paced = Arc::new(AtomicBool::new(false));
        let marked = paced.clone();
        let mut pacer = Pacer::new(rate, Direction::Input);
        let (priority, mut watch, watchdog) = input_priority::start();
        let failing = priority.clone();
        let report: Report = Arc::new(Mutex::new(report));
        // Lent to each stream the card is opened with (see `blocks`).
        let take = Lent::home(move |data: &[f32], info: &InputCallbackInfo| {
            // A device with no clock is held to its rate first (see `pace`). A paced block
            // is stamped with its first frame's time: the device cannot say it.
            let at = pace_callback(&mut pacer, Some(&marked), data.len() / channels)
                .unwrap_or_else(|| captured_at(info));
            writer.write(data, at);
            watch.block(local_now_ns(), pacer.paced());
        });
        let reports = report.clone();
        let build: blocks::Build = Box::new(move |frames, watch| {
            let mut take =
                Lent::take(&take).ok_or("the card's last stream still holds its callback")?;
            // Another stream is another thread, watched afresh.
            failing.moved();
            let failing = failing.clone();
            let mut reported = reporting(recorded.clone(), reports.clone());
            input_stream(
                &device,
                at_block(config, frames),
                format,
                watch,
                move |error| {
                    failing.error();
                    reported(error);
                },
                move |data: &[f32], info: &InputCallbackInfo| (*take)(data, info),
            )
        });
        let (grown, failed, stuck) = (report.clone(), failure.clone(), report.clone());
        let alert = Arc::new(Mutex::new(None::<String>));
        let (alerted, given_up) = (alert.clone(), failure.clone());
        // `delay` with its setting's name owned, for the thread that opens the card again.
        let given = match delay {
            Delay::Given(ms, setting) => Some((ms, setting.to_string())),
            Delay::Short => None,
        };
        let blocks = Blocks::start(
            first,
            rate,
            allowed,
            blocks::largest_within(delay_ms, rate),
            build,
            move |change| report_grown(&grown, change, rate),
            move |why| {
                let error = cpal::Error::with_message(cpal::ErrorKind::StreamInvalidated, why);
                lock_report(&report)(&DeviceError {
                    error: &error,
                    grown: None,
                    delay_short: false,
                });
                failed.record(error);
            },
            move |frames, limit| {
                let delay = match &given {
                    Some((ms, setting)) => Delay::Given(*ms, setting),
                    None => Delay::Short,
                };
                let (kind, words, raise) = match keeps_overrunning(&id, delay, frames, rate, limit)
                {
                    KeepsOverrunning::OpenAgain(words) => {
                        (cpal::ErrorKind::StreamInvalidated, words, false)
                    }
                    KeepsOverrunning::Alert { words, raise } => {
                        *alerted.lock().unwrap_or_else(|p| p.into_inner()) = Some(words.clone());
                        (cpal::ErrorKind::Xrun, words, raise)
                    }
                };
                let error = cpal::Error::with_message(kind, words);
                lock_report(&stuck)(&DeviceError {
                    error: &error,
                    grown: None,
                    delay_short: raise,
                });
                if kind == cpal::ErrorKind::StreamInvalidated {
                    given_up.record(error);
                }
            },
        )?;
        Ok(Input {
            blocks,
            alert,
            reader,
            failure,
            paced,
            _watchdog: watchdog,
            priority,
            description,
            channels,
            rate,
            delay_ms,
            hardware,
            listed,
        })
    }

    /// Whether the device is found to have no clock of its own (ALSA's `null` device, say: its
    /// callbacks come far faster than its rate), and is held to its rate by the local clock.
    /// A device is found so after three half-second windows running at more than 1.5 times its
    /// rate plus 0.75 s of frames, so a card whose buffer is up to 0.75 s never is. A paced
    /// device is let go once none of its callbacks has needed to wait more than half its block
    /// for two seconds.
    pub fn paced(&self) -> bool {
        self.paced.load(Ordering::Relaxed)
    }

    /// The priority of the thread that takes the device's audio. On Linux it is made real-time
    /// some three seconds after the input is opened, under the threads that send, play and keep
    /// the clock, if the system allows it, there is more than one processor and the thread is seen
    /// to wait for the device; nothing else changes when it is not. It can change later.
    pub fn priority(&self) -> InputPriority {
        self.priority.get()
    }

    /// Whether the device is known to be a sound card's own hardware,
    /// read with no conversion between it and this program: on Linux an
    /// ALSA `hw:` device. False for everything else, a sound server's
    /// plug-in (PipeWire's, PulseAudio's) above all, which may convert
    /// from its own rate whatever rate it was opened at; and false on
    /// other systems, where it is not known.
    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// False when the device, asked by [`Input::open_at_rate`] for the
    /// configurations it offers, would not list them, so that it was
    /// opened at its default without knowing whether it offers the rate.
    pub fn listed_its_rates(&self) -> bool {
        self.listed
    }

    /// The device's input channels, all of which are captured.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The device's sample rate.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// How long after its capture this device's audio can be sent, in ms: the
    /// capture delay to give a [`capture::CaptureSource`] that reads it. 12 for
    /// one read in short blocks ([`Input::open_short`]), the delay given to
    /// [`Input::open_at_rate_within`], else
    /// [`capture::DEFAULT_CAPTURE_DELAY_MS`]. Inputs sent at different delays
    /// are out of step with each other by the difference: a program whose
    /// inputs are to stay in step with others' uses the default for all.
    pub fn capture_delay_ms(&self) -> f64 {
        self.delay_ms
    }

    /// A reader of the captured audio, of [`Input::channels`] channels at
    /// [`Input::rate`]. Each call gives another, reading on its own.
    pub fn reader(&self) -> CaptureReader {
        self.reader.clone()
    }

    /// The last fatal error the device reported (it was unplugged, its
    /// host went, its stream must be built again); `None` while it
    /// captures. Passing conditions, such as an overrun, are not failures;
    /// [`Input::open_reporting`] tells of those.
    pub fn failed(&self) -> Option<String> {
        self.failure.last()
    }

    /// How many passing errors the device has reported (overruns, a route
    /// followed, conditions cpal cannot classify): it captured on.
    pub fn passing_errors(&self) -> u64 {
        self.failure.passed()
    }

    /// The frames of each block the card is asked for, now; `None` where
    /// the system chooses. On Linux about 10 ms at first (512 frames at 48
    /// kHz), and more after the card kept running over at that: it is then
    /// opened again at blocks half as large again, as far as the capture
    /// delay covers (768 frames at 48 kHz under 25 ms; see
    /// [`Input::alert`] for a card that still runs over there), its audio
    /// stops for the time that takes, and the report
    /// ([`Input::open_reporting`]) says so ([`DeviceError::block_grown`]).
    ///
    /// A block's first frame is a block old, and more, when the program is
    /// given it: a capture delay
    /// ([`anyway_stream::capture::DEFAULT_CAPTURE_DELAY_MS`], 25 ms) must
    /// cover that. On a Raspberry Pi 5's loopback card the oldest was 17.3
    /// ms at 512 frames, 24.0 ms at 768 and 33.3 ms at 1024.
    pub fn block_frames(&self) -> Option<u32> {
        Some(self.blocks.frames()).filter(|&frames| frames > 0)
    }

    /// Set once the card keeps running over at the largest block its
    /// capture delay covers: "the sound card can't keep up at 25 ms: raise
    /// the capture delay (--capture-delay-ms)", naming the setting it was
    /// opened with ([`Input::open_at_rate_within`]). The report tells it
    /// too ([`DeviceError::capture_delay_short`]). The card captures on at
    /// that block, with breaks; the delay is never raised for it. Where the
    /// card itself takes no larger block, the words say that instead. An input
    /// read in short blocks has failed then ([`Input::open_short`]).
    pub fn alert(&self) -> Option<String> {
        self.alert
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// The capture delay an input is opened for when its owner names none.
const DEFAULT_DELAY: Delay = Delay::Given(
    capture::DEFAULT_CAPTURE_DELAY_MS,
    "the capture delay setting",
);

/// The capture delay an input is opened for.
#[derive(Clone, Copy)]
enum Delay<'a> {
    /// So many ms, set by the setting of this name.
    Given(f64, &'a str),
    /// [`SHORT_CAPTURE_DELAY_MS`] where short blocks are to be had
    /// ([`Input::open_short`]), else [`DEFAULT_DELAY`].
    Short,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A part that fits no input device fails, as `Input::open` does; the default input, where
    /// there is one, is probed as having the channels `Input::open` captures (on a Mac the
    /// probe shows no microphone indicator: no stream is built).
    #[test]
    #[ignore = "opens the default microphone"]
    fn a_probe_reads_the_input_channels_without_opening_the_device() {
        let unknown = Input::probe(Some("no device is named this, 6f1c9a"));
        assert!(unknown.is_err());
        let Ok(probed) = Input::probe(None) else {
            return;
        };
        assert!(probed.channels > 0);
        assert!(probed.description.contains("Hz"), "{}", probed.description);
        if let Ok(opened) = Input::open(None) {
            assert_eq!(probed.channels, opened.channels());
            assert_eq!(probed.description, opened.description);
        }
    }

    /// The callback's wiring, on the real local clock and real sleeps: a device with no clock
    /// (callbacks of 480 frames back to back, as fast as this loop runs) is marked paced no
    /// sooner than two seconds in, its blocks then say when they start, and it takes no more
    /// than its rate. The bounds allow for a loaded machine (late detection, sleeps that
    /// overshoot); what they still catch is a callback that does not wait (given far beyond
    /// held), or one that never paces.
    #[test]
    fn pace_callback_holds_a_device_with_no_clock_to_its_rate() {
        let mut pacer = Pacer::new(48_000, Direction::Output);
        let paced = AtomicBool::new(false);
        let start = local_now_ns();
        let mut found: Option<i64> = None;
        let mut given = 0u64;
        // Until 1.5 s after it is found (less than the 2 s it takes to be let go), or 10 s.
        loop {
            let now = local_now_ns();
            if now - start > 10_000_000_000 || found.is_some_and(|f| now - f > 1_500_000_000) {
                break;
            }
            let block_start = pace_callback(&mut pacer, Some(&paced), 480);
            if paced.load(Ordering::Relaxed) {
                found.get_or_insert(local_now_ns());
                given += 480;
                assert!(block_start.is_some());
            } else {
                assert!(block_start.is_none());
            }
        }
        let found = found.expect("never paced");
        let after = (found - start) as f64 / 1e9;
        assert!((1.99..8.0).contains(&after), "paced after {after} s");
        let held = (local_now_ns() - found) as f64 / 1e9 * 48_000.0;
        let given = given as f64;
        assert!(
            given <= held + 2.0 * 480.0 && given >= 0.25 * held,
            "{given} frames in {held} frames' time"
        );
    }

    fn offered(channels: u16, min_rate: u32, max_rate: u32, format: SampleFormat) -> Offered {
        Offered {
            channels,
            min_rate,
            max_rate,
            format,
        }
    }

    #[test]
    fn only_an_alsa_hw_device_is_known_to_be_hardware() {
        assert!(known_hardware("alsa:hw:CARD=PCH,DEV=0"));
        assert!(known_hardware("alsa:hw:0,0"));
        for id in [
            "alsa:default",
            "alsa:pipewire",
            "alsa:pulse",
            "alsa:plughw:CARD=PCH,DEV=0",
            "alsa:sysdefault:CARD=PCH",
            "coreaudio:BuiltInMicrophoneDevice",
            "unknown",
        ] {
            assert!(!known_hardware(id), "{id}");
        }
    }

    #[test]
    fn an_input_is_opened_at_the_streams_rate_when_the_device_offers_it() {
        let default = offered(2, 48_000, 48_000, SampleFormat::I32);
        let offered = [
            offered(2, 44_100, 48_000, SampleFormat::I32),
            offered(8, 44_100, 192_000, SampleFormat::I32),
            offered(2, 44_100, 192_000, SampleFormat::I16),
            offered(2, 44_100, 192_000, SampleFormat::I32),
            offered(2, 8_000, 384_000, SampleFormat::U8),
        ];
        // At the default's rate: the default, nothing chosen.
        assert_eq!(choose_input_config(&default, &offered, 48_000), None);
        // The default's channels and type, at the rate.
        assert_eq!(choose_input_config(&default, &offered, 96_000), Some(3));
        assert_eq!(choose_input_config(&default, &offered, 44_100), Some(0));
        // Not offered in a type an input is read in: none, so the default
        // (converted from its rate).
        assert_eq!(choose_input_config(&default, &offered, 384_000), None);
        // Not offered at all.
        assert_eq!(choose_input_config(&default, &offered[..1], 96_000), None);
        assert_eq!(choose_input_config(&default, &[], 96_000), None);
    }

    #[test]
    fn of_configurations_at_the_rate_the_one_most_like_the_default_is_chosen() {
        let default = offered(2, 44_100, 44_100, SampleFormat::F32);
        // Only other channel counts: the most channels, float first.
        let wide = [
            offered(4, 8_000, 192_000, SampleFormat::I16),
            offered(8, 8_000, 192_000, SampleFormat::I16),
            offered(1, 8_000, 192_000, SampleFormat::F32),
        ];
        assert_eq!(choose_input_config(&default, &wide, 96_000), Some(2));
        // The default's channels in another type beat other channels in its own.
        let mixed = [
            offered(8, 8_000, 192_000, SampleFormat::F32),
            offered(2, 8_000, 192_000, SampleFormat::I24),
        ];
        assert_eq!(choose_input_config(&default, &mixed, 192_000), Some(1));
        // Of equals, the first.
        let same = [
            offered(2, 8_000, 192_000, SampleFormat::F32),
            offered(2, 8_000, 192_000, SampleFormat::F32),
        ];
        assert_eq!(choose_input_config(&default, &same, 88_200), Some(0));
    }

    #[test]
    fn a_resync_says_what_the_callback_and_the_clock_did() {
        let stats = PlayerStats::default();
        assert_eq!(stats.last_resync_detail(), None);
        stats.last_resync_error_us.store(-81_250, Ordering::Relaxed);
        stats.resync_ahead_us.store(10_667, Ordering::Relaxed);
        stats
            .resync_callback_ns
            .store(-1_250_000, Ordering::Relaxed);
        stats.resync_model_ns.store(NOT_KNOWN, Ordering::Relaxed);
        stats.resync_ppb.store(-12_340, Ordering::Relaxed);
        stats
            .last_resync_rule
            .store(ResyncRule::Jump.code(), Ordering::Release);
        let detail = stats.last_resync_detail().unwrap();
        assert_eq!(detail.rule, ResyncRule::Jump);
        assert_eq!(detail.error_ms, -81.25);
        assert_eq!(
            detail.to_string(),
            "ahead 10.667 ms; callback -1.250 ms against its frames; clock model unchanged; \
             correction -12.3 ppm"
        );
        stats.resync_callback_ns.store(NOT_KNOWN, Ordering::Relaxed);
        stats.resync_model_ns.store(80_000_000, Ordering::Relaxed);
        assert_eq!(
            stats.last_resync_detail().unwrap().to_string(),
            "ahead 10.667 ms; callback first block; clock model republished, PTP time \
             +80.000 ms; correction -12.3 ppm"
        );
    }

    fn linux() -> Vec<Candidate> {
        [
            (
                "PipeWire Sound Server",
                "alsa:pipewire",
                "PipeWire Sound Server",
            ),
            (
                "Example Codec, EX100 Analog",
                "alsa:sysdefault:CARD=Example_1",
                "Default Audio Device",
            ),
            (
                "Example Codec, EX100 Analog",
                "alsa:front:CARD=Example_1,DEV=0",
                "Front output / input",
            ),
            (
                "Example Codec, EX100 Analog",
                "alsa:hw:CARD=1,DEV=0",
                "Direct hardware device without any conversions",
            ),
            (
                "Example Codec, HDMI 0",
                "alsa:hdmi:CARD=Example,DEV=0",
                "HDMI Audio Output",
            ),
        ]
        .into_iter()
        .map(|(name, id, hint)| Candidate {
            name: name.into(),
            id: id.into(),
            hint: Some(hint.into()),
        })
        .collect()
    }

    #[test]
    fn a_device_error_is_kept_for_the_owner_to_read() {
        use cpal::{Error, ErrorKind};
        let failure = DeviceFailure::default();
        assert_eq!(failure.last(), None);
        failure.record(Error::with_message(
            ErrorKind::DeviceNotAvailable,
            "the device was unplugged",
        ));
        assert_eq!(failure.last().as_deref(), Some("the device was unplugged"));
        // The last one is what is read.
        failure.record(Error::with_message(ErrorKind::StreamInvalidated, "rebuild"));
        assert_eq!(failure.last().as_deref(), Some("rebuild"));
        failure.record(Error::new(ErrorKind::HostUnavailable));
        assert!(failure.last().is_some());
    }

    #[test]
    fn an_input_tells_each_device_error_as_it_comes_and_keeps_the_fatal_one() {
        use cpal::{Error, ErrorKind};
        let told = Arc::new(Mutex::new(Vec::<(bool, String)>::new()));
        let failure = DeviceFailure::default();
        let report: Report = {
            let told = told.clone();
            Arc::new(Mutex::new(move |error: &DeviceError| {
                told.lock()
                    .unwrap()
                    .push((error.is_fatal(), error.to_string()))
            }))
        };
        let mut handle = reporting(failure.clone(), report.clone());
        handle(Error::with_message(ErrorKind::Xrun, "an overrun"));
        assert_eq!(*told.lock().unwrap(), [(false, "an overrun".to_string())]);
        assert_eq!((failure.last(), failure.passed()), (None, 1));
        handle(Error::with_message(
            ErrorKind::DeviceNotAvailable,
            "the device was unplugged",
        ));
        assert_eq!(
            told.lock().unwrap().last(),
            Some(&(true, "the device was unplugged".to_string()))
        );
        assert_eq!(failure.last().as_deref(), Some("the device was unplugged"));
        // The error displays as cpal's does, as `report` printed it.
        let error = Error::new(ErrorKind::HostUnavailable);
        let shown = error.to_string();
        handle(error);
        assert_eq!(told.lock().unwrap().last(), Some(&(true, shown)));
        // Larger blocks are told through the same report, as passing, and are not counted.
        report_grown(&report, Grown { from: 512, to: 768 }, 48_000);
        assert_eq!(
            told.lock().unwrap().last(),
            Some(&(
                false,
                "the card ran over its buffer 3 times within 10 s at blocks of 512 frames \
                 (10.7 ms), and was opened again at 768 frames (16.0 ms)"
                    .to_string()
            ))
        );
        assert_eq!(failure.passed(), 1);
    }

    /// The alert names the delay and the setting that raises it; the
    /// default delay covers 768 frames at 48 kHz.
    #[test]
    fn a_card_that_cannot_keep_up_at_the_capture_delay_says_which_setting_to_raise() {
        assert_eq!(
            delay_short_words(25.0, "--capture-delay-ms"),
            "the sound card can't keep up at 25 ms: raise the capture delay (--capture-delay-ms)"
        );
        assert_eq!(
            blocks::largest_within(capture::DEFAULT_CAPTURE_DELAY_MS, 48_000),
            768
        );
    }

    #[test]
    fn a_passing_device_condition_is_counted_not_a_failure() {
        use cpal::{Error, ErrorKind};
        let failure = DeviceFailure::default();
        for kind in [
            ErrorKind::Xrun,
            ErrorKind::DeviceChanged,
            ErrorKind::RealtimeDenied,
            ErrorKind::BackendError,
            ErrorKind::Other,
        ] {
            failure.record(Error::new(kind));
        }
        assert_eq!(failure.last(), None, "the device still plays");
        assert_eq!(failure.passed(), 5);
    }

    #[test]
    fn an_exact_id_picks_that_device() {
        assert_eq!(choose(&linux(), "alsa:hw:CARD=1,DEV=0"), Ok(3));
        assert_eq!(choose(&linux(), "alsa:front:CARD=Example_1,DEV=0"), Ok(2));
    }

    #[test]
    fn an_id_without_its_host_prefix_is_enough() {
        assert_eq!(choose(&linux(), "hw:CARD=1,DEV=0"), Ok(3));
    }

    #[test]
    fn a_name_matching_one_device_picks_it() {
        assert_eq!(choose(&linux(), "pipewire"), Ok(0));
        assert_eq!(choose(&linux(), "HDMI 0"), Ok(4));
    }

    #[test]
    fn a_name_matching_several_devices_is_refused_with_their_ids() {
        let error = choose(&linux(), "EX100").unwrap_err();
        for id in [
            "alsa:sysdefault:CARD=Example_1",
            "alsa:front:CARD=Example_1,DEV=0",
            "alsa:hw:CARD=1,DEV=0",
        ] {
            assert!(error.contains(id), "{error}");
        }
        assert!(error.contains("Front output / input"), "{error}");
        assert!(!error.contains("alsa:pipewire"), "{error}");
    }

    #[test]
    fn a_name_matching_nothing_says_so() {
        let error = choose(&linux(), "Dante").unwrap_err();
        assert!(error.contains("no device"), "{error}");
    }

    #[test]
    fn unique_names_elsewhere_still_match_by_part() {
        let mac = vec![
            Candidate {
                name: "Example Speakers".into(),
                id: "coreaudio:BuiltInSpeakerDevice".into(),
                hint: None,
            },
            Candidate {
                name: "Example USB Module".into(),
                id: "coreaudio:AppleUSBAudioEngine:Example".into(),
                hint: None,
            },
        ];
        assert_eq!(choose(&mac, "usb module"), Ok(1));
    }

    #[test]
    fn floats_become_integer_samples_at_full_scale() {
        let mut out = [0i16; 5];
        to_device(&[0.0, 0.5, -0.5, 1.0, -1.0], &mut out);
        assert_eq!(out, [0, 16384, -16384, i16::MAX, i16::MIN]);
    }

    #[test]
    fn floats_beyond_full_scale_clip_rather_than_wrap() {
        let mut out = [0i32; 2];
        to_device(&[1.5, -1.5], &mut out);
        assert_eq!(out, [i32::MAX, i32::MIN]);
    }

    #[test]
    fn a_24_bit_stream_passes_through_32_bit_samples_unchanged() {
        // Every 24-bit value survives the trip to a 32-bit card and back.
        let values: Vec<f32> = [-8_388_608i32, -8_388_607, -1, 0, 1, 12_345, 8_388_607]
            .iter()
            .map(|v| *v as f32 / 8_388_608.0)
            .collect();
        let mut device = vec![0i32; values.len()];
        to_device(&values, &mut device);
        let mut back = vec![0f32; values.len()];
        from_device(&device, &mut back);
        assert_eq!(back, values);
        assert_eq!(device[5], 12_345 << 8);
    }

    /// What a 24-bit card makes of a sample cpal hands it: the low three
    /// bytes of its 32-bit container (ALSA's S24_LE), sign and all.
    fn heard_24(sample: I24) -> i32 {
        (sample.inner() << 8) >> 8
    }

    const SUBNORMAL: f32 = f32::MIN_POSITIVE / 4.0;

    /// The largest 24-bit value, as a float, and the float just above it.
    const I24_MAX: f32 = 8_388_607.0 / 8_388_608.0;

    fn above(value: f32) -> f32 {
        f32::from_bits(value.to_bits() + 1)
    }

    /// The float just below `value`, a negative one (one more in its bits).
    fn below(value: f32) -> f32 {
        assert!(value < 0.0);
        f32::from_bits(value.to_bits() + 1)
    }

    /// Every edge the guard has to hold, for a card of `T`, through the
    /// real conversion (`cpal`'s, which is `dasp_sample`'s): the samples
    /// that come out, and what the guard counted.
    fn through_card<T: FromSample<f32> + Copy + Default>(
        format: SampleFormat,
    ) -> (Vec<T>, GuardCounts) {
        let mut floats = vec![
            1.0,
            -1.0,
            I24_MAX,
            above(I24_MAX),
            f32::MAX,
            f32::MIN,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            SUBNORMAL,
            -SUBNORMAL,
            0.5,
            below(-1.0),
            -1.5,
        ];
        let mut out = vec![T::default(); floats.len()];
        let counters = GuardCounters::new();
        let limit = card_limit(format, OutputOptions::default()).unwrap();
        to_card(&mut floats, &mut out, limit, &counters);
        (out, counters.read())
    }

    /// What an output's levels say of a block of `value` in a card's format:
    /// what the card is given, so after the guard's clamp; and the guard's
    /// counts, which the measuring leaves alone.
    fn measured_at_card<T: FromSample<f32> + Copy + Default>(
        format: SampleFormat,
        value: f32,
    ) -> (f32, GuardCounts) {
        let (levels, tap) = Levels::new(2);
        let mut end = CardEnd {
            guard: Arc::new(GuardCounters::new()),
            tap: Some(tap),
        };
        let limit = card_limit(format, OutputOptions::default()).unwrap();
        let mut watch = levels.watch().unwrap();
        let mut floats = [value, 0.0].repeat(480);
        if format == SampleFormat::F32 {
            end.floats(&mut floats, limit);
        } else {
            end.convert(&mut floats, &mut [T::default(); 960], limit);
        }
        let all = watch.read().expect("a block was measured");
        let peak = |channel: usize| all[channel].expect("sound").peak;
        assert_eq!(peak(1), 0.0, "the other channel is silent");
        (peak(0), end.guard.read())
    }

    #[test]
    fn an_outputs_levels_are_of_what_the_card_is_given() {
        for value in [1.5f32, 1.0, -1.0, 0.25, 0.0] {
            let most = |full: f32| value.abs().min(if value < 0.0 { 1.0 } else { full });
            let of = [
                (measured_at_card::<f32>(SampleFormat::F32, value), 1.0),
                (
                    measured_at_card::<i32>(SampleFormat::I32, value),
                    f32::from_bits(0x3F7F_FFFF),
                ),
                (
                    measured_at_card::<I24>(SampleFormat::I24, value),
                    8_388_607.0 / 8_388_608.0,
                ),
                (
                    measured_at_card::<i16>(SampleFormat::I16, value),
                    32_767.0 / 32_768.0,
                ),
            ];
            for ((peak, counts), full) in of {
                assert_eq!(peak, most(full), "{value} at a card of {full}");
                assert_eq!(
                    counts.clamped,
                    if value > full { 480 } else { 0 },
                    "{value} at a card of {full}"
                );
            }
        }
        let (peak, counts) = measured_at_card::<f32>(SampleFormat::F32, f32::NAN);
        assert_eq!((peak, counts.non_finite), (0.0, 480), "silenced first");
    }

    #[test]
    fn every_edge_reaches_a_24_bit_card_in_range_and_with_its_sign() {
        let (out, counts) = through_card::<I24>(SampleFormat::I24);
        let inner: Vec<i32> = out.iter().map(|s| s.inner()).collect();
        assert_eq!(
            inner,
            [
                8_388_607, -8_388_608, 8_388_607, 8_388_607, 8_388_607, -8_388_608, 0, 0, 0, 0, 0,
                4_194_304, -8_388_608, -8_388_608
            ]
        );
        for sample in &out {
            assert!((-8_388_608..=8_388_607).contains(&sample.inner()));
            // The card hears what was meant: nothing wrapped.
            assert_eq!(heard_24(*sample), sample.inner());
        }
        // +1.0, the float above the largest value, f32::MAX, f32::MIN, the
        // float below -1.0 and -1.5.
        assert_eq!(counts, GuardCounts::new(6, 3));
    }

    #[test]
    fn every_edge_reaches_a_16_bit_card_in_range_and_with_its_sign() {
        let (out, counts) = through_card::<i16>(SampleFormat::I16);
        assert_eq!(
            out,
            [
                i16::MAX,
                i16::MIN,
                i16::MAX,
                i16::MAX,
                i16::MAX,
                i16::MIN,
                0,
                0,
                0,
                0,
                0,
                16_384,
                i16::MIN,
                i16::MIN
            ]
        );
        // I24_MAX is above 16-bit full scale too.
        assert_eq!(counts, GuardCounts::new(7, 3));
    }

    #[test]
    fn every_edge_reaches_a_32_bit_card_in_range_and_with_its_sign() {
        let (out, counts) = through_card::<i32>(SampleFormat::I32);
        let top = 2_147_483_520; // the largest f32 below 1.0, converted
        assert_eq!(
            out,
            [
                top,
                i32::MIN,
                8_388_607 << 8,
                // One f32 step (2^-24) above, at 2^31 to full scale.
                (8_388_607 << 8) + 128,
                top,
                i32::MIN,
                0,
                0,
                0,
                0,
                0,
                1 << 30,
                i32::MIN,
                i32::MIN
            ]
        );
        // +1.0, f32::MAX, f32::MIN, the float below -1.0 and -1.5.
        assert_eq!(counts, GuardCounts::new(5, 3));
    }

    #[test]
    fn a_float_card_is_clamped_to_full_scale_unless_given_headroom() {
        let edges = [
            1.0,
            -1.0,
            1.5,
            f32::MAX,
            f32::MIN,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            SUBNORMAL,
        ];
        let counters = GuardCounters::new();
        let mut block = edges;
        let limit = card_limit(SampleFormat::F32, OutputOptions::default()).unwrap();
        counters.guard(&mut block, limit);
        assert_eq!(block, [1.0, -1.0, 1.0, 1.0, -1.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(counters.read(), GuardCounts::new(3, 3));

        let mut block = edges;
        let headroom = OutputOptions::default().with_card_headroom(true);
        let limit = card_limit(SampleFormat::F32, headroom).unwrap();
        counters.guard(&mut block, limit);
        assert_eq!(
            block,
            [1.0, -1.0, 1.5, f32::MAX, f32::MIN, 0.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(counters.read(), GuardCounts::new(3, 6));
    }

    #[test]
    fn headroom_is_refused_for_an_integer_card() {
        let headroom = OutputOptions::default().with_card_headroom(true);
        for format in [SampleFormat::I16, SampleFormat::I24, SampleFormat::I32] {
            let refused = card_limit(format, headroom).unwrap_err();
            assert!(refused.contains("needs a float card"), "{refused}");
        }
        assert!(card_limit(SampleFormat::U8, OutputOptions::default()).is_err());
    }

    /// The bug this guard is for, through cpal's own conversion: a sample
    /// at full scale, +1.0, wrapped to the most negative value a 24-bit
    /// card has, and one above it to another negative one; the float just
    /// below -1.0 wrapped to the most positive value, and -1.5 to another
    /// positive one. Guarded, each is the full scale of its own sign.
    #[test]
    fn samples_beyond_full_scale_wrapped_on_a_24_bit_card_and_no_longer_do() {
        let loud = [1.0f32, 1.5, below(-1.0), -1.5];
        let mut unguarded = [I24::new_unchecked(0); 4];
        to_device(&loud, &mut unguarded);
        let heard: Vec<i32> = unguarded.iter().map(|s| heard_24(*s)).collect();
        assert_eq!(heard, [-8_388_608, -4_194_304, 8_388_607, 4_194_304]);

        let mut floats = loud;
        let mut guarded = [I24::new_unchecked(0); 4];
        to_card(
            &mut floats,
            &mut guarded,
            OutputLimit::integer(24),
            &GuardCounters::new(),
        );
        let heard: Vec<i32> = guarded.iter().map(|s| heard_24(*s)).collect();
        assert_eq!(heard, [8_388_607, 8_388_607, -8_388_608, -8_388_608]);
    }

    #[test]
    fn integer_samples_become_floats() {
        let mut out = [0f32; 3];
        from_device(&[0i16, 16384, i16::MIN], &mut out);
        assert_eq!(out, [0.0, 0.5, -1.0]);
    }

    /// Only a card that Linux lists as a USB one: the loopback card, which overran at short
    /// blocks, HD audio, a sound server's plug-in and a card that is not there are not.
    #[test]
    fn only_a_usb_card_opened_directly_is_read_in_short_blocks() {
        let cards = std::env::temp_dir().join(format!("anyway-cards-{}", std::process::id()));
        for (card, usb) in [
            ("card0", true),
            ("USB", true),
            ("card2", false),
            ("Loopback", false),
        ] {
            std::fs::create_dir_all(cards.join(card)).unwrap();
            if usb {
                std::fs::write(cards.join(card).join("usbid"), "1235:8202").unwrap();
            }
        }
        let usb = |id: &str| is_usb_card(id, &cards);
        assert!(usb("alsa:hw:CARD=0,DEV=0"));
        assert!(usb("alsa:hw:CARD=USB,DEV=0"));
        for other in [
            "alsa:hw:CARD=2,DEV=0",
            "alsa:hw:CARD=Loopback,DEV=1",
            "alsa:hw:CARD=9,DEV=0",
            "alsa:plughw:CARD=0,DEV=0",
            "alsa:pipewire",
            "alsa:hw:CARD=,DEV=0",
            "alsa:hw:CARD=../card0,DEV=0",
        ] {
            assert!(!usb(other), "{other}");
        }
        std::fs::remove_dir_all(&cards).unwrap();
    }

    #[test]
    fn three_overruns_within_ten_seconds_are_too_many_for_short_blocks() {
        let s = 1_000_000_000;
        let mut o = blocks::Overruns::default();
        assert_eq!([0, 6, 11, 17].map(|t| o.note(t * s)), [false; 4]);
        assert!(o.note(20 * s), "11, 17 and 20 s");
        let mut o = blocks::Overruns::default();
        assert_eq!([1, 1, 1].map(|t| o.note(t)), [false, false, true]);
    }

    /// The whole way of a card that never keeps up, asked for short blocks: given up once at
    /// 256 frames, opened again at 512 and the default delay, grown to 768 and no further, and
    /// its owner told. Each step is taken by the same count of overruns.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_card_that_never_keeps_up_at_short_blocks_is_opened_twice_more_and_then_left() {
        let cards = std::env::temp_dir().join(format!("anyway-slow-card-{}", std::process::id()));
        std::fs::create_dir_all(cards.join("SlowTest")).unwrap();
        std::fs::write(cards.join("SlowTest/usbid"), "1235:8202").unwrap();
        let id = "alsa:hw:CARD=SlowTest,DEV=0";
        let size = cpal::SupportedBufferSize::Range {
            min: 8,
            max: 192_000,
        };
        let card = cpal::SupportedStreamConfig::new(2, 48_000, size, cpal::SampleFormat::I32);
        let next = |frames, delay| {
            blocks::next_block(frames, 48_000, &size, blocks::largest_within(delay, 48_000))
        };

        assert!(!reads_short(false, id, &cards), "only when asked for");
        assert!(reads_short(true, id, &cards));
        let (first, delay) = input_block(&card, true);
        assert_eq!((first, delay), (Some(256), 12.0));
        let limit = next(256, delay).unwrap_err();
        assert_eq!(limit, blocks::Limit::Most);
        let end = keeps_overrunning(id, Delay::Short, 256, 48_000, limit);
        let KeepsOverrunning::OpenAgain(words) = end else {
            panic!("{end:?}");
        };
        assert!(words.contains("256 frames (5.3 ms)"), "{words}");

        // Asked for again, and every time from then on.
        let short = reads_short(true, id, &cards);
        assert!(!short);
        let (first, delay) = input_block(&card, short);
        assert_eq!((first, delay), (Some(512), 25.0));
        assert_eq!(next(512, delay), Ok(768));
        let limit = next(768, delay).unwrap_err();
        assert_eq!(
            keeps_overrunning(id, DEFAULT_DELAY, 768, 48_000, limit),
            KeepsOverrunning::Alert {
                words: delay_short_words(25.0, "the capture delay setting"),
                raise: true,
            }
        );
        // Where the card is the limit, no delay helps, and none is asked for.
        let end = keeps_overrunning(id, DEFAULT_DELAY, 640, 48_000, blocks::Limit::Card);
        assert!(matches!(end, KeepsOverrunning::Alert { raise: false, .. }));
        std::fs::remove_dir_all(&cards).unwrap();
    }

    /// Shorter blocks and a shorter delay go together, and only where the card takes both.
    #[test]
    fn short_blocks_and_the_shorter_delay_go_together() {
        let card = |rate, min, max| {
            let size = cpal::SupportedBufferSize::Range { min, max };
            cpal::SupportedStreamConfig::new(2, rate, size, cpal::SampleFormat::I32)
        };
        let told = |c, short| input_block(&c, short);
        let default = capture::DEFAULT_CAPTURE_DELAY_MS;
        let fixed = Some;
        assert_eq!(told(card(48_000, 8, 192_000), true), (fixed(256), 12.0));
        assert_eq!(told(card(44_100, 8, 192_000), true), (fixed(256), 12.0));
        assert_eq!(told(card(96_000, 8, 192_000), true), (fixed(512), 12.0));
        // As ever when not asked for, or when the card's shortest block is longer.
        assert_eq!(told(card(48_000, 8, 192_000), false).1, default);
        assert_eq!(told(card(48_000, 1024, 4096), true).1, default);
        if cfg!(target_os = "linux") {
            assert_eq!(told(card(48_000, 8, 192_000), false).0, fixed(512));
            assert_eq!(told(card(48_000, 1024, 4096), true).0, fixed(1024));
        }
    }

    /// A control and the mixer it commands, for a device of 2 channels at
    /// 48 kHz, with no sound card.
    fn control() -> (Control, Mixer) {
        Control::with_mixer(2, 48_000)
    }

    fn feed() -> FeedConfig {
        use anyway_stream::clock::ClockModel;
        use anyway_stream::ring::ring;
        use anyway_stream::stream_clock::SharedStreamClock;
        let clock = Arc::new(SharedStreamClock::new());
        clock.publish(Some(ClockModel::fixed(0, 1_797_000_000_000_000_000)));
        let (_writer, reader) = ring(1, 48_000);
        FeedConfig {
            reader,
            clock,
            running_late: Arc::new(AtomicU32::new(0)),
            media: MediaClock {
                sample_rate: 48_000,
                offset: 0,
            },
            link_offset: LinkOffset::fixed(48_000, 2400),
            stream_channels: 1,
            map: vec![Some(0), Some(0)],
        }
    }

    /// Runs one block, as the sound card would.
    fn block(mixer: &mut Mixer) {
        let mut data = vec![0.0f32; 480 * 2];
        mixer.render(&mut data, 5_000_000, 5_000_000);
    }

    #[test]
    fn a_mono_stream_plays_on_every_channel_and_others_in_order() {
        assert_eq!(single_feed_map(1, 2), [Some(0), Some(0)]);
        assert_eq!(single_feed_map(1, 4), [Some(0); 4]);
        assert_eq!(single_feed_map(2, 2), [Some(0), Some(1)]);
        // More device channels than the stream has: the rest stay silent.
        assert_eq!(single_feed_map(2, 4), [Some(0), Some(1), None, None]);
        // More stream channels than the device has: the extra are unheard.
        assert_eq!(single_feed_map(8, 2), [Some(0), Some(1)]);
    }

    #[test]
    fn feed_ids_are_never_reused() {
        let (mut control, mut mixer) = control();
        let (first, _) = control.add(feed()).unwrap();
        block(&mut mixer);
        control.remove(first);
        for _ in 0..3 {
            block(&mut mixer);
        }
        let (second, _) = control.add(feed()).unwrap();
        assert_ne!(first, second);
        // The first feed has been retired by now and is let go.
        assert_eq!(control.held(), 1);
    }

    #[test]
    fn a_65th_feed_is_refused_rather_than_retired() {
        let (mut control, mut mixer) = control();
        for _ in 0..64 {
            control.add(feed()).unwrap();
        }
        block(&mut mixer);
        let error = control.add(feed()).err().expect("a 65th feed was taken");
        assert!(error.to_string().contains("64"), "{error}");
        assert_eq!(control.held(), 64);
    }

    #[test]
    fn add_says_why_it_refused() {
        let (mut control, mut mixer) = control();
        let mut wrong = feed();
        wrong.map = vec![Some(0)];
        assert!(matches!(control.add(wrong), Err(AddError::Map(_))));
        for _ in 0..MAX_FEEDS {
            control.add(feed()).unwrap();
        }
        block(&mut mixer);
        assert!(matches!(control.add(feed()), Err(AddError::Full)));
    }

    #[test]
    fn a_full_command_channel_says_busy() {
        let (mut control, _mixer) = control();
        while control
            .commands
            .try_send(MixerCommand::Remove(FeedId(u32::MAX)))
            .is_ok()
        {}
        assert!(matches!(control.add(feed()), Err(AddError::Busy)));
    }

    #[test]
    fn collect_frees_retired_feeds() {
        let (mut control, mut mixer) = control();
        let (id, stats) = control.add(feed()).unwrap();
        block(&mut mixer);
        control.remove(id);
        for _ in 0..3 {
            block(&mut mixer);
        }
        // The retired feed still holds its stats until it is collected.
        assert_eq!(Arc::strong_count(&stats), 2);
        control.collect();
        assert_eq!(Arc::strong_count(&stats), 1);
        assert_eq!(control.held(), 0);
    }

    #[test]
    fn a_full_command_channel_refuses_an_add_and_keeps_a_removal() {
        let (mut control, mut mixer) = control();
        let (id, _) = control.add(feed()).unwrap();
        block(&mut mixer);
        // The mixer is not running: fill the channel with removals of
        // feeds that do not exist, as a stand-in for anything queued.
        while control
            .commands
            .try_send(MixerCommand::Remove(FeedId(u32::MAX)))
            .is_ok()
        {}
        assert!(control.add(feed()).is_err());
        control.remove(id);
        assert_eq!(control.waiting_removals(), 1);
        // Once the mixer has run, the next call sends it.
        block(&mut mixer);
        control.collect();
        assert_eq!(control.waiting_removals(), 0);
        for _ in 0..3 {
            block(&mut mixer);
        }
        control.collect();
        assert_eq!(control.held(), 0);
    }
}
