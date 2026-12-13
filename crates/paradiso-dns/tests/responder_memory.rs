// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a responder holds at the worst, measured with a counting
//! allocator: every name and TXT at its longest, every queue full.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use paradiso_dns::responder::{Responder, ResponderError, ResponderLimits, ServiceSpec};
use paradiso_dns::sd::{IfIndex, ServiceType};
use paradiso_dns::{Message, Name, Question, Txt, TYPE_ANY, TYPE_PTR};

const MDNS_GROUP: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353));

struct Counting;

thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: forwards to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LIVE.try_with(|v| v.set(v.get() + layout.size()));
        // SAFETY: as the caller promised.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = LIVE.try_with(|v| v.set(v.get().saturating_sub(layout.size())));
        // SAFETY: as the caller promised.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn live() -> usize {
    LIVE.with(Cell::get)
}

/// The most held between calls, for a responder at `limits` driven to
/// its worst: interfaces and addresses at the limit, services at the
/// limit with 63-byte instance names, a long domain and subtype, TXT
/// at the limit; then unicast askers filling the answers waiting, the
/// packet queue filled, and every service withdrawn with the queue full.
fn worst(limits: ResponderLimits) -> usize {
    let base = live();
    let mut most = 0;
    let note = |most: &mut usize| *most = (*most).max(live() - base);
    let host = Name::new(&format!("{}.local", "h".repeat(63))).unwrap();
    let mut r = Responder::new(host, 1, limits.clone()).unwrap();
    for index in 0..limits.max_interfaces as u32 {
        let addresses: Vec<Ipv4Addr> = (0..limits.max_addresses as u32)
            .map(|a| Ipv4Addr::from(0xc000_0200 + index * 64 + a))
            .collect();
        assert!(r.interface_up(IfIndex(index), &addresses, 0));
    }
    let domain = ["d".repeat(60), "e".repeat(60), "f".repeat(30)].join(".");
    // TXT strings of 255 bytes; as long as the limit and a probe of the
    // longest names allow.
    let txt = |length: usize| {
        let mut strings = Vec::new();
        let mut left = length;
        while left > 1 {
            let part = (left - 1).min(255);
            strings.push(vec![b'a'; part]);
            left -= part + 1;
        }
        Txt::new(strings).unwrap()
    };
    let service = || {
        ServiceType::new("_oca._tcp", &domain)
            .unwrap()
            .with_subtype(&format!("_{}", "s".repeat(39)))
            .unwrap()
    };
    let mut length = limits.max_txt_len;
    for s in 0..limits.max_services {
        loop {
            let mut spec = ServiceSpec::new(format!("{s:02}{}", "i".repeat(61)), service(), 1);
            spec.txt = txt(length);
            match r.register(spec, 0) {
                Ok(_) => break,
                Err(ResponderError::TxtTooLong) if length > 10 => length -= length.div_ceil(20),
                // Nothing fits: no more services.
                Err(ResponderError::TxtTooLong) => break,
                Err(e) => panic!("{e:?}"),
            }
        }
    }
    note(&mut most);
    let mut now = 0;
    for _ in 0..100_000 {
        let Some(deadline) = r.next_deadline() else {
            break;
        };
        now = deadline;
        // Our own multicast is heard back, as a socket hears it.
        while let Some(t) = r.poll_transmit(now) {
            if t.to == MDNS_GROUP {
                let ourselves =
                    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 5353));
                r.handle(t.interface, ourselves, &t.bytes, now);
            }
        }
    }
    note(&mut most);
    // Every unicast asker asks for every record: the PTR of the type,
    // and ANY of each instance, by QU.
    let type_name = Name::new(&format!("_oca._tcp.{domain}")).unwrap();
    let mut question = Question::new(type_name.clone(), TYPE_PTR);
    question.unicast_response = true;
    let mut questions = vec![question];
    for id in r.services().collect::<Vec<_>>() {
        let instance = Name::instance(&r.instance(id).unwrap(), &type_name).unwrap();
        let mut question = Question::new(instance, TYPE_ANY);
        question.unicast_response = true;
        questions.push(question);
    }
    let bytes = Message::query(questions).write().unwrap();
    for asker in 0..limits.max_pending as u32 * 2 {
        let from = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(0x0a00_0000 + asker), 5353));
        r.handle(
            IfIndex(asker % limits.max_interfaces as u32),
            from,
            &bytes,
            now + 10,
        );
        note(&mut most);
    }
    // All due: one call fills the packet queue.
    let _ = r.poll_transmit(now + 1000);
    note(&mut most);
    for id in r.services().collect::<Vec<_>>() {
        r.withdraw(id, now + 1000);
        note(&mut most);
    }
    r.shutdown(now + 1000);
    note(&mut most);
    while r.poll_event().is_some() {}
    drop(r);
    most
}

