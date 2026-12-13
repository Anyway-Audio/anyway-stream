// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Messages a real sender may send, dense in labels because compression
//! lets a few bytes stand for long names: each must read, in both
//! readers, whole.

use paradiso_dns::{wire, Message, Name, Question, Record, RecordData, MAX_ENTRIES, TYPE_PTR};

fn name(text: &str) -> Name {
    Name::new(text).unwrap()
}

/// A short instance name of `size` bytes, different for each `index`.
fn label(index: usize, size: usize) -> String {
    let mut text = String::new();
    let mut rest = index;
    for _ in 0..size {
        text.push((b'a' + (rest % 26) as u8) as char);
        rest /= 26;
    }
    text
}

/// A DNS-SD answer: the subtype's PTRs, each to an instance of the
/// service, written by this crate (so compressed).
fn browse_answer(subtype: &str, service: &str, count: usize, size: usize, query: bool) -> Vec<u8> {
    let subtype = name(subtype);
    let service = name(service);
    let mut message = if query {
        Message::query(vec![Question::new(subtype.clone(), TYPE_PTR)])
    } else {
        let mut message = Message::response();
        message.questions = vec![Question::new(subtype.clone(), TYPE_PTR)];
        message
    };
    for index in 0..count {
        let instance = Name::instance(&label(index, size), &service).unwrap();
        message.answers.push(Record::new(
            subtype.clone(),
            4500,
            RecordData::Ptr(instance),
        ));
    }
    message.write().unwrap()
}

/// What `wire` counts against its 1 MiB for these names (all UTF-8): a
/// `String` of 24 bytes and the label's bytes, per label.
fn made(name: &Name) -> usize {
    name.labels().map(|label| 24 + label.len()).sum()
}

fn reads_whole(bytes: &[u8], answers: usize) {
    let message = Message::parse(bytes).unwrap();
    assert_eq!((message.answers.len(), message.skipped), (answers, 0));
    let names = message
        .questions
        .iter()
        .map(|q| &q.name)
        .chain(message.answers.iter().flat_map(|r| {
            let target = match &r.data {
                RecordData::Ptr(target) => Some(target),
                _ => None,
            };
            std::iter::once(&r.name).chain(target)
        }));
    let (labels, made) = names.fold((0, 0), |(labels, bytes), name| {
        (labels + name.label_count(), bytes + made(name))
    });
    let old = wire::Message::parse(bytes).unwrap();
    assert_eq!(old.records.len(), answers);
    println!(
        "{} B, {:.2} labels per byte, {made} B of names for wire",
        bytes.len(),
        labels as f64 / bytes.len() as f64
    );
}

#[test]
fn a_unicast_answer_for_a_deep_domain_reads() {
    let bytes = browse_answer(
        "_ravenna_session._sub._rtsp._tcp.studio.building3.example.com",
        "_rtsp._tcp.studio.building3.example.com",
        100,
        8,
        false,
    );
    reads_whole(&bytes, 100);
}

#[test]
fn a_unicast_answer_with_short_names_reads() {
    let bytes = browse_answer(
        "_ravenna_session._sub._rtsp._tcp.example.com",
        "_rtsp._tcp.example.com",
        300,
        4,
        false,
    );
    reads_whole(&bytes, 300);
}

#[test]
fn a_known_answer_query_reads() {
    let bytes = browse_answer(
        "_ravenna_session._sub._rtsp._tcp.local",
        "_rtsp._tcp.local",
        500,
        2,
        true,
    );
    reads_whole(&bytes, 500);
}

/// PTRs whose owner and target are both bare pointers to names `depth`
/// labels deep: 14 bytes naming 2 × `depth` labels, as many as the entry
/// limit allows.
fn bare_pointers(depth: usize) -> Vec<u8> {
    let deep = |first: &str| {
        let mut labels = vec![first.to_string()];
        labels.extend((1..depth).map(|i| format!("l{i}")));
        Name::from_labels(&labels).unwrap()
    };
    let (owner, target) = (deep("svc"), deep("inst"));
    let mut message = Message::response();
    message.questions = vec![Question::new(owner.clone(), TYPE_PTR)];
    message.answers.push(Record::new(
        owner.clone(),
        120,
        RecordData::Ptr(target.clone()),
    ));
    while message.answers.len() < MAX_ENTRIES - 1 {
        message.answers.push(Record::new(
            owner.clone(),
            120,
            RecordData::Ptr(target.clone()),
        ));
    }
    message.write().unwrap()
}

#[test]
fn bare_pointers_eight_deep_read() {
    reads_whole(&bare_pointers(8), MAX_ENTRIES - 1);
}

#[test]
fn bare_pointers_twelve_deep_read() {
    reads_whole(&bare_pointers(12), MAX_ENTRIES - 1);
}

/// The names a legitimate message may hold fit well within what `wire`
/// makes into `String`s; past it, `wire` refuses the message and the
/// root reader still reads it.
#[test]
fn wire_refuses_names_past_what_it_makes() {
    let deep = |first: &str| {
        let mut labels = vec![first.to_string()];
        labels.extend((1..127).map(|_| "x".to_string()));
        Name::from_labels(&labels).unwrap()
    };
    let mut message = Message::response();
    for _ in 0..300 {
        message
            .answers
            .push(Record::new(deep("a"), 120, RecordData::Ptr(deep("b"))));
    }
    let bytes = message.write().unwrap();
    assert_eq!(Message::parse(&bytes).unwrap().answers.len(), 300);
    assert_eq!(wire::Message::parse(&bytes), Err(wire::DnsError::BadName));
}
