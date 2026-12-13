// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Messages made to break a reader: each is refused with a reason, and
//! no cut or change to a real one makes either reader panic.

use std::net::{Ipv4Addr, Ipv6Addr};

use paradiso_dns::{
    wire, Error, Message, Name, Question, Record, RecordData, Txt, TYPE_A, TYPE_PTR,
};

/// A header announcing `answers` records, and nothing else.
fn header(questions: u16, answers: u16) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0x84, 0];
    bytes.extend_from_slice(&questions.to_be_bytes());
    bytes.extend_from_slice(&answers.to_be_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes
}

/// A question whose name is `name_bytes`.
fn question(name_bytes: &[u8]) -> Vec<u8> {
    let mut bytes = header(1, 0);
    bytes.extend_from_slice(name_bytes);
    bytes.extend_from_slice(&[0, 1, 0, 1]);
    bytes
}

fn refused(bytes: &[u8]) -> Error {
    Message::parse(bytes).expect_err("refused")
}

#[test]
fn a_pointer_loop_is_refused() {
    // "a", then a pointer back to the "a": round and round.
    assert_eq!(refused(&question(&[1, b'a', 0xc0, 12])), Error::BadPointer);
    // A name that points forward to one that points back at it: a loop
    // for a reader that followed forward pointers.
    let mut bytes = header(1, 1);
    bytes.extend_from_slice(&[1, b'a', 0xc0, 22, 0, 1, 0, 1]); // 12..20
    bytes.extend_from_slice(&[0, 0]); // 20..22
    bytes.extend_from_slice(&[1, b'b', 0xc0, 12]); // 22..26, never reached in order
    bytes.extend_from_slice(&[0; 11]); // room for the record the header counts
    assert_eq!(refused(&bytes), Error::BadPointer);
    assert_eq!(wire::Message::parse(&bytes), Err(wire::DnsError::BadName));
}

#[test]
fn a_pointer_to_itself_is_refused() {
    assert_eq!(refused(&question(&[0xc0, 12])), Error::BadPointer);
}

#[test]
fn a_pointer_past_the_end_is_refused() {
    assert_eq!(refused(&question(&[0xc0, 0xff])), Error::BadPointer);
    assert_eq!(refused(&question(&[0xff, 0xff])), Error::BadPointer);
    // A pointer cut in half.
    assert_eq!(refused(&question(&[0xc0])[..13]), Error::Truncated);
}

#[test]
fn a_forward_pointer_is_refused() {
    // To a name that is there, but later: RFC 1035 allows only "a prior
    // occurance".
    let mut bytes = header(1, 0);
    bytes.extend_from_slice(&[0xc0, 18, 0, 1, 0, 1, 1, b'a', 0]);
    assert_eq!(refused(&bytes), Error::BadPointer);
}

#[test]
fn a_name_over_255_bytes_is_refused() {
    // Four labels of 63 bytes: 4 * 64 + 1 = 257.
    let mut name = Vec::new();
    for _ in 0..4 {
        name.push(63);
        name.extend_from_slice(&[b'x'; 63]);
    }
    name.push(0);
    assert_eq!(refused(&question(&name)), Error::NameTooLong);
    // The same length made by pointing labels together.
    let mut bytes = header(2, 0);
    bytes.push(63);
    bytes.extend_from_slice(&[b'x'; 63]);
    bytes.push(63);
    bytes.extend_from_slice(&[b'y'; 63]);
    bytes.push(0); // 12..141: 129 bytes of name, legal
    bytes.extend_from_slice(&[0, 1, 0, 1]);
    bytes.push(63);
    bytes.extend_from_slice(&[b'z'; 63]);
    bytes.push(63);
    bytes.extend_from_slice(&[b'w'; 63]);
    bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]); // 128 + 129 = 257
    assert_eq!(refused(&bytes), Error::NameTooLong);
    assert_eq!(wire::Message::parse(&bytes), Err(wire::DnsError::BadName));
}

#[test]
fn a_label_over_63_bytes_is_refused() {
    // A length byte of 64 to 191 is a reserved label type, not a length.
    for first in [64u8, 100, 128, 191] {
        let mut name = vec![first];
        name.extend_from_slice(&vec![b'x'; first as usize]);
        name.push(0);
        assert_eq!(refused(&question(&name)), Error::BadLabel, "{first}");
    }
}

