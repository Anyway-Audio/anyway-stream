// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! How much reading a hostile message sets aside, counted by an
//! allocator that keeps per-thread totals. This file has the one test so
//! nothing else runs on its thread while it counts.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use paradiso_dns::{wire, Message};

struct Counting;

thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LIVE.try_with(|live| {
            live.set(live.get() + layout.size());
            let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
            let _ = COUNT.try_with(|count| count.set(count.get() + 1));
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = LIVE.try_with(|live| live.set(live.get().saturating_sub(layout.size())));
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Peak bytes held and allocations made while `f` runs.
fn measure<T>(f: impl FnOnce() -> T) -> (usize, usize) {
    let base = LIVE.with(Cell::get);
    PEAK.with(|peak| peak.set(base));
    COUNT.with(|count| count.set(0));
    let result = f();
    let peak = PEAK.with(Cell::get) - base;
    let count = COUNT.with(Cell::get);
    drop(result);
    (peak, count)
}

fn header(questions: u16, answers: u16) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0x84, 0];
    bytes.extend_from_slice(&questions.to_be_bytes());
    bytes.extend_from_slice(&answers.to_be_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes
}

/// One name of 127 one-byte labels, then as many questions as fit in
/// `length` bytes, each a pointer to it with a type and class.
fn many_questions(length: usize) -> Vec<u8> {
    let count = (length - 12 - 255 - 4) / 6 + 1;
    let mut bytes = header(count as u16, 0);
    for _ in 0..127 {
        bytes.extend_from_slice(&[1, b'x']);
    }
    bytes.extend_from_slice(&[0, 0, 1, 0, 1]);
    while bytes.len() + 6 <= length {
        bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
    }
    bytes
}

/// The same long name, then PTR records whose owner and data are both
/// pointers to it.
fn many_pointers(length: usize) -> Vec<u8> {
    let count = (length - 12 - 255 - 4) / 14 + 1;
    let mut bytes = header(1, count as u16 - 1);
    for _ in 0..127 {
        bytes.extend_from_slice(&[1, b'x']);
    }
    bytes.extend_from_slice(&[0, 0, 12, 0, 1]);
    while bytes.len() + 14 <= length {
        bytes.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1, 0, 0, 0, 120, 0, 2, 0xc0, 12]);
    }
    bytes
}

/// A name of four labels of 63, 63, 63 and 61 bytes (255 in all, but
/// only 4 labels against the allowance), then as many PTR records as
/// the entry limit lets fit, owner and data both pointers to it.
fn long_names(length: usize) -> Vec<u8> {
    let mut name = Vec::new();
    for size in [63, 63, 63, 61] {
        name.push(size as u8);
        name.extend(std::iter::repeat_n(b'x', size));
    }
    name.push(0);
    let room = (length - 12 - name.len() - 4) / 14;
    let records = room.min(paradiso_dns::MAX_ENTRIES - 1);
    let mut bytes = header(1, records as u16);
    bytes.extend_from_slice(&name);
    bytes.extend_from_slice(&[0, 12, 0, 1]);
    for _ in 0..records {
        bytes.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1, 0, 0, 0, 120, 0, 2, 0xc0, 12]);
    }
    bytes.resize(length, 0);
    bytes
}

/// `bytes` with the count at `at` cut so the message claims no more
/// entries than the limit, the length kept and the bytes past the last
/// entry left unread: the most a message may claim.
fn capped(mut bytes: Vec<u8>, at: usize) -> Vec<u8> {
    let limit = paradiso_dns::MAX_ENTRIES as u16 - (at != 4) as u16;
    let count = u16::from_be_bytes([bytes[at], bytes[at + 1]]).min(limit);
    bytes[at..at + 2].copy_from_slice(&count.to_be_bytes());
    bytes
}

#[test]
fn reading_sets_aside_a_bounded_multiple_of_the_input() {
    let mut report = Vec::new();
    for length in [9000, 65_535] {
        for (shape, bytes) in [
            ("questions", many_questions(length)),
            ("questions, capped", capped(many_questions(length), 4)),
            ("pointers", many_pointers(length)),
            ("pointers, capped", capped(many_pointers(length), 6)),
            ("long names", long_names(length)),
        ] {
            let (peak, count) = measure(|| Message::parse(&bytes));
            let (old_peak, old_count) = measure(|| wire::Message::parse(&bytes));
            let outcome = match Message::parse(&bytes) {
                Ok(message) => format!("read, {} records", message.answers.len()),
                Err(error) => format!("{error:?}"),
            };
            report.push(format!(
                "{shape}, {} B ({outcome}): {peak} B peak ({:.1} per byte), {count} allocations; \
                 wire {old_peak} B ({:.1} per byte), {old_count} allocations",
                bytes.len(),
                peak as f64 / bytes.len() as f64,
                old_peak as f64 / bytes.len() as f64,
            ));
            assert!(peak <= MAX_PEAK_PER_BYTE * bytes.len(), "{report:#?}");
            assert!(old_peak <= MAX_PEAK_PER_BYTE * bytes.len(), "{report:#?}");
            assert!(count <= MAX_ALLOCATIONS, "{report:#?}");
        }
    }
    // Longer than any DNS message can be: refused unread.
    let long = many_questions(65_535).repeat(4);
    let (peak, count) = measure(|| assert!(Message::parse(&long).is_err()));
    assert_eq!((peak, count), (0, 0));
    println!("{report:#?}");
}

/// Peak bytes set aside per byte read, at most. Before the limits, the
/// "questions" shape at 9000 bytes measured 523.
const MAX_PEAK_PER_BYTE: usize = 64;
/// Allocations per message, at most: two names and one buffer of data
/// per entry, for at most MAX_ENTRIES entries, and the section lists.
const MAX_ALLOCATIONS: usize = 2 * 1024 + 8;
