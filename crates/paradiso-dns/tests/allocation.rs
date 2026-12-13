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

/// A name of `labels` labels of `size` bytes each (at most 255 bytes
/// in all).
fn long_name(labels: usize, size: usize) -> Vec<u8> {
    let mut name = Vec::new();
    for _ in 0..labels {
        name.push(size as u8);
        name.extend(std::iter::repeat_n(b'x', size));
    }
    name.push(0);
    assert!(name.len() <= 255);
    name
}

/// That name in a question, then as many PTR records as fit in
/// `length` and the entry limit, owner and data both pointers to it.
fn pointers_to(name: &[u8], length: usize) -> Vec<u8> {
    let room = (length - 12 - name.len() - 4) / 14;
    let records = room.min(paradiso_dns::MAX_ENTRIES - 1);
    let mut bytes = header(1, records as u16);
    bytes.extend_from_slice(name);
    bytes.extend_from_slice(&[0, 12, 0, 1]);
    for _ in 0..records {
        bytes.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1, 0, 0, 0, 120, 0, 2, 0xc0, 12]);
    }
    bytes.resize(length, 0);
    bytes
}

/// NSEC records each naming every type there is: 256 windows of 32
/// bytes, as many records as fit.
fn full_nsec(length: usize) -> Vec<u8> {
    let mut bitmap = Vec::new();
    for window in 0..=255u8 {
        bitmap.extend_from_slice(&[window, 32]);
        bitmap.extend_from_slice(&[0xff; 32]);
    }
    let record = 2 + 10 + 2 + bitmap.len();
    let records = (length - 12 - 6 - 4) / record;
    let mut bytes = header(1, records as u16);
    bytes.extend_from_slice(&[1, b'x', 0, 0, 47, 0, 1]);
    for _ in 0..records {
        bytes.extend_from_slice(&[0xc0, 12, 0, 47, 0, 1, 0, 0, 0, 120]);
        bytes.extend_from_slice(&((2 + bitmap.len()) as u16).to_be_bytes());
        bytes.extend_from_slice(&[0xc0, 12]);
        bytes.extend_from_slice(&bitmap);
    }
    bytes
}

/// Up to 1000 PTRs pointing at a name of four long labels, then as many
/// NSEC records naming every type as fit: the names and the data both
/// near their most.
fn nsec_and_pointers(length: usize) -> Vec<u8> {
    let name = long_name(4, 62);
    let mut bitmap = Vec::new();
    for window in 0..=255u8 {
        bitmap.extend_from_slice(&[window, 32]);
        bitmap.extend_from_slice(&[0xff; 32]);
    }
    let nsec = 14 + bitmap.len();
    let pointers = 1000.min((length - 12 - name.len() - 4) / 14 / 2);
    let records = (length - 12 - name.len() - 4 - pointers * 14) / nsec;
    let mut bytes = header(1, (pointers + records) as u16);
    bytes.extend_from_slice(&name);
    bytes.extend_from_slice(&[0, 12, 0, 1]);
    for _ in 0..pointers {
        bytes.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1, 0, 0, 0, 120, 0, 2, 0xc0, 12]);
    }
    for _ in 0..records {
        bytes.extend_from_slice(&[0xc0, 12, 0, 47, 0, 1, 0, 0, 0, 120]);
        bytes.extend_from_slice(&((2 + bitmap.len()) as u16).to_be_bytes());
        bytes.extend_from_slice(&[0xc0, 12]);
        bytes.extend_from_slice(&bitmap);
    }
    bytes
}

/// TXT records of one-byte strings that are not UTF-8, as many as fit:
/// for `wire`, a `String` of three bytes for each two read.
fn small_strings(length: usize) -> Vec<u8> {
    let records = 2;
    let strings = (length - 12 - 7 - 12 * records) / 2 / records;
    let mut bytes = header(1, records as u16);
    bytes.extend_from_slice(&[1, b'x', 0, 0, 16, 0, 1]);
    for _ in 0..records {
        bytes.extend_from_slice(&[0xc0, 12, 0, 16, 0, 1, 0, 0, 0, 120]);
        bytes.extend_from_slice(&((2 * strings) as u16).to_be_bytes());
        for _ in 0..strings {
            bytes.extend_from_slice(&[1, 0xff]);
        }
    }
    bytes
}

