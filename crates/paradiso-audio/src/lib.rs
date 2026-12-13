//! Sound card input and output through the system's audio API.

use std::error::Error;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, InputCallbackInfo, OutputCallbackInfo, SampleFormat, SizedSample, I24};
use paradiso::capture::{self, CaptureReader};
use paradiso::clock::{ClockSource, MediaClock};
use paradiso::net::local_now_ns;
use paradiso::playout::{LinkOffset, OffsetStep, Playout};
use paradiso::resample::TAPS;
use paradiso::ring::RingReader;

pub mod mixer;

pub use mixer::{feed_state, FeedConfig, FeedId, FeedState, Mixer, MixerCommand};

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
            "no device named like \"{wanted}\" (see `paradiso devices`)"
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

/// What the playout loop is doing, readable from another thread.
#[derive(Default)]
pub struct PlayerStats {
    pub(crate) correction_ppb: AtomicI64,
    pub(crate) error_us: AtomicI64,
    pub(crate) resyncs: AtomicU64,
    /// Smallest gap seen between the last frame a block needed and the
    /// newest frame received, in microseconds; negative means silence was
    /// played. `i64::MAX` when no block has run since it was last read.
    pub(crate) margin_us: AtomicI64,
    /// Frames played as silence because they had not arrived.
    pub(crate) underrun_frames: AtomicU64,
    /// The link offset in use, in microseconds; 0 while the card is still
    /// being learned.
    pub(crate) offset_us: AtomicI64,
    /// Times the offset had to be raised.
    pub(crate) offset_raises: AtomicU64,
    /// Runs of lost audio played, faded at their edges.
    pub(crate) gaps: AtomicU64,
}

impl PlayerStats {
    /// (rate correction in ppm, distance from target in ms, resyncs)
    pub fn read(&self) -> (f64, f64, u64) {
        (
            self.correction_ppb.load(Ordering::Relaxed) as f64 / 1e3,
            self.error_us.load(Ordering::Relaxed) as f64 / 1e3,
            self.resyncs.load(Ordering::Relaxed),
        )
    }

    /// (link offset in ms, times raised), once the card has been learned.
    pub fn offset(&self) -> Option<(f64, u64)> {
        let us = self.offset_us.load(Ordering::Relaxed);
        (us > 0).then(|| (us as f64 / 1e3, self.offset_raises.load(Ordering::Relaxed)))
    }

    /// Runs of lost audio played so far.
    pub fn gaps(&self) -> u64 {
        self.gaps.load(Ordering::Relaxed)
    }

    /// Frames played as silence so far because they had not arrived.
    pub fn underrun_frames(&self) -> u64 {
        self.underrun_frames.load(Ordering::Relaxed)
    }

    /// The tightest margin, in ms, since this was last called: how long
    /// before it was needed the audio arrived. Negative means it was late.
    pub fn take_margin_ms(&self) -> Option<f64> {
        let margin = self.margin_us.swap(i64::MAX, Ordering::Relaxed);
        (margin != i64::MAX).then_some(margin as f64 / 1e3)
    }
}

/// A running output stream. Playback stops when this is dropped.
pub struct Player {
    _stream: cpal::Stream,
    pub stats: Arc<PlayerStats>,
    pub description: String,
}

/// The largest block, in device frames, that space is set aside for. A
/// larger one still plays, but the callback has to ask for memory once.
const RESERVED_FRAMES: usize = 8192;

