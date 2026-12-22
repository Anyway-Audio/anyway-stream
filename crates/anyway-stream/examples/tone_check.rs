// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Compares a recording of a sine tone with the tone, for
//! `scripts/wan-lab.sh`: `tone_check FILE.wav HZ`.
//!
//! Each sample of a sine follows from the two before it, so a frame that is
//! missing, repeated or changed shows wherever it is. Prints the seconds
//! recorded, the runs of silence, and the breaks that are not a silence's
//! edge, as `seconds=S silences=N breaks=N`, and where they are.

use std::fs::File;
use std::io::{BufReader, Read};

/// The tone is written in 24 bits: rounding alone moves the sum below by up
/// to 2 steps.
const OFF: f64 = 8.0;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (path, hertz) = (args.next().ok_or("a file")?, args.next().ok_or("a tone")?);
    let hertz: f64 = hertz.parse()?;
    let mut wav = BufReader::with_capacity(1 << 20, File::open(path)?);
    let mut head = Vec::new();
    while !head.ends_with(b"data") && head.len() < 4096 {
        let mut byte = [0];
        wav.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    wav.read_exact(&mut [0; 4])?;
    let at = head.windows(4).position(|w| w == b"fmt ").ok_or("no fmt")? + 8;
    let channels = u16::from_le_bytes([head[at + 2], head[at + 3]]) as usize;
    let rate = u32::from_le_bytes(head[at + 4..at + 8].try_into()?) as u64;
    let turn = 2.0 * (std::f64::consts::TAU * hertz / rate as f64).cos();

    let mut frame = vec![0u8; 3 * channels];
    let (mut before, mut last) = (0.0, 0.0);
    let (mut count, mut silences, mut breaks) = (0u64, 0u64, 0u64);
    // The silence under way began here; the last one ended there.
    let mut silent_from = None;
    let mut silent_to = 0u64;
    let mut pending: Option<u64> = None;
    let say = |at: u64| at as f64 / rate as f64;
    while wav.read_exact(&mut frame).is_ok() {
        let value = i32::from_le_bytes([0, frame[0], frame[1], frame[2]]) >> 8;
        if frame.chunks(3).any(|sample| sample != &frame[..3]) {
            return Err(format!("the channels differ at {:.3} s", say(count)).into());
        }
        let value = value as f64;
        // Two zeros in a row are no part of the tone.
        if count > 1 && value == 0.0 && last == 0.0 {
            if silent_from.is_none() {
                silent_from = Some(count);
                silences += 1;
                // A break just before it was its edge.
                pending = None;
            }
            silent_to = count;
        } else if let Some(from) = silent_from.take() {
            println!(
                "  silence of {:.1} ms at {:.1} s",
                (count - from) as f64 * 1e3 / rate as f64,
                say(from)
            );
        }
        if let Some(at) = pending.filter(|at| count > at + 3) {
            breaks += 1;
            println!("  break at {:.3} s", say(at));
            pending = None;
        }
        let off = count > 1 && (value - turn * last + before).abs() > OFF;
        let edge = silent_from.is_some() || (silences > 0 && count <= silent_to + 3);
        if off && !edge && pending.is_none() {
            pending = Some(count);
        }
        (before, last) = (last, value);
        count += 1;
    }
    println!(
        "seconds={:.1} silences={silences} breaks={breaks}",
        say(count)
    );
    Ok(())
}
