// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a responder holds at the worst, measured with a counting
//! allocator: every name and TXT at its longest, every queue full.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use paradiso_dns::responder::{
    IfIndex, Responder, ResponderError, ResponderLimits, ServiceSpec, ServiceType,
};
use paradiso_dns::{Message, Name, Question, Txt, TYPE_ANY, TYPE_PTR};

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
                Err(ResponderError::TxtTooLong) if length > 10 => length -= 10,
                Err(e) => panic!("{e:?}"),
            }
        }
    }
    eprintln!("TXT of {length} bytes registered");
    note(&mut most);
    let mut now = 0;
    for _ in 0..100_000 {
        let Some(deadline) = r.next_deadline() else {
            break;
        };
        now = deadline;
        while r.poll_transmit(now).is_some() {}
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

#[test]
fn worst_case_memory_at_the_defaults_and_small() {
    let defaults = ResponderLimits::default();
    let measured = worst(defaults.clone());
    let bound = defaults.worst_case_bytes();
    eprintln!("defaults: {measured} bytes held at most; bound {bound}");
    assert!(measured <= bound, "{measured} > {bound}");
    // The documented figure, pinned: a change that holds more must say
    // so in the documentation.
    assert_eq!(bound, 419_984);

    let small = ResponderLimits::small();
    let measured = worst(small.clone());
    let bound = small.worst_case_bytes();
    eprintln!("small: {measured} bytes held at most; bound {bound}");
    assert!(measured <= bound, "{measured} > {bound}");
    assert_eq!(bound, 29_488);
}