/// Writes float samples to a sound card's own sample type. Values beyond
/// full scale clip.
fn to_device<T: FromSample<f32>>(floats: &[f32], out: &mut [T]) {
    for (out, float) in out.iter_mut().zip(floats) {
        *out = T::from_sample_(*float);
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

/// The block size to ask a card for: the power of two nearest above 10 ms,
/// within what the card allows. `None` when the card does not say what it
/// allows, and the choice is left to it.
fn block_frames(sample_rate: u32, allowed: &cpal::SupportedBufferSize) -> Option<u32> {
    match allowed {
        cpal::SupportedBufferSize::Range { min, max } => {
            Some((sample_rate / 100).next_power_of_two().clamp(*min, *max))
        }
        cpal::SupportedBufferSize::Unknown => None,
    }
}

/// The configuration to open a card with. Left to itself a raw ALSA device
/// can choose blocks of 16,384 frames (a third of a second), far more than
/// any link offset should cover, so on Linux a block of about 10 ms is
/// asked for. PipeWire already uses that and is unchanged by the request.
fn stream_config(supported: cpal::SupportedStreamConfig) -> cpal::StreamConfig {
    let block = block_frames(supported.sample_rate(), supported.buffer_size());
    let mut config: cpal::StreamConfig = supported.into();
    if let (true, Some(frames)) = (cfg!(target_os = "linux"), block) {
        config.buffer_size = cpal::BufferSize::Fixed(frames);
    }
    config
}

fn report(error: cpal::Error) {
    eprintln!("audio device: {error}");
}

/// An output stream on a card of any supported sample type. `fill` always
/// writes floats; for an integer card they are converted on the way out,
/// through space set aside here so the callback asks for no memory.
fn output_stream<F>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: SampleFormat,
    mut fill: F,
) -> Result<cpal::Stream>
where
    F: FnMut(&mut [f32], &OutputCallbackInfo) + Send + 'static,
{
    fn converting<T, F>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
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
                to_device(&floats, data);
            },
            report,
            None,
        )?)
    }
    match format {
        SampleFormat::F32 => Ok(device.build_output_stream(
            config,
            move |data: &mut [f32], info: &OutputCallbackInfo| fill(data, info),
            report,
            None,
        )?),
        SampleFormat::I32 => converting::<i32, F>(device, config, fill),
        SampleFormat::I24 => converting::<I24, F>(device, config, fill),
        SampleFormat::I16 => converting::<i16, F>(device, config, fill),
        other => Err(format!(
            "output device uses {other} samples; float and 16-, 24- and 32-bit integer are supported"
        )
        .into()),
    }
}

