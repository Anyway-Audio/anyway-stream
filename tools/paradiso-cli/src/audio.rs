//! Sound card input and output through the system's audio API.

use std::error::Error;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{InputCallbackInfo, OutputCallbackInfo, SampleFormat};
use paradiso::capture::{self, CaptureReader};
use paradiso::clock::MediaClock;
use paradiso::net::local_now_ns;
use paradiso::playout::{LinkOffset, OffsetStep, Playout};
use paradiso::ptp_service::PtpService;
use paradiso::resample::TAPS;
use paradiso::ring::RingReader;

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
    correction_ppb: AtomicI64,
    error_us: AtomicI64,
    resyncs: AtomicU64,
    /// Smallest gap seen between the last frame a block needed and the
    /// newest frame received, in microseconds; negative means silence was
    /// played. `i64::MAX` when no block has run since it was last read.
    margin_us: AtomicI64,
    /// Frames played as silence because they had not arrived.
    underrun_frames: AtomicU64,
    /// The link offset in use, in microseconds; 0 while the card is still
    /// being learned.
    offset_us: AtomicI64,
    /// Times the offset had to be raised.
    offset_raises: AtomicU64,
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

/// Starts playing a stream on an output device, reading it through
/// `receiver`. The device's callback takes no lock and, once running, asks
/// for no memory.
///
/// With a locked PTP clock, the frame with timestamp T leaves the converter
/// `link_offset` frames after T on the network clock; the offset has to
/// cover the network, the card's own buffering and one block. The card's
/// part is measured on every block from the time it says the block will
/// play, and the offset is raised, never lowered, when that or late audio
/// shows it is short (see [`LinkOffset`]). Without a PTP clock there is no
/// absolute time to hit, so each block ends `link_offset` behind the newest
/// packet.
pub fn start_playback(
    device_name_part: Option<&str>,
    mut receiver: RingReader,
    ptp: Option<Arc<PtpService>>,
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
    if supported.sample_format() != SampleFormat::F32 {
        return Err(format!(
            "output device uses {} samples; only 32-bit float devices are supported so far",
            supported.sample_format()
        )
        .into());
    }
    let config: cpal::StreamConfig = supported.into();
    let device_channels = config.channels as usize;
    let device_rate = config.sample_rate;
    let description = format!(
        "\"{}\" at {device_rate} Hz, {device_channels} channels",
        device_name(&device)
    );

    let stats = Arc::new(PlayerStats::default());
    stats.margin_us.store(i64::MAX, Ordering::Relaxed);
    let rate_ratio = media.sample_rate as f64 / device_rate as f64;
    let shared = stats.clone();
    let mut playout = Playout::new(stream_channels, media.sample_rate, device_rate);
    let mut scratch: Vec<f32> = Vec::with_capacity(RESERVED_FRAMES * stream_channels);
    let mut model = ptp.as_ref().and_then(|p| p.clock());
    // The newest frame received as of the block before, to tell a stream
    // that is late from one that has stopped.
    let mut last_newest: Option<u32> = None;

    let stream = device.build_output_stream(
        config,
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
            if let Some(latest) = ptp.as_ref().and_then(|p| p.try_clock()) {
                model = latest;
            }
            // What the card needs before audio can be late: with a clock,
            // its delay to playing this block, the block, and the
            // resampler's reach ahead; without one, everything this block
            // reads must already be here.
            let block = (frames as f64 * rate_ratio).ceil() as u32;
            let card = match model {
                Some(_) => {
                    let delay = (ahead as f64 * media.sample_rate as f64 / 1e9).ceil() as u32;
                    delay + block + (TAPS / 2) as u32
                }
                None => block + TAPS as u32,
            };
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
            let offset = link_offset.frames();
            let target = match model {
                Some(model) => {
                    let (frame, fraction) = media.position(model.ptp_ns(play_local));
                    (media.timestamp(frame).wrapping_sub(offset), fraction)
                }
                None => match receiver.head() {
                    Some(head) => (head.wrapping_sub(offset), 0.0),
                    None => {
                        data.fill(0.0);
                        return;
                    }
                },
            };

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
        },
        |error| eprintln!("audio device: {error}"),
        None,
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
    if supported.sample_format() != SampleFormat::F32 {
        return Err(format!(
            "input device uses {} samples; only 32-bit float devices are supported so far",
            supported.sample_format()
        )
        .into());
    }
    let config: cpal::StreamConfig = supported.into();
    let device_channels = config.channels as usize;
    let device_rate = config.sample_rate;
    let description = format!(
        "\"{}\" at {device_rate} Hz, {device_channels} channels",
        device_name(&device)
    );

    // Two seconds of audio: far more than any capture delay.
    let (mut writer, buffer) =
        capture::buffer(stream_channels, device_rate, device_rate as usize * 2);
    let mut scratch: Vec<f32> = Vec::with_capacity(RESERVED_FRAMES * stream_channels);

    let stream = device.build_input_stream(
        config,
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
        |error| eprintln!("audio device: {error}"),
        None,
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
}
