// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream::phc_tools::nmea`: what a GNSS receiver's serial line, or
//! a gpsd host, gives `anyway phc gnss`. The bytes go through
//! `LineReader` as a serial read would give them (in two parts, split
//! where the first byte says), each line to `parse` and to
//! `gpsd_leap_seconds`; and the whole input, as text, to `parse` with a
//! checksum made right, so the field readers are reached. None may panic,
//! and a time read lies in the years the two-digit year allows.

#![no_main]

use anyway_stream::phc_tools::nmea::{self, LineReader, NmeaTime};
use libfuzzer_sys::fuzz_target;

fn check(time: &NmeaTime) {
    // Years 0 to 9999 (ZDA's four digits), a day more for a leap second.
    assert!((-62_167_219_200..=253_402_300_800).contains(&time.unix_seconds));
}

fuzz_target!(|data: &[u8]| {
    let Some((&cut, bytes)) = data.split_first() else {
        return;
    };
    let cut = usize::from(cut).min(bytes.len());
    let mut reader = LineReader::default();
    let mut line = |text: &str| {
        assert!(text.len() <= LineReader::MAX);
        if let Ok(time) = nmea::parse(text) {
            check(&time);
        }
        let _ = nmea::gpsd_leap_seconds(text);
    };
    reader.push(&bytes[..cut], &mut line);
    reader.push(&bytes[cut..], &mut line);
    reader.push(b"\n", &mut line);

    // The same text as one sentence's body, its checksum computed.
    if let Ok(body) = std::str::from_utf8(bytes) {
        if !body.contains(['*', '\n']) {
            let sentence = format!("${body}*{:02X}", nmea::checksum(body.as_bytes()));
            if let Ok(time) = nmea::parse(&sentence) {
                check(&time);
            }
        }
    }
});
