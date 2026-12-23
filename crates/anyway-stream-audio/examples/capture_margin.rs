// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! How soon a sound card hands over what it captures, at each block size
//! asked for: what a capture delay has to cover
//! (`capture::DEFAULT_CAPTURE_DELAY_MS`, 25 ms).
//!
//! ```sh
//! cargo run --release -p anyway-stream-audio --example capture_margin -- list
//! cargo run --release -p anyway-stream-audio --example capture_margin -- \
//!     <device id> [seconds a block] [blocks, in frames: 512,256,128]
//! ```
//!
//! It opens the input only to read it, and keeps no audio: each block's
//! samples are left where they are, and only its size and times are noted.
//! The device is named by its id, exactly, so that no other input is opened
//! by mistake.
//!
//! "Needed" is the age of a block's first frame when the block is handed
//! over: a packet that needs that frame cannot be sent sooner. A capture
//! delay is that at its worst, a packet's resampling reach (under 1 ms) and
//! something to spare.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// What one block told: its frames, when it was handed over, and how old
/// its first frame was then, ns.
type Block = (u32, i64, i64);

/// More blocks than an hour of 32 frames at 48 kHz gives, set aside before
/// the card runs.
const MOST_BLOCKS: usize = 6_000_000;

fn at(sorted: &[f64], share: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * share).round() as usize]
}

/// The line for one block size.
fn told(asked: u32, rate: u32, blocks: &[Block], errors: u64) -> String {
    // The first second is the device's start.
    let Some(&(_, began, _)) = blocks.first() else {
        return format!("asked {asked}: no block came, {errors} errors");
    };
    let steady: Vec<&Block> = blocks
        .iter()
        .filter(|b| b.1 - began >= 1_000_000_000)
        .collect();
    if steady.len() < 10 {
        return format!("asked {asked}: too few blocks ({})", steady.len());
    }
    let ms = |ns: i64| ns as f64 / 1e6;
    let mut needed: Vec<f64> = steady.iter().map(|b| ms(b.2)).collect();
    let mut apart: Vec<f64> = steady.windows(2).map(|w| ms(w[1].1 - w[0].1)).collect();
    needed.sort_by(f64::total_cmp);
    apart.sort_by(f64::total_cmp);
    let (least, most) = steady
        .iter()
        .fold((u32::MAX, 0), |(l, m), b| (l.min(b.0), m.max(b.0)));
    format!(
        "asked {asked} frames ({:.1} ms): blocks of {least} to {most}, {} in all, {errors} errors\n  \
         needed ms: p50 {:.2}, p99 {:.2}, p99.9 {:.2}, worst {:.2} (to spare at 25 ms: {:.2})\n  \
         blocks apart ms: p50 {:.2}, p99.9 {:.2}, worst {:.2}",
        f64::from(asked) * 1e3 / f64::from(rate),
        steady.len(),
        at(&needed, 0.5),
        at(&needed, 0.99),
        at(&needed, 0.999),
        at(&needed, 1.0),
        25.0 - at(&needed, 1.0),
        at(&apart, 0.5),
        at(&apart, 0.999),
        at(&apart, 1.0),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let host = cpal::default_host();
    let id_of = |d: &cpal::Device| d.id().map(|id| id.to_string()).unwrap_or_default();
    let Some(wanted) = args.first().filter(|a| *a != "list") else {
        for device in host.input_devices()? {
            println!("{}", id_of(&device));
        }
        return Ok(());
    };
    let seconds: u64 = args.get(1).map_or(Ok(60), |s| s.parse())?;
    let asked: Vec<u32> = args
        .get(2)
        .map_or("512,256,128", String::as_str)
        .split(',')
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let device = host
        .input_devices()?
        .find(|d| id_of(d) == *wanted)
        .ok_or("no input device has that id: see `list`")?;
    let supported = device.default_input_config()?;
    let (format, rate) = (supported.sample_format(), supported.sample_rate());
    println!(
        "{wanted}: {rate} Hz, {} channels, {format}, {:?}; {seconds} s a block size",
        supported.channels(),
        supported.buffer_size()
    );
    for frames in asked {
        let mut config: cpal::StreamConfig = supported.into();
        config.buffer_size = cpal::BufferSize::Fixed(frames);
        let channels = usize::from(config.channels);
        let kept = Arc::new(Mutex::new(Vec::<Block>::with_capacity(MOST_BLOCKS)));
        let errors = Arc::new(AtomicU64::new(0));
        let (keep, count) = (kept.clone(), errors.clone());
        let stream = device.build_input_stream_raw(
            config,
            format,
            move |data: &cpal::Data, info: &cpal::InputCallbackInfo| {
                let now = anyway_stream::net::local_now_ns();
                let times = info.timestamp();
                let age = times.callback.duration_since(times.capture).as_nanos() as i64;
                // Taken by nobody else while the stream runs; room set aside.
                if let Ok(mut kept) = keep.try_lock() {
                    if kept.len() < kept.capacity() {
                        kept.push(((data.len() / channels) as u32, now, age));
                    }
                }
            },
            move |_| {
                count.fetch_add(1, Ordering::Relaxed);
            },
            None,
        );
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                println!("asked {frames} frames: refused: {error}");
                continue;
            }
        };
        stream.play()?;
        std::thread::sleep(Duration::from_secs(seconds + 1));
        drop(stream);
        let blocks = kept.lock().map_err(|_| "the audio thread panicked")?;
        println!(
            "{}",
            told(frames, rate, &blocks, errors.load(Ordering::Relaxed))
        );
    }
    Ok(())
}