/// One record of unknown type holding all the bytes there are.
fn one_big_record(length: usize) -> Vec<u8> {
    let mut bytes = header(0, 1);
    let data = length - 12 - 11;
    bytes.extend_from_slice(&[0, 0xff, 0, 0, 1, 0, 0, 0, 0]);
    bytes.extend_from_slice(&(data as u16).to_be_bytes());
    bytes.resize(length, 7);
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

/// Five questions pointing at a name of 33 labels: small, but dense.
fn five_questions() -> Vec<u8> {
    let mut bytes = header(5, 0);
    bytes.extend_from_slice(&long_name(33, 1));
    bytes.extend_from_slice(&[0, 1, 0, 1]);
    for _ in 0..4 {
        bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
    }
    bytes
}

#[test]
fn reading_sets_aside_at_most_a_constant_plus_a_multiple_of_the_input() {
    let mut report = Vec::new();
    let mut shapes = vec![("five questions, 33 labels".to_string(), five_questions())];
    for length in [9000, 65_535] {
        shapes.extend([
            (format!("questions {length}"), many_questions(length)),
            (
                format!("questions, capped {length}"),
                capped(many_questions(length), 4),
            ),
            (format!("pointers {length}"), many_pointers(length)),
            (
                format!("pointers, capped {length}"),
                capped(many_pointers(length), 6),
            ),
            (
                format!("pointers to 127 labels {length}"),
                pointers_to(&long_name(127, 1), length),
            ),
            (
                format!("pointers to 16 labels {length}"),
                pointers_to(&long_name(16, 1), length),
            ),
            (
                format!("pointers to 4 long labels {length}"),
                pointers_to(&long_name(4, 62), length),
            ),
            (format!("full NSEC {length}"), full_nsec(length)),
            (format!("one big record {length}"), one_big_record(length)),
            (
                format!("TXT of one-byte strings {length}"),
                small_strings(length),
            ),
            (
                format!("NSEC and pointers {length}"),
                nsec_and_pointers(length),
            ),
        ]);
    }
    for (shape, bytes) in shapes {
        let (peak, count) = measure(|| Message::parse(&bytes));
        let (old_peak, old_count) = measure(|| wire::Message::parse(&bytes));
        let outcome = |read: bool| if read { "read" } else { "refused" };
        report.push(format!(
            "{shape}, {} B: root {} {peak} B peak, {count} allocations; wire {} {old_peak} B peak, {old_count} allocations",
            bytes.len(),
            outcome(Message::parse(&bytes).is_ok()),
            outcome(wire::Message::parse(&bytes).is_ok()),
        ));
        let bound = ROOT_BASE + ROOT_PER_BYTE * bytes.len();
        assert!(peak <= bound, "{report:#?}");
        assert!(
            old_peak <= bound.max(WIRE_BASE + bytes.len()),
            "{report:#?}"
        );
        assert!(count <= MAX_ALLOCATIONS, "{report:#?}");
        if bytes.len() >= 65_000 {
            assert!(peak.max(old_peak) <= 2_000_000, "{report:#?}");
        }
    }
    // Longer than any DNS message can be: refused unread.
    let long = many_questions(65_535).repeat(4);
    let (peak, count) = measure(|| assert!(Message::parse(&long).is_err()));
    assert_eq!((peak, count), (0, 0));
    println!("{report:#?}");
}

/// The bounds as `Message::parse` and the `wire` module state them. The
/// root reader: 2048 names of at most 255 bytes and 1024 records of 80
/// bytes, plus at most 16 bytes per input byte for data copied (an NSEC
/// type bitmap read into a list of types: two bytes a bit). `wire`: that
/// while the root reader reads, then at most 1.5 MB plus a byte per
/// input byte.
const ROOT_BASE: usize = 2048 * 255 + 1024 * 80;
const ROOT_PER_BYTE: usize = 16;
const WIRE_BASE: usize = 1_500_000;
/// Allocations per message for the root reader, at most: two names and
/// one buffer of data per entry, for at most MAX_ENTRIES entries, and
/// the section lists.
const MAX_ALLOCATIONS: usize = 2 * 1024 + 8;

/// A name of `labels` labels in a question, then `records` PTRs whose
/// owner and data both point at it.
fn records_pointing_at(labels: usize, size: usize, records: usize) -> Vec<u8> {
    let mut bytes = header(1, records as u16);
    bytes.extend_from_slice(&long_name(labels, size));
    bytes.extend_from_slice(&[0, 12, 0, 1]);
    for _ in 0..records {
        bytes.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1, 0, 0, 0, 120, 0, 2, 0xc0, 12]);
    }
    bytes
}

