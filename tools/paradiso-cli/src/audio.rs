//! Sound card input and output through the system's audio API.

use std::error::Error;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{InputCallbackInfo, OutputCallbackInfo, SampleFormat};
use paradiso::capture::{self, CaptureReader};
use paradiso::clock::MediaClock;
use paradiso::net::local_now_ns;
use paradiso::playout::Playout;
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

pub fn list_devices() -> Result<()> {
    let host = cpal::default_host();
    let default = host.default_output_device().map(|d| device_name(&d));
    for device in host.output_devices()? {
        let name = device_name(&device);
        let config = match device.default_output_config() {
            Ok(c) => format!("{} Hz, {} channels", c.sample_rate(), c.channels()),
            Err(_) => "unavailable".to_string(),
        };
        let mark = if Some(&name) == default.as_ref() {
            "  (default)"
        } else {
            ""
        };
        println!("output  \"{name}\"  {config}{mark}");
    }
    let default = host.default_input_device().map(|d| device_name(&d));
    for device in host.input_devices()? {
        let name = device_name(&device);
        let config = match device.default_input_config() {
            Ok(c) => format!("{} Hz, {} channels", c.sample_rate(), c.channels()),
            Err(_) => "unavailable".to_string(),
        };
        let mark = if Some(&name) == default.as_ref() {
            "  (default)"
        } else {
            ""
        };
        println!("input   \"{name}\"  {config}{mark}");
    }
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
/// cover the network, the card's own buffering and one block, and the
/// margin figure says whether it does. Without a PTP clock there is no
/// absolute time to hit, so each block ends `link_offset` behind the newest
/// packet.
pub fn start_playback(
    device_name_part: Option<&str>,
    mut receiver: RingReader,
    ptp: Option<Arc<PtpService>>,
    media: MediaClock,
    link_offset: u32,
    stream_channels: usize,
) -> Result<Player> {
    let host = cpal::default_host();
    let device = match device_name_part {
        Some(part) => {
            let part = part.to_lowercase();
            host.output_devices()?
                .find(|d| device_name(d).to_lowercase().contains(&part))
                .ok_or_else(|| format!("no output device named like \"{part}\""))?
        }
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
            let target = match model {
                Some(model) => {
                    let (frame, fraction) = media.position(model.ptp_ns(play_local));
                    (media.timestamp(frame).wrapping_sub(link_offset), fraction)
                }
                None => match receiver.head() {
                    Some(head) => {
                        // Everything this block reads must already be here.
                        let block = (frames as f64 * rate_ratio).ceil() as u32 + TAPS as u32;
                        (head.wrapping_sub(link_offset + block), 0.0)
                    }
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
                let margin = newest.wrapping_sub(needed) as i32 as i64;
                let margin_us = margin * 1_000_000 / media.sample_rate as i64;
                shared.margin_us.fetch_min(margin_us, Ordering::Relaxed);
            }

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
        Some(part) => {
            let part = part.to_lowercase();
            host.input_devices()?
                .find(|d| device_name(d).to_lowercase().contains(&part))
                .ok_or_else(|| format!("no input device named like \"{part}\""))?
        }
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
