// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A sound card's block is stamped by the thread that takes it, and that
//! thread may be held off just before it does: what a send makes of a stamp
//! that is late, in the sound itself.

use std::f64::consts::TAU;

use anyway_stream::capture::{self, CaptureSource};
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::send_session::PacketSource;

/// What is sent of a card's 1 kHz tone at 0.5 of full scale.
struct Sent {
    /// Steps between two samples that no such tone has.
    broken: usize,
    late: u64,
    steps: u64,
    /// The tightest margin, in ms: below 0 a packet had no audio.
    margin: f64,
}

/// A card of `rate`, `ppm` fast, in blocks of `sizes` frames in turn, each stamped `late_ms(block)`
/// late; `lost(block)` frames are lost before the block. Sent for `seconds`.
fn sent(
    rate: u32,
    ppm: f64,
    sizes: &[usize],
    seconds: f64,
    late_ms: impl Fn(usize) -> f64,
    lost: impl Fn(usize) -> usize,
) -> Sent {
    sent_after(60.0, rate, ppm, sizes, seconds, late_ms, lost)
}

/// The same, `delay_ms` after the capture.
fn sent_after(
    delay_ms: f64,
    rate: u32,
    ppm: f64,
    sizes: &[usize],
    seconds: f64,
    late_ms: impl Fn(usize) -> f64,
    lost: impl Fn(usize) -> usize,
) -> Sent {
    let (mut writer, reader) = capture::buffer(1, rate, 2 * rate as usize);
    let mut source = CaptureSource::new(reader.clone(), 1, rate, &[0], delay_ms).unwrap();
    let (model, media) = (
        ClockModel::fixed(0, 0),
        MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
    );
    let true_rate = f64::from(rate) * (1.0 + ppm * 1e-6);
    let (mut frame, mut block, mut packet) = (0usize, 0usize, 0i64);
    let (mut last, mut broken, mut margin) = (0f32, 0, f64::MAX);
    let mut out = [0f32; 48];
    while (packet as f64) < seconds * 1_000.0 {
        let frames = sizes[block % sizes.len()];
        frame += lost(block);
        let tone = |f: usize| (0.5 * (TAU * 1_000.0 * f as f64 / true_rate).sin()) as f32;
        let samples: Vec<f32> = (frame..frame + frames).map(tone).collect();
        let first = frame as f64 / true_rate * 1e9;
        writer.write(&samples, (first + late_ms(block) * 1e6) as i64);
        frame += frames;
        block += 1;
        // The packets that go before the next block is there.
        let next = (frame + sizes[block % sizes.len()]) as f64 / true_rate * 1_000.0;
        while (packet as f64) < next {
            source.fill(packet * 48, &model, &media, &mut out);
            if packet > 500 {
                margin = margin.min(source.take_margin_ms().unwrap());
            } else {
                source.take_margin_ms();
            }
            for sample in out {
                broken += usize::from(packet > 500 && (sample - last).abs() > 0.08);
                last = sample;
            }
            packet += 1;
        }
    }
    let counts = reader.stamp_counts();
    Sent {
        broken,
        late: counts.late,
        steps: counts.steps,
        margin,
    }
}

const NONE: fn(usize) -> usize = |_| 0;

#[test]
fn one_late_stamp_is_not_heard() {
    for late in [1.0, 2.3, 1.9, 3.0, 6.0, 40.0, 400.0] {
        let s = sent(
            48_000,
            0.0,
            &[480],
            3.0,
            |b| if b == 200 { late } else { 0.0 },
            NONE,
        );
        assert_eq!((s.broken, s.steps), (0, 0), "{late} ms late");
        assert!(s.margin > 0.0);
        assert_eq!(s.late, u64::from(late > 1.0), "{late} ms late");
    }
}

/// Runs of late blocks, a late one before an early one, blocks of changing size.
#[test]
fn late_stamps_in_a_row_are_not_heard_at_any_rate_or_block() {
    let runs: [&[f64]; 5] = [
        &[3.0, 7.0, 4.5],
        &[2.5, 0.0, 9.0, 0.0, 2.5],
        &[4.0, -1.5],
        &[5.0, 5.0, 5.0],
        &[2.1, 12.0, 8.0, 5.5, 3.4, 9.9, 6.2],
    ];
    for rate in [44_100, 96_000, 192_000] {
        let ms = rate as usize / 1_000;
        for sizes in [vec![10 * ms], vec![ms, 21 * ms, 5 * ms + 3], vec![512, 511]] {
            for run in runs {
                let late = |b: usize| run.get((b + 25) % 41).copied().unwrap_or(0.0);
                let s = sent(rate, 0.0, &sizes, 1.2, late, NONE);
                let what = format!("{rate} Hz, blocks {sizes:?}, late {run:?}");
                assert_eq!((s.broken, s.steps), (0, 0), "{what}");
                assert!(s.late > 0, "{what}");
            }
        }
    }
}

/// Frames the card lost, or gave twice, are a real step: followed, once.
#[test]
fn frames_the_card_lost_are_followed() {
    let s = sent(
        48_000,
        0.0,
        &[480],
        3.0,
        |_| 0.0,
        |b| {
            if b == 200 {
                1_067
            } else {
                0
            }
        },
    );
    assert_eq!((s.steps, s.late), (1, 0));
    assert!(s.margin > 0.0, "{}", s.margin);
    assert!((1..=4).contains(&s.broken), "{}", s.broken);
}

/// At the delay a send has unless told otherwise too.
#[test]
fn late_stamps_are_not_heard_at_the_default_delay() {
    for late in [2.3, 6.0, 12.0] {
        let now_and_then = |b| if b % 40 == 30 { late } else { 0.0 };
        let delay = capture::DEFAULT_CAPTURE_DELAY_MS;
        let s = sent_after(delay, 48_000, 0.0, &[480], 3.0, now_and_then, NONE);
        assert_eq!((s.broken, s.steps), (0, 0), "{late} ms late");
        assert!(s.margin > 0.0, "{late} ms late: {}", s.margin);
    }
}