/// What `wire` counts against its cap for a label of `size` UTF-8 bytes.
fn label_cost(size: usize) -> usize {
    24 + size
}

/// TXT records of `strings` one-byte strings that are not UTF-8 (each
/// made into U+FFFD, three bytes), owned by a pointer to a name of 10
/// labels of 24 bytes, as many as fit in 64 KiB.
fn bad_text(strings: usize) -> Vec<u8> {
    let record = 12 + 2 * strings;
    let records = ((65_535 - 12 - 250 - 4) / record).min(paradiso_dns::MAX_ENTRIES - 1);
    let mut bytes = header(1, records as u16);
    bytes.extend_from_slice(&long_name(10, 24));
    bytes.extend_from_slice(&[0, 16, 0, 1]);
    for _ in 0..records {
        bytes.extend_from_slice(&[0xc0, 12, 0, 16, 0, 1, 0, 0, 0, 120]);
        bytes.extend_from_slice(&((2 * strings) as u16).to_be_bytes());
        for _ in 0..strings {
            bytes.extend_from_slice(&[1, 0xff]);
        }
    }
    bytes
}

/// What `wire` may set aside, as its docs state it.
fn wire_bound(length: usize) -> usize {
    (ROOT_BASE + ROOT_PER_BYTE * length).max(WIRE_BASE + length)
}

/// `wire`'s names are a `String` per label in a `Vec`: the shapes that
/// bring what it makes nearest its cap, at every depth of one-byte labels
/// and for text that is not UTF-8, stay within its stated bound.
#[test]
fn wire_holds_to_its_bound_near_its_cap() {
    const CAP: usize = 1 << 20;
    let mut shapes = vec![
        (
            "322 PTRs, 65 labels".to_string(),
            records_pointing_at(65, 1, 322),
        ),
        (
            "511 PTRs, 33 labels".to_string(),
            records_pointing_at(33, 1, 511),
        ),
    ];
    for labels in 2..=127 {
        // The question's name and each record's two, all under the cap.
        let per_name = labels * label_cost(1);
        let records = ((CAP / per_name - 1) / 2).min(paradiso_dns::MAX_ENTRIES - 1);
        let records = records.min((65_535 - 12 - 2 * labels - 1 - 4) / 14);
        shapes.push((
            format!("{records} PTRs, {labels} labels"),
            records_pointing_at(labels, 1, records),
        ));
    }
    for strings in [1, 8, 33, 67, 128, 255] {
        shapes.push((format!("TXT of {strings} bad strings"), bad_text(strings)));
    }
    let mut worst = (0, String::new());
    for (shape, bytes) in shapes {
        let (peak, _) = measure(|| wire::Message::parse(&bytes));
        let read = wire::Message::parse(&bytes).is_ok();
        assert!(
            peak <= wire_bound(bytes.len()) && peak <= 2_000_000,
            "{shape}, {} B: {peak} B peak (read: {read})",
            bytes.len()
        );
        if peak > worst.0 {
            worst = (peak, format!("{shape}, {} B, read: {read}", bytes.len()));
        }
    }
    println!("worst: {} B peak, {}", worst.0, worst.1);
}
