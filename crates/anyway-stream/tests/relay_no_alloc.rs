// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A relay fills a send's packets on its real-time thread: it neither
//! allocates nor frees there, while its routes are changed from another
//! thread too, and whatever its sources do.
//!
//! No sockets and no clock: the received streams are rings written by hand
//! (the `test-hooks` feature).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyway_stream::anchor::AnchorWriter;
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::relay::{relay, Tap};
use anyway_stream::ring::ring;
use anyway_stream::send_session::PacketSource;

mod common;
use common::counted;

#[global_allocator]
static ALLOCATOR: common::Counting = common::Counting;

#[test]
fn relaying_allocates_and_frees_nothing_while_the_routes_change() {
    // The count sees what it should.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (1, 1)
    );
    const PACKET: usize = 48;
    let (mut source, control) = relay(4, 96).unwrap();
    let model = ClockModel::fixed(0, 0);
    let media = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    // Each change brings streams nobody else holds, so that the taps
    // changed from are the last to hold theirs: whoever lets go of them
    // frees a ring.
    let changing = std::thread::spawn(move || {
        let mut changes = 0u64;
        while !stopping.load(Ordering::Relaxed) {
            let mut writers = Vec::new();
            let taps = (0..4u16)
                .map(|n| {
                    let (mut writer, reader) = ring(2, 4_096);
                    writer.put(4_800, &[0.5; PACKET * 2 * 8]);
                    writers.push(writer);
                    let anchor = AnchorWriter::new(0);
                    let tap = Tap::of_ring_for_test(reader, anchor.reader(), n % 2);
                    (!(changes + u64::from(n)).is_multiple_of(5)).then_some(tap)
                })
                .collect();
            control.set(taps).unwrap();
            control.leave_out_holes(changes.is_multiple_of(2));
            // Something new: until then a new tap is silent.
            for mut writer in writers {
                writer.put(4_800 + 8 * PACKET as u32, &[0.5; PACKET * 2]);
            }
            changes += 1;
            std::thread::yield_now();
        }
        (control, changes)
    });
    let mut out = [0.0f32; PACKET * 4];
    let (mut packets, mut left_out) = (0u64, 0u64);
    let (allocations, frees) = counted(|| {
        let began = std::time::Instant::now();
        while began.elapsed() < std::time::Duration::from_millis(500) {
            for n in 0..64i64 {
                source.fill(4_800 + n * PACKET as i64, &model, &media, &mut out);
                left_out += u64::from(source.left_out());
                packets += 1;
            }
        }
    });
    stop.store(true, Ordering::Relaxed);
    let (control, changes) = changing.join().unwrap();
    let counts = control.counts();
    eprintln!("{packets} packets, {changes} changes: {allocations} allocations, {frees} frees");
    assert!(changes > 100, "{changes}");
    assert!((1..packets).contains(&left_out), "{left_out}");
    assert!(counts
        .iter()
        .all(|c| c.audio > 0 && c.late + c.not_held > 0));
    assert_eq!((allocations, frees), (0, 0));
}
