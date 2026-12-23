// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a ring takes when only some of its stream's channels are kept, and
//! what is refused when the program's limit is reached. The count is the
//! whole program's, so these take turns, in a test program of their own.

use std::io::ErrorKind;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyway_stream::proto::pcm::Encoding;
use anyway_stream::receiver::{Receiver, ReceiverConfig};
use anyway_stream::ring::{buffer_bytes, ring_of, set_buffer_limit, ChannelSet};

const FRAMES: usize = 65_536;
/// What the marks take, a `u64` a frame, and one channel, an `f32` a frame.
const MARKS: usize = FRAMES * 8;
const CHANNEL: usize = FRAMES * 4;

/// The turn, with no limit set, and none left behind.
struct Turn(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for Turn {
    fn drop(&mut self) {
        set_buffer_limit(usize::MAX);
    }
}

fn turn() -> Turn {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = Turn(TURN.lock().unwrap_or_else(PoisonError::into_inner));
    assert_eq!(buffer_bytes(), 0, "each test gives back all it took");
    turn
}

fn channels(list: &[u16]) -> ChannelSet {
    ChannelSet::of(list.iter().copied())
}

#[test]
fn a_stream_of_64_channels_takes_what_its_used_ones_do() {
    let _turn = turn();
    let (writer, reader) = ring_of(64, FRAMES, channels(&[9])).unwrap();
    assert_eq!(buffer_bytes(), MARKS + CHANNEL);
    let asked = writer.channels();
    asked.set(channels(&[9, 10, 63])).unwrap();
    assert_eq!(buffer_bytes(), MARKS + 3 * CHANNEL);
    // Given back at once, with a reader there.
    asked.set(channels(&[9])).unwrap();
    assert_eq!(buffer_bytes(), MARKS + CHANNEL);
    assert_eq!(asked.bytes(), MARKS + CHANNEL);
    asked.set(channels(&[9, 1, 2])).unwrap();
    assert_eq!(buffer_bytes(), MARKS + 3 * CHANNEL);
    asked.set(ChannelSet::ALL).unwrap();
    assert_eq!(buffer_bytes(), MARKS + 64 * CHANNEL);
    drop((writer, asked));
    assert_eq!(
        buffer_bytes(),
        MARKS + 64 * CHANNEL,
        "a reader has it still"
    );
    drop(reader);
    assert_eq!(buffer_bytes(), 0);
}

#[test]
fn past_the_limit_a_channel_is_refused_and_nothing_changes() {
    let _turn = turn();
    set_buffer_limit(MARKS + 3 * CHANNEL);
    let (mut writer, mut reader) = ring_of(8, FRAMES, channels(&[0, 1])).unwrap();
    let asked = writer.channels();
    // Two more are asked for, and there is room for one: neither is added,
    // the one that was to go stays, and what was taken for them is back.
    let error = asked.set(channels(&[1, 2, 3, 4])).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::OutOfMemory);
    let said = error.to_string();
    for number in [CHANNEL, MARKS + 3 * CHANNEL] {
        assert!(said.contains(&number.to_string()), "{said}");
    }
    assert_eq!(asked.held(), channels(&[0, 1]));
    assert_eq!(buffer_bytes(), MARKS + 2 * CHANNEL);
    writer.put(0, &[0.5; 8]);
    let mut out = [9.0; 8];
    reader.read(0, &mut out);
    assert_eq!(out, [0.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    // With one to go, its memory does for one of them.
    asked.set(channels(&[1, 2, 3])).unwrap();
    assert_eq!(buffer_bytes(), MARKS + 3 * CHANNEL);
    // A limit set below what is held takes nothing away, and refuses more.
    set_buffer_limit(0);
    asked.set(channels(&[4, 5, 6])).unwrap();
    assert!(asked.set(channels(&[4, 5, 6, 7])).is_err());
}

#[test]
fn past_the_limit_a_stream_is_refused_and_gives_back_all() {
    let _turn = turn();
    set_buffer_limit(MARKS + CHANNEL);
    let mut config = ReceiverConfig::new(97, Encoding::L24, 2, 48_000, FRAMES);
    let error = Receiver::try_new(config).err().expect("both do not fit");
    assert_eq!(error.kind(), ErrorKind::OutOfMemory);
    assert_eq!(buffer_bytes(), 0);
    config.used = channels(&[1]);
    let receiver = Receiver::try_new(config).expect("one does");
    assert_eq!(buffer_bytes(), MARKS + CHANNEL);
    assert_eq!(receiver.channels().held(), channels(&[1]));
}

#[test]
fn channels_a_stream_does_not_have_are_passed_over() {
    let _turn = turn();
    let used = channels(&[1, 2, 200]);
    let (writer, _reader) = ring_of(2, FRAMES, used).unwrap();
    assert_eq!(writer.channels().held(), channels(&[1]));
    assert_eq!(buffer_bytes(), MARKS + CHANNEL);
    // The stream comes back wider: the same set holds what it now has.
    let (wider, _reader) = ring_of(4, FRAMES, used).unwrap();
    assert_eq!(wider.channels().held(), channels(&[1, 2]));
}