/// An input stream on a card of any supported sample type; `take` always
/// reads floats.
fn input_stream<F>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: SampleFormat,
    mut take: F,
) -> Result<cpal::Stream>
where
    F: FnMut(&[f32], &InputCallbackInfo) + Send + 'static,
{
    fn converting<T, F>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        mut take: F,
    ) -> Result<cpal::Stream>
    where
        T: SizedSample,
        f32: FromSample<T>,
        F: FnMut(&[f32], &InputCallbackInfo) + Send + 'static,
    {
        let mut floats: Vec<f32> = Vec::with_capacity(RESERVED_FRAMES * config.channels as usize);
        Ok(device.build_input_stream(
            config,
            move |data: &[T], info: &InputCallbackInfo| {
                floats.resize(data.len(), 0.0);
                from_device(data, &mut floats);
                take(&floats, info);
            },
            report,
            None,
        )?)
    }
    match format {
        SampleFormat::F32 => Ok(device.build_input_stream(
            config,
            move |data: &[f32], info: &InputCallbackInfo| take(data, info),
            report,
            None,
        )?),
        SampleFormat::I32 => converting::<i32, F>(device, config, take),
        SampleFormat::I24 => converting::<I24, F>(device, config, take),
        SampleFormat::I16 => converting::<i16, F>(device, config, take),
        other => Err(format!(
            "input device uses {other} samples; float and 16-, 24- and 32-bit integer are supported"
        )
        .into()),
    }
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
pub fn start_playback(
    device_name_part: Option<&str>,
    mut receiver: RingReader,
    clock: Arc<dyn ClockSource>,
    running_late: Arc<AtomicU32>,
    media: MediaClock,
    mut link_offset: LinkOffset,
    stream_channels: usize,
) -> Result<Player> {
    let host = cpal::default_host();
    let device = match device_name_part {
        Some(part) => find_device(host.output_devices()?, part, "output")?,
        None => host
            .default_output_device()
            .ok_or("no default output device")?,
    };
    let supported = device.default_output_config()?;
    let format = supported.sample_format();
    let config = stream_config(supported);
    let device_channels = config.channels as usize;
    let device_rate = config.sample_rate;
    let description = format!(
        "\"{}\" at {device_rate} Hz, {device_channels} channels, {format} samples",
        device_name(&device)
    );

    let stats = Arc::new(PlayerStats::default());
    stats.margin_us.store(i64::MAX, Ordering::Relaxed);
    let rate_ratio = media.sample_rate as f64 / device_rate as f64;
    let shared = stats.clone();
    let mut playout = Playout::new(stream_channels, media.sample_rate, device_rate);
    let mut scratch: Vec<f32> = Vec::with_capacity(RESERVED_FRAMES * stream_channels);
    let mut model = clock.clock();
    // The newest frame received as of the block before, to tell a stream
    // that is late from one that has stopped.
    let mut last_newest: Option<u32> = None;

    let stream = output_stream(
        &device,
        config,
        format,
        move |data: &mut [f32], info: &OutputCallbackInfo| {
            // When this block's first frame reaches the converter.
            let timestamp = info.timestamp();
            let ahead = timestamp
                .playback
                .duration_since(timestamp.callback)
                .as_nanos() as i64;
            let play_local = local_now_ns() + ahead;

            let frames = data.len() / device_channels;
            // If the clock is being updated this instant, the last answer
            // is as good.
            // A clock that has gone away is carried on from the
            // last it gave; before the first, there is nothing to play to.
            if let Some(Some(latest)) = clock.try_clock() {
                model = Some(latest);
            }
            let Some(model) = model else {
                data.fill(0.0);
                return;
            };
            // What the card needs before audio can be late: its delay to
            // playing this block, the block, and the resampler's reach
            // ahead.
            let block = (frames as f64 * rate_ratio).ceil() as u32;
            let delay = (ahead as f64 * media.sample_rate as f64 / 1e9).ceil() as u32;
            let card = delay + block + (TAPS / 2) as u32;
            match link_offset.before_block(card, block) {
                OffsetStep::Settling => {
                    data.fill(0.0);
                    return;
                }
                OffsetStep::Play { raised } => {
                    if raised {
                        playout.restart();
                    }
                }
            }
            // Packets that come in bunches need more than the card does.
            if link_offset.cover_network(running_late.load(Ordering::Relaxed)) {
                playout.restart();
            }
            let offset = link_offset.frames();
            let (frame, fraction) = media.position(model.ptp_ns(play_local));
            let target = (media.timestamp(frame).wrapping_sub(offset), fraction);

            scratch.resize(frames * stream_channels, 0.0);
            playout.render(&mut receiver, target, &mut scratch);
            let newest = receiver.head();
            shared
                .underrun_frames
                .store(receiver.underrun_frames(), Ordering::Relaxed);
            if let (Some(newest), Some((next, _))) = (newest, playout.position()) {
                let needed = next.wrapping_add((TAPS / 2) as u32);
                let margin = newest.wrapping_sub(needed) as i32;
                let margin_us = margin as i64 * 1_000_000 / media.sample_rate as i64;
                shared.margin_us.fetch_min(margin_us, Ordering::Relaxed);
                // Late while the stream keeps arriving: move the offset
                // rather than play part of every block as silence.
                let arrived = newest.wrapping_sub(last_newest.unwrap_or(newest));
                last_newest = Some(newest);
                if link_offset.after_block(margin, arrived, block) {
                    playout.restart();
                }
            }
            let offset_us = link_offset.frames() as i64 * 1_000_000 / media.sample_rate as i64;
            shared.offset_us.store(offset_us, Ordering::Relaxed);
            shared
                .offset_raises
                .store(link_offset.raises() as u64, Ordering::Relaxed);

            // Stream channels map to device channels in order; a mono
            // stream goes to every channel.
            for (out, source) in data
                .chunks_exact_mut(device_channels)
                .zip(scratch.chunks_exact(stream_channels))
            {
                for (channel, sample) in out.iter_mut().enumerate() {
                    *sample = match source.get(channel) {
                        Some(value) => *value,
                        None if stream_channels == 1 => source[0],
                        None => 0.0,
                    };
                }
            }

            let s = playout.stats();
            shared
                .correction_ppb
                .store((s.correction_ppm * 1e3) as i64, Ordering::Relaxed);
            let error_us = s.error_frames * 1e6 / media.sample_rate as f64;
            shared.error_us.store(error_us as i64, Ordering::Relaxed);
            shared.resyncs.store(s.resyncs, Ordering::Relaxed);
            shared.gaps.store(s.gaps, Ordering::Relaxed);
        },
    )?;
    stream.play()?;
    Ok(Player {
        _stream: stream,
        stats,
        description,
    })
}

