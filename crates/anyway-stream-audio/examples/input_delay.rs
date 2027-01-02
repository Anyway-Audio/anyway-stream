// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Whether an input's audio is there in time when it is sent at the delay the input says
//! (`Input::capture_delay_ms`): how much there was to spare, packet by packet, and how many
//! packets had none. It sends nothing and keeps no audio.
//!
//! ```sh
//! cargo run --release -p anyway-stream-audio --example input_delay -- <device id> [seconds] [delay ms]
//! ```

use std::time::Duration;

use anyway_stream::capture::CaptureSource;
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::net::local_now_ns;
use anyway_stream::send_session::PacketSource;
use anyway_stream_audio::Input;

const RATE: u32 = 48_000;
const PACKET: i64 = 48;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let device = args.next().ok_or("which input? (see `anyway devices`)")?;
    let seconds: i64 = args.next().map_or(Ok(30), |s| s.parse())?;
    let input = Input::open_short(Some(&device), |e| eprintln!("{e}"))?;
    let delay = args
        .next()
        .map_or(Ok(input.capture_delay_ms()), |s| s.parse())?;
    let mut source =
        CaptureSource::new(input.reader(), input.channels(), input.rate(), &[0], delay)?;
    let model = ClockModel::fixed(0, 0);
    let media = MediaClock {
        sample_rate: RATE,
        offset: 0,
    };
    // The card settles, and its thread is made real-time.
    std::thread::sleep(Duration::from_secs(5));
    let first = (local_now_ns() / 1_000_000 + 1) * PACKET;
    let mut samples = [0f32; PACKET as usize];
    let (mut spare, mut late) = (Vec::new(), 0u64);
    for n in 0..seconds * 1000 {
        let frame = first + n * PACKET;
        // It leaves when its last frame is due.
        let due = (frame + PACKET) / PACKET * 1_000_000;
        let wait = due - local_now_ns();
        if wait > 0 {
            std::thread::sleep(Duration::from_nanos(wait as u64));
        }
        // Read later than it is due there is more to spare than a sender has: not counted.
        let on_time = local_now_ns() - due < 300_000;
        source.fill(frame, &model, &media, &mut samples);
        match source.take_margin_ms() {
            Some(ms) if on_time && n > 1000 => spare.push(ms),
            _ => late += 1,
        }
    }
    spare.sort_by(f64::total_cmp);
    let short = spare.iter().filter(|ms| **ms < 0.0).count();
    let at = |share: f64| spare[((spare.len() - 1) as f64 * share) as usize];
    if spare.is_empty() {
        return Err("no packet was read in time".into());
    }
    println!(
        "{}\n{delay} ms: {} packets read in time ({late} not counted), {short} without their audio; \
         to spare: least {:.2} ms, 0.1 % {:.2}, middle {:.2}; {:?}",
        input.description,
        spare.len(),
        at(0.0),
        at(0.001),
        at(0.5),
        input.priority(),
    );
    // One that did not keep up is opened again, as a program would.
    if let Some(why) = input.failed() {
        drop(input);
        let again = Input::open_short(Some(&device), |_| {})?;
        println!(
            "given up: {why}\nopened again: {} ms",
            again.capture_delay_ms()
        );
    }
    Ok(())
}
