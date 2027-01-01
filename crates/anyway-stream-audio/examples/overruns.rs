// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! How often a sound card overruns (input) or underruns (output) as this
//! crate opens it, and at what block size.
//!
//! ```sh
//! cargo run --release -p anyway-stream-audio --example overruns -- \
//!     <in|out> <device id or part of its name> [seconds]
//! ```
//!
//! Each five seconds it prints the passing errors the device reported so
//! far (cpal reports each overrun or underrun as one) and the block the
//! card runs at, which grows after three within ten seconds; an input also
//! prints the line its report gives when it does. The input's audio is read by nobody; the output plays
//! silence.

use std::time::{Duration, Instant};

use anyway_stream_audio::{Input, Output};

/// What a device is: its description, and how to read its passing errors and its block.
type Device<'a> = (
    String,
    Box<dyn Fn() -> u64 + 'a>,
    Box<dyn Fn() -> Option<u32> + 'a>,
);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(direction), Some(device)) = (args.first(), args.get(1)) else {
        return Err("usage: overruns <in|out> <device> [seconds]".into());
    };
    let seconds: u64 = args.get(2).map_or(Ok(30), |s| s.parse())?;
    let (input, output);
    let (description, passing, block): Device = if direction == "in" {
        // Only what is not an overrun is printed as it comes: a block grown, a failure.
        input = Input::open_reporting(Some(device), |error| {
            if error.block_grown().is_some() || error.is_fatal() {
                println!("  reported: {error}");
            }
        })?;
        (
            input.description.clone(),
            Box::new(|| input.passing_errors()),
            Box::new(|| input.block_frames()),
        )
    } else {
        output = Output::open(Some(device))?;
        (
            output.description.clone(),
            Box::new(|| output.passing_errors()),
            Box::new(|| output.block_frames()),
        )
    };
    println!("{direction} {description}: {seconds} s");
    let start = Instant::now();
    let mut before = 0;
    while start.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_secs(5));
        let now = passing();
        let block = block().map_or("the system's".into(), |frames| frames.to_string());
        println!(
            "{:>4.0} s: {now} passing errors ({} in these 5 s), blocks of {block} frames",
            start.elapsed().as_secs_f64(),
            now - before,
        );
        before = now;
    }
    Ok(())
}
