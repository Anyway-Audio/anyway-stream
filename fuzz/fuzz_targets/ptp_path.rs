// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The list of clocks an Announce has come through (IEEE 1588-2019 16.2), as
//! a computer reads it that gives one network's time to another. What is read
//! is compared with a second reader, written plainly from the standard's
//! layout; a list written into an Announce is read back the same.

#![no_main]

use anyway_stream::leading_port::path_for_test;
use anyway_stream::proto::ptp::ClockIdentity;
use libfuzzer_sys::fuzz_target;

/// The lists of all PATH_TRACE TLVs up to messageLength, and whether all was
/// whole.
fn plain(message: &[u8]) -> (Vec<ClockIdentity>, bool) {
    let mut clocks = Vec::new();
    if message.is_empty() || message[0] & 0x0f != 0x0b {
        return (clocks, true);
    }
    if message.len() < 4 {
        return (clocks, false);
    }
    let stated = usize::from(message[2]) * 256 + usize::from(message[3]);
    let end = stated.min(message.len());
    let mut at = 64;
    if end < at {
        return (clocks, false);
    }
    while end - at >= 4 {
        let word = |at: usize| usize::from(message[at]) * 256 + usize::from(message[at + 1]);
        let (kind, length) = (word(at), word(at + 2));
        at += 4;
        if end - at < length {
            return (clocks, false);
        }
        if kind == 8 {
            for n in 0..length / 8 {
                let from = at + 8 * n;
                clocks.push(ClockIdentity(message[from..from + 8].try_into().unwrap()));
            }
            if length % 8 != 0 {
                return (clocks, false);
            }
        }
        at += length;
    }
    (clocks, true)
}

fuzz_target!(|data: &[u8]| {
    // The first eight octets are the clock asked about, the rest the message.
    let Some((clock, message)) = data.split_first_chunk::<8>() else {
        return;
    };
    let clock = ClockIdentity(*clock);
    let (clocks, whole) = plain(message);
    let (read, passed, _) = path_for_test(message, clock, &[]);
    assert_eq!(passed, clocks.contains(&clock));
    let kept = (whole && clocks.len() <= 32).then_some(clocks);
    assert_eq!(read, kept);

    let mut bare = message.to_vec();
    bare.resize(64, 0);
    bare[0] = 0x0b;
    let path = kept.unwrap_or_default();
    let (_, _, listed) = path_for_test(&bare, clock, &path);
    let (again, passed, _) = path_for_test(&listed.expect("an Announce alone"), clock, &[]);
    assert_eq!(again.as_deref(), Some(&path[..]));
    assert_eq!(passed, path.contains(&clock));
});