#[test]
fn counts_beyond_the_bytes_are_refused_before_room_is_made() {
    // 65535 of each, in 12 bytes plus one record.
    let mut bytes = vec![
        0, 0, 0x84, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    ];
    bytes.extend_from_slice(&[0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(refused(&bytes), Error::Truncated);
    // One record more than the bytes can hold, even at 11 bytes each.
    let mut bytes = header(0, 3);
    for _ in 0..2 {
        bytes.extend_from_slice(&[0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    }
    assert_eq!(refused(&bytes), Error::Truncated);
    bytes.extend_from_slice(&[0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(Message::parse(&bytes).unwrap().answers.len(), 3);
    // Fewer bytes than a header.
    for length in 0..12 {
        assert_eq!(refused(&bytes[..length]), Error::Truncated);
    }
}

#[test]
fn truncated_rdata_is_refused() {
    // An A record that says 4 bytes and has 2.
    let mut bytes = header(0, 1);
    bytes.extend_from_slice(&[1, b'a', 0, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 192, 0]);
    assert_eq!(refused(&bytes), Error::Truncated);
    // A PTR whose name runs on past its data into the next record.
    let mut bytes = header(0, 2);
    bytes.extend_from_slice(&[1, b'a', 0, 0, 12, 0, 1, 0, 0, 0, 9, 0, 2, 1, b'b']);
    bytes.extend_from_slice(&[0, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 192, 0, 2, 1]);
    assert_eq!(refused(&bytes), Error::BadRdata);
    // An SRV whose target stops short of its data.
    let mut bytes = header(0, 1);
    bytes.extend_from_slice(&[1, b'a', 0, 0, 33, 0, 1, 0, 0, 0, 9, 0, 9]);
    bytes.extend_from_slice(&[0, 0, 0, 0, 0, 80, 0, 0xaa, 0xbb]);
    assert_eq!(refused(&bytes), Error::BadRdata);
}

#[test]
fn a_txt_string_overrunning_its_rdata_is_refused() {
    // A string of 5 bytes in 3 bytes of data, with more message after.
    let mut bytes = header(0, 1);
    bytes.extend_from_slice(&[1, b'a', 0, 0, 16, 0, 1, 0, 0, 0, 9, 0, 3, 5, b'k', b'=']);
    bytes.extend_from_slice(b"vwxyz");
    assert_eq!(refused(&bytes), Error::BadRdata);
    assert_eq!(wire::Message::parse(&bytes), Err(wire::DnsError::Truncated));
}

/// The old interface reads what the new one adds without failing.
#[test]
fn wire_reads_aaaa_and_nsec_as_other() {
    let host = Name::new("example.local");
    let message = Message {
        response: true,
        answers: vec![
            Record::new(
                host.clone(),
                120,
                RecordData::Aaaa(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
            ),
            Record::new(
                host.clone(),
                120,
                RecordData::Nsec {
                    next: host.clone(),
                    types: vec![1],
                },
            ),
            Record::new(
                host.clone(),
                120,
                RecordData::A(Ipv4Addr::new(192, 0, 2, 1)),
            ),
        ],
        ..Message::default()
    };
    let old = wire::Message::parse(&message.write().unwrap()).unwrap();
    let data: Vec<_> = old.records.into_iter().map(|r| r.data).collect();
    assert_eq!(
        data,
        [
            wire::RecordData::Other(28),
            wire::RecordData::Other(47),
            wire::RecordData::A(Ipv4Addr::new(192, 0, 2, 1))
        ]
    );
}

/// The shape of a DNS-SD response as captured from a responder: a PTR
/// answer, then SRV, TXT, A, AAAA and NSEC in the additionals, every name
/// after the first compressed. Documentation names and addresses only.
fn captured_shape() -> Vec<u8> {
    let service = Name::new("_oca._tcp.local");
    let instance = Name::instance("Amp. Left", &service);
    let host = Name::new("example.local");
    let mut txt = Txt::default();
    txt.push("txtvers", Some(b"1"));
    txt.push("protovers", Some(b"1"));
    txt.push("flag", None);
    let flush = |record: Record| Record {
        cache_flush: true,
        ..record
    };
    Message {
        response: true,
        authoritative: true,
        questions: vec![Question::new(service.clone(), TYPE_PTR)],
        answers: vec![Record::new(
            service,
            4500,
            RecordData::Ptr(instance.clone()),
        )],
        additionals: vec![
            flush(Record::new(
                instance.clone(),
                120,
                RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port: 65000,
                    target: host.clone(),
                },
            )),
            flush(Record::new(instance.clone(), 4500, RecordData::Txt(txt))),
            flush(Record::new(
                host.clone(),
                120,
                RecordData::A(Ipv4Addr::new(192, 0, 2, 7)),
            )),
            flush(Record::new(
                host.clone(),
                120,
                RecordData::Aaaa(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 7)),
            )),
            flush(Record::new(
                host.clone(),
                120,
                RecordData::Nsec {
                    next: host,
                    types: vec![TYPE_A, 28],
                },
            )),
            flush(Record::new(
                instance,
                120,
                RecordData::Other {
                    record_type: 65280,
                    data: vec![0xc0, 0x0c, 7],
                },
            )),
        ],
        udp_payload_size: Some(1440),
        ..Message::default()
    }
    .write()
    .unwrap()
}

/// Whatever a reader makes of `bytes` it must not panic; what the new
/// reader accepts must write back and read the same.
fn check(bytes: &[u8]) -> bool {
    let _ = wire::Message::parse(bytes);
    match Message::parse(bytes) {
        Ok(message) => {
            let again = message.write().expect("a message read can be written");
            assert_eq!(
                Message::parse(&again).as_ref(),
                Ok(&message),
                "{bytes:02x?}"
            );
            true
        }
        Err(_) => false,
    }
}

#[test]
fn no_cut_or_single_byte_change_panics() {
    let original = captured_shape();
    assert!(check(&original));
    for length in 0..original.len() {
        check(&original[..length]);
    }
    let (mut accepted, mut tried) = (0, 0);
    let mut bytes = original.clone();
    for at in 0..original.len() {
        for value in 0..=255u8 {
            if value == original[at] {
                continue;
            }
            bytes[at] = value;
            tried += 1;
            accepted += check(&bytes) as usize;
        }
        bytes[at] = original[at];
    }
    // Most changes land in data or TTLs and still read; the rest are
    // refused. Both happen.
    assert!(accepted > 0 && accepted < tried, "{accepted} of {tried}");
}

#[test]
fn no_scatter_of_changes_panics() {
    // xorshift: the same 50 000 messages every run.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let original = captured_shape();
    for _ in 0..50_000 {
        let mut bytes = original.clone();
        for _ in 0..1 + next() % 8 {
            let at = (next() as usize) % bytes.len();
            bytes[at] = next() as u8;
        }
        let cut = bytes.len() - (next() as usize % 4) * (next() as usize % 16);
        check(&bytes[..cut]);
    }
}