/// A running input stream. Capture stops when this is dropped.
pub struct Recorder {
    _stream: cpal::Stream,
    pub buffer: CaptureReader,
    pub device_rate: u32,
    pub description: String,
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
    let config = stream_config(supported);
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

    let stream = input_stream(
        &device,
        config,
        format,
        move |data: &[f32], info: &InputCallbackInfo| {
            // When this block's first frame left the converter.
            let timestamp = info.timestamp();
            let behind = timestamp
                .callback
                .duration_since(timestamp.capture)
                .as_nanos() as i64;
            let captured_at = local_now_ns() - behind;

            scratch.clear();
            for frame in data.chunks_exact(device_channels) {
                for channel in 0..stream_channels {
                    scratch.push(*frame.get(channel).unwrap_or(&frame[0]));
                }
            }
            writer.write(&scratch, captured_at);
        },
    )?;
    stream.play()?;
    Ok(Recorder {
        _stream: stream,
        buffer,
        device_rate,
        description,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux() -> Vec<Candidate> {
        [
            (
                "PipeWire Sound Server",
                "alsa:pipewire",
                "PipeWire Sound Server",
            ),
            (
                "HD-Audio Generic, ALC285 Analog",
                "alsa:sysdefault:CARD=Generic_1",
                "Default Audio Device",
            ),
            (
                "HD-Audio Generic, ALC285 Analog",
                "alsa:front:CARD=Generic_1,DEV=0",
                "Front output / input",
            ),
            (
                "HD-Audio Generic, ALC285 Analog",
                "alsa:hw:CARD=1,DEV=0",
                "Direct hardware device without any conversions",
            ),
            (
                "HD-Audio Generic, HDMI 0",
                "alsa:hdmi:CARD=Generic,DEV=0",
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
    fn an_exact_id_picks_that_device() {
        assert_eq!(choose(&linux(), "alsa:hw:CARD=1,DEV=0"), Ok(3));
        assert_eq!(choose(&linux(), "alsa:front:CARD=Generic_1,DEV=0"), Ok(2));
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
        let error = choose(&linux(), "ALC285").unwrap_err();
        for id in [
            "alsa:sysdefault:CARD=Generic_1",
            "alsa:front:CARD=Generic_1,DEV=0",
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
                name: "MacBook Pro Speakers".into(),
                id: "coreaudio:BuiltInSpeakerDevice".into(),
                hint: None,
            },
            Candidate {
                name: "Dante USB I/O Module".into(),
                id: "coreaudio:AppleUSBAudioEngine:Audinate".into(),
                hint: None,
            },
        ];
        assert_eq!(choose(&mac, "dante"), Ok(1));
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

    #[test]
    fn integer_samples_become_floats() {
        let mut out = [0f32; 3];
        from_device(&[0i16, 16384, i16::MIN], &mut out);
        assert_eq!(out, [0.0, 0.5, -1.0]);
    }

    #[test]
    fn asks_for_blocks_of_about_ten_milliseconds() {
        let any = cpal::SupportedBufferSize::Range {
            min: 16,
            max: 262_144,
        };
        assert_eq!(block_frames(48_000, &any), Some(512));
        assert_eq!(block_frames(44_100, &any), Some(512));
        assert_eq!(block_frames(96_000, &any), Some(1024));
    }

    #[test]
    fn keeps_the_block_within_what_the_card_allows() {
        let coarse = cpal::SupportedBufferSize::Range {
            min: 2048,
            max: 8192,
        };
        assert_eq!(block_frames(48_000, &coarse), Some(2048));
        let fine = cpal::SupportedBufferSize::Range { min: 16, max: 256 };
        assert_eq!(block_frames(48_000, &fine), Some(256));
        assert_eq!(
            block_frames(48_000, &cpal::SupportedBufferSize::Unknown),
            None
        );
    }
}