fn check(label: &str, limits: ResponderLimits) -> (usize, usize) {
    let measured = worst(limits.clone());
    let bound = limits.worst_case_bytes();
    assert!(
        measured <= bound,
        "{label}: {measured} > {bound}: {limits:?}"
    );
    (measured, bound)
}

#[test]
fn worst_case_memory_at_the_defaults_and_small() {
    let (measured, bound) = check("defaults", ResponderLimits::default());
    eprintln!("defaults: {measured} bytes held at most; bound {bound}");
    // The documented figure, pinned: a change that holds more must say
    // so in the documentation.
    assert_eq!(bound, DEFAULT_BOUND);
    let (measured, bound) = check("small", ResponderLimits::small());
    eprintln!("small: {measured} bytes held at most; bound {bound}");
    assert_eq!(bound, SMALL_BOUND);
}

const DEFAULT_BOUND: usize = 428_432;
const SMALL_BOUND: usize = 30_768;

/// Large messages and TXT: the reviewer's configuration, and one with
/// every count large.
#[test]
fn worst_case_memory_at_large_configurations() {
    let mut big_messages = ResponderLimits::default();
    big_messages.max_services = 8;
    big_messages.max_interfaces = 4;
    big_messages.max_pending = 16;
    big_messages.max_transmits = 128;
    big_messages.max_message_len = 8972;
    big_messages.max_txt_len = 8000;
    let (measured, bound) = check("large messages", big_messages);
    eprintln!("8 services, 4 interfaces, 128 x 8972 B: {measured} bytes held; bound {bound}");
    let mut many = ResponderLimits::default();
    many.max_services = 64;
    many.max_interfaces = 32;
    many.max_addresses = 16;
    many.max_pending = 128;
    many.max_events = 256;
    many.max_destinations = 128;
    let (measured, bound) = check("many", many);
    eprintln!("64 services, 32 interfaces: {measured} bytes held; bound {bound}");
}

/// 200 random valid limit sets: measured within the bound for each.
#[test]
fn worst_case_memory_random_limits() {
    let mut state = 0x5eed_1234_u64;
    let mut below = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let mut tightest = 0.0f64;
    for _ in 0..200 {
        let mut limits = ResponderLimits::default();
        limits.max_services = below(12);
        limits.max_interfaces = 1 + below(6);
        limits.max_addresses = 1 + below(6);
        limits.max_pending = 1 + below(24);
        limits.max_transmits = 1 + below(48);
        limits.max_events = 1 + below(24);
        limits.max_destinations = below(24);
        limits.max_message_len = 512 + below(8972 - 512 + 1);
        limits.max_txt_len = 50 + below(limits.max_message_len - 86 - 50 + 1);
        let (measured, bound) = check("random", limits);
        tightest = tightest.max(measured as f64 / bound as f64);
    }
    eprintln!(
        "200 random limit sets: the most measured was {:.0} % of its bound",
        tightest * 100.0
    );
}
