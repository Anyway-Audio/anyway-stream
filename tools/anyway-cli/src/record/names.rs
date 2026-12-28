// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The names of tracks, and how times and amounts are said.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

/// The longest a stream's name may be in a file's, in octets: a file's name
/// may have 255, and a number and an ending follow.
const LONGEST: usize = 120;

/// Names Windows keeps for devices, with any ending.
const KEPT: [&str; 4] = ["con", "prn", "aux", "nul"];

/// `name`, which anybody on the network chose, as a part of a file's name:
/// letters, digits and a few signs stay, all else becomes `_`.
pub(super) fn file_part(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        let c = if c.is_alphanumeric() || " -_.()+&,".contains(c) {
            c
        } else {
            '_'
        };
        if out.len() + c.len_utf8() > LONGEST {
            break;
        }
        // Not hidden, and not taken for an option.
        out.push(if out.is_empty() && "-.".contains(c) {
            '_'
        } else {
            c
        });
    }
    out.truncate(out.trim_end_matches([' ', '.']).len());
    let base = out.split('.').next().unwrap_or("").to_lowercase();
    let port = |of: &str| {
        base.strip_prefix(of)
            .is_some_and(|n| n.chars().count() == 1 && !n.starts_with(' '))
    };
    if out.is_empty() || KEPT.contains(&base.as_str()) || port("com") || port("lpt") {
        out.insert(0, '_');
    }
    out
}

/// A name for each stream's files, each its own also where the disk does
/// not tell capitals from small letters.
pub(super) fn stream_names(names: &[&str]) -> Vec<String> {
    let mut taken = HashSet::new();
    names
        .iter()
        .map(|name| {
            let part = file_part(name);
            let mut one = part.clone();
            let mut n = 2;
            while !taken.insert(one.to_lowercase()) {
                one = format!("{part} ({n})");
                n += 1;
            }
            one
        })
        .collect()
}

/// The files of a stream: one per channel, or one for all.
pub(super) fn track_files(stream: &str, channels: u16, one_file: bool) -> Vec<String> {
    if one_file {
        return vec![format!("{stream}.wav")];
    }
    let digits = channels.to_string().len().max(2);
    (1..=channels)
        .map(|n| format!("{stream} ch{n:0digits$}.wav"))
        .collect()
}

/// `frames` as h:mm:ss.mmm.
pub(super) fn at_text(frames: u64, rate: u32) -> String {
    let rate = u64::from(rate.max(1));
    let (s, ms) = (frames / rate, frames % rate * 1000 / rate);
    format!("{}:{:02}:{:02}.{ms:03}", s / 3600, s / 60 % 60, s % 60)
}

/// A length, in the unit that suits it.
pub(super) fn long_text(frames: u64, rate: u32) -> String {
    let seconds = frames as f64 / f64::from(rate.max(1));
    match seconds {
        s if s < 1.0 => format!("{:.1} ms", s * 1e3),
        s if s < 120.0 => format!("{s:.1} s"),
        s => minutes_text(s),
    }
}

/// Seconds as minutes, or hours and minutes.
pub(super) fn minutes_text(seconds: f64) -> String {
    let minutes = (seconds / 60.0) as u64;
    match minutes {
        0..=119 => format!("{minutes} min"),
        _ => format!("{} h {} min", minutes / 60, minutes % 60),
    }
}

pub(super) fn size_text(octets: u64) -> String {
    match octets as f64 {
        o if o < 1e9 => format!("{:.0} MB", o / 1e6),
        o => format!("{:.1} GB", o / 1e9),
    }
}

/// The time of day in UTC, by this computer's clock.
pub(super) fn utc_text(now: SystemTime) -> String {
    let s = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, s) = ((s / 86_400) as i64, s % 86_400);
    // Days to a date of the Gregorian calendar, years beginning in March.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}
