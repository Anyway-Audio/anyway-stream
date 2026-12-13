// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The responder, driven as the socket thread will drive it: packets in
//! through `handle`, packets out through `poll_transmit`, time simulated
//! in milliseconds. Each test names the rule of RFC 6762 or RFC 6763 it
//! checks.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use paradiso_dns::responder::{
    IfIndex, Responder, ResponderError, ResponderEvent, ResponderLimits, ServiceSpec, ServiceType,
    ServiceTypeError, Transmit, HOST_TTL, SERVICE_TTL,
};
use paradiso_dns::{
    Message, Name, Question, Record, RecordData, Txt, TYPE_A, TYPE_AAAA, TYPE_ANY, TYPE_NSEC,
    TYPE_PTR, TYPE_SRV, TYPE_TXT,
};

const IF: IfIndex = IfIndex(1);
const OUR_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);

fn name(text: &str) -> Name {
    Name::new(text).unwrap()
}

fn group() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353))
}

/// A querier elsewhere on the link, at `port`.
fn asker(port: u16) -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 50), port))
}

fn oca() -> ServiceType {
    ServiceType::new("_oca._tcp", "local").unwrap()
}

fn spec(instance: &str) -> ServiceSpec {
    let mut spec = ServiceSpec::new(instance, oca(), 65000);
    spec.txt = Txt::new(["txtvers=1", "protovers=1"]).unwrap();
    spec
}

fn responder(seed: u64) -> Responder {
    Responder::new(name("amp-1.local"), seed, ResponderLimits::default()).unwrap()
}

/// Every transmit due at `now`.
fn drain(r: &mut Responder, now: u64) -> Vec<Transmit> {
    let mut out = Vec::new();
    while let Some(t) = r.poll_transmit(now) {
        out.push(t);
    }
    out
}

/// Runs the responder alone from `from` to `until`, at each deadline,
/// and returns what it sent, with the time.
fn run(r: &mut Responder, from: u64, until: u64) -> Vec<(u64, Transmit)> {
    let mut out = Vec::new();
    let mut now = from;
    for _ in 0..10_000 {
        let Some(deadline) = r.next_deadline() else {
            break;
        };
        if deadline > until {
            break;
        }
        now = now.max(deadline);
        for t in drain(r, now) {
            out.push((now, t));
        }
    }
    out
}

fn parse(t: &Transmit) -> Message {
    Message::parse(&t.bytes).unwrap()
}

fn events(r: &mut Responder) -> Vec<ResponderEvent> {
    let mut out = Vec::new();
    while let Some(e) = r.poll_event() {
        out.push(e);
    }
    out
}

/// A responder with one interface and one service, run until both the
/// host name and the service are live: 3 s is past the last probe
/// (at most 250 + 750 ms) and the second announcement (1 s after).
fn live(seed: u64) -> (Responder, u64) {
    let mut r = responder(seed);
    assert!(r.interface_up(IF, &[OUR_IP], 0));
    r.register(spec("Mix"), 0).unwrap();
    run(&mut r, 0, 3000);
    (r, 3000)
}

fn query(questions: Vec<Question>) -> Vec<u8> {
    Message::query(questions).write().unwrap()
}

fn instance() -> Name {
    name("Mix._oca._tcp.local")
}

/// Whether `message` is a probe for `owner`: a query asking ANY, with
/// the proposed records in the authority section (RFC 6762 §8.1, §8.2).
fn is_probe_for(message: &Message, owner: &Name) -> bool {
    !message.response
        && message
            .questions
            .iter()
            .any(|q| q.name == *owner && q.record_type == TYPE_ANY)
}

fn has_answer(message: &Message, owner: &Name, record_type: u16) -> bool {
    message.response
        && message
            .answers
            .iter()
            .any(|r| r.name == *owner && r.record_type() == record_type)
}

fn record<'a>(records: &'a [Record], owner: &Name, record_type: u16) -> Option<&'a Record> {
    records
        .iter()
        .find(|r| r.name == *owner && r.record_type() == record_type)
}

fn srv(owner: &Name, port: u16, target: &str) -> Record {
    Record::new(
        owner.clone(),
        HOST_TTL,
        RecordData::Srv {
            priority: 0,
            weight: 0,
            port,
            target: name(target),
        },
    )
}

/// A response from another host holding `records`.
fn response_from_other(records: Vec<Record>) -> Vec<u8> {
    let mut message = Message::response();
    message.answers = records;
    message.write().unwrap()
}

/// A probe from another host for `owner`, proposing `records`.
fn probe_from_other(owner: &Name, records: Vec<Record>) -> Vec<u8> {
    let mut message = Message::query(vec![Question::new(owner.clone(), TYPE_ANY)]);
    message.authorities = records;
    message.write().unwrap()
}

/// RFC 6762 §8.1: a first probe after a random 0 to 250 ms, then two
/// more 250 ms apart, then the announcement 250 ms after the third.
#[test]
fn probes_3x_250ms() {
    let mut firsts = Vec::new();
    for seed in [1, 2, 3, 4, 5, 6, 7, 8] {
        let mut r = responder(seed);
        r.interface_up(IF, &[OUR_IP], 0);
        r.register(spec("Mix"), 0).unwrap();
        let sent = run(&mut r, 0, 2000);
        let probes: Vec<u64> = sent
            .iter()
            .filter(|(_, t)| is_probe_for(&parse(t), &instance()))
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(probes.len(), 3, "seed {seed}: {probes:?}");
        let first = probes[0];
        assert!(first <= 250, "seed {seed}: first probe at {first}");
        assert_eq!(probes, [first, first + 250, first + 500]);
        firsts.push(first);

        // Each probe proposes the SRV and TXT in its authority section,
        // goes to the group, and asks to be answered there (QM).
        let (_, t) = sent
            .iter()
            .find(|(_, t)| is_probe_for(&parse(t), &instance()))
            .unwrap();
        assert_eq!(t.to, group());
        assert_eq!(t.interface, IF);
        let probe = parse(t);
        assert!(!probe.questions[0].unicast_response);
        assert!(record(&probe.authorities, &instance(), TYPE_SRV).is_some());
        assert!(record(&probe.authorities, &instance(), TYPE_TXT).is_some());
        assert!(probe.answers.is_empty());

        // Nothing announced before the last probe's 250 ms are up.
        let announced: Vec<u64> = sent
            .iter()
            .filter(|(_, t)| has_answer(&parse(t), &instance(), TYPE_SRV))
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(announced.first(), Some(&(first + 750)));

        // The host name is probed too, with its address proposed.
        let host_probe = sent
            .iter()
            .map(|(_, t)| parse(t))
            .find(|m| is_probe_for(m, &name("amp-1.local")))
            .expect("host name probed");
        assert_eq!(
            record(&host_probe.authorities, &name("amp-1.local"), TYPE_A).map(|r| &r.data),
            Some(&RecordData::A(OUR_IP))
        );
    }
    // The delay comes from the seed: hosts with different seeds differ.
    firsts.sort_unstable();
    firsts.dedup();
    assert!(firsts.len() > 1, "{firsts:?}");
}

/// RFC 6762 §8.3: two unsolicited responses one second apart, every
/// record in the answers, unique ones with the cache-flush bit; then
/// silence (no periodic announcements).
#[test]
fn announces_twice_1s() {
    let mut r = responder(9);
    r.interface_up(IF, &[OUR_IP], 0);
    let id = r.register(spec("Mix"), 0).unwrap();
    let sent = run(&mut r, 0, 120_000);
    let announcements: Vec<(u64, Message)> = sent
        .iter()
        .map(|(at, t)| (*at, parse(t)))
        .filter(|(_, m)| has_answer(m, &instance(), TYPE_SRV))
        .collect();
    assert_eq!(announcements.len(), 2, "{announcements:?}");
    assert_eq!(announcements[1].0, announcements[0].0 + 1000);
    for (_, m) in &announcements {
        assert!(m.authoritative && m.questions.is_empty());
        let ptr = record(&m.answers, &name("_oca._tcp.local"), TYPE_PTR).unwrap();
        assert_eq!(ptr.data, RecordData::Ptr(instance()));
        assert!(!ptr.cache_flush, "a shared record never flushes");
        assert_eq!(ptr.ttl, SERVICE_TTL);
        let srv = record(&m.answers, &instance(), TYPE_SRV).unwrap();
        assert!(srv.cache_flush);
        assert_eq!(srv.ttl, HOST_TTL);
        assert_eq!(
            srv.data,
            RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 65000,
                target: name("amp-1.local")
            }
        );
        let txt = record(&m.answers, &instance(), TYPE_TXT).unwrap();
        assert!(txt.cache_flush);
        assert_eq!(txt.ttl, SERVICE_TTL);
    }
    let host_announcements = sent
        .iter()
        .filter(|(_, t)| has_answer(&parse(t), &name("amp-1.local"), TYPE_A))
        .count();
    assert_eq!(host_announcements, 2);
    assert_eq!(
        events(&mut r),
        [ResponderEvent::Live {
            id,
            instance: "Mix".into()
        }]
    );
    // After the second announcement, nothing more is due.
    assert_eq!(r.next_deadline(), None);
}

/// RFC 6763 §12.1: a PTR answer carries the SRV, the TXT and the host's
/// addresses as additional records; RFC 6762 §6.2 adds the NSEC saying
/// the host has no IPv6 address.
#[test]
fn ptr_has_additionals() {
    let (mut r, now) = live(10);
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
        now,
    );
    let sent = run(&mut r, now, now + 1000);
    assert_eq!(sent.len(), 1);
    let (_, t) = &sent[0];
    assert_eq!(t.to, group());
    let m = parse(t);
    assert_eq!(m.answers.len(), 1);
    assert_eq!(m.answers[0].data, RecordData::Ptr(instance()));
    let srv = record(&m.additionals, &instance(), TYPE_SRV).expect("SRV");
    assert!(srv.cache_flush);
    assert!(record(&m.additionals, &instance(), TYPE_TXT).is_some());
    let a = record(&m.additionals, &name("amp-1.local"), TYPE_A).expect("A");
    assert_eq!(a.data, RecordData::A(OUR_IP));
    let nsec = record(&m.additionals, &name("amp-1.local"), TYPE_NSEC).expect("NSEC");
    assert_eq!(
        nsec.data,
        RecordData::Nsec {
            next: name("amp-1.local"),
            types: vec![TYPE_A]
        }
    );
}

/// RFC 6762 §6: a shared answer waits 20 to 120 ms; a unique one, to a
/// single question, goes at once; §6.4: answers due close together go
/// in one message.
#[test]
fn shared_delay_20_120ms() {
    let mut delays = Vec::new();
    for seed in 20..30 {
        let (mut r, now) = live(seed);
        r.handle(
            IF,
            asker(5353),
            &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
            now,
        );
        let deadline = r.next_deadline().unwrap();
        assert!((now + 20..=now + 120).contains(&deadline), "{deadline}");
        assert!(drain(&mut r, deadline - 1).is_empty());
        assert_eq!(drain(&mut r, deadline).len(), 1);
        delays.push(deadline - now);

        // Unique: the SRV, asked alone, is answered at once.
        let now = now + 5000;
        r.handle(
            IF,
            asker(5353),
            &query(vec![Question::new(instance(), TYPE_SRV)]),
            now,
        );
        assert_eq!(r.next_deadline(), Some(now));
        let sent = drain(&mut r, now);
        assert_eq!(sent.len(), 1);
        assert!(has_answer(&parse(&sent[0]), &instance(), TYPE_SRV));
    }
    delays.sort_unstable();
    delays.dedup();
    assert!(delays.len() > 1, "{delays:?}");

    // A unique answer due at once does not pull a waiting shared one
    // forward: the SRV goes now, the PTR after its own delay.
    let (mut r, now) = live(32);
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
        now,
    );
    let shared_due = r.next_deadline().unwrap();
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(instance(), TYPE_SRV)]),
        now + 5,
    );
    let sent = drain(&mut r, now + 5);
    assert_eq!(sent.len(), 1);
    let m = parse(&sent[0]);
    assert!(has_answer(&m, &instance(), TYPE_SRV));
    assert!(!has_answer(&m, &name("_oca._tcp.local"), TYPE_PTR));
    assert_eq!(r.next_deadline(), Some(shared_due));
    assert!(has_answer(
        &parse(&drain(&mut r, shared_due)[0]),
        &name("_oca._tcp.local"),
        TYPE_PTR
    ));

    // Two queries 10 ms apart, both for shared records: one message.
    let (mut r, now) = live(31);
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
        now,
    );
    r.handle(
        IF,
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 51), 5353)),
        &query(vec![Question::new(
            name("_services._dns-sd._udp.local"),
            TYPE_PTR,
        )]),
        now + 10,
    );
    let sent = run(&mut r, now + 10, now + 1000);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let m = parse(&sent[0].1);
    assert!(has_answer(&m, &name("_oca._tcp.local"), TYPE_PTR));
    assert!(has_answer(
        &m,
        &name("_services._dns-sd._udp.local"),
        TYPE_PTR
    ));
}

/// RFC 6762 §6: a record is multicast on an interface at most once a
/// second.
#[test]
fn one_multicast_per_second() {
    let (mut r, now) = live(40);
    let ask = query(vec![Question::new(instance(), TYPE_SRV)]);
    r.handle(IF, asker(5353), &ask, now);
    assert_eq!(drain(&mut r, now).len(), 1);
    // 500 ms later: the SRV was multicast too recently, so nothing.
    r.handle(IF, asker(5353), &ask, now + 500);
    assert!(run(&mut r, now + 500, now + 999).is_empty());
    // A second after the first: answered again.
    r.handle(IF, asker(5353), &ask, now + 1000);
    assert_eq!(drain(&mut r, now + 1000).len(), 1);
}

/// RFC 6762 §7.1: an answer the asker already holds with at least half
/// its TTL left is not sent; with less, it is.
#[test]
fn known_answer_suppressed() {
    let (mut r, now) = live(41);
    let mut known = Record::new(
        name("_oca._tcp.local"),
        SERVICE_TTL / 2,
        RecordData::Ptr(instance()),
    );
    let mut message = Message::query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]);
    message.answers = vec![known.clone()];
    r.handle(IF, asker(5353), &message.write().unwrap(), now);
    assert!(run(&mut r, now, now + 1000).is_empty());

    known.ttl = SERVICE_TTL / 2 - 1;
    message.answers = vec![known];
    r.handle(IF, asker(5353), &message.write().unwrap(), now + 2000);
    assert_eq!(run(&mut r, now + 2000, now + 3000).len(), 1);
}

/// RFC 6762 §6.7: a query from a port other than 5353 is answered by
/// unicast to that port, with its ID and question repeated, TTLs of at
/// most 10 s and no cache-flush bit; §5.4: the unicast-response bit is
/// honoured when the record was multicast within a quarter of its TTL.
#[test]
fn legacy_unicast_ttl10() {
    let (mut r, now) = live(50);
    let mut message = Message::query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]);
    message.id = 0x1234;
    message.recursion_desired = true;
    r.handle(IF, asker(40000), &message.write().unwrap(), now);
    let sent = drain(&mut r, now);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, asker(40000));
    let reply = parse(&sent[0]);
    assert_eq!(reply.id, 0x1234);
    assert!(reply.response);
    assert_eq!(reply.questions, message.questions);
    assert_eq!(reply.answers[0].data, RecordData::Ptr(instance()));
    assert!(!reply.additionals.is_empty());
    for record in reply.answers.iter().chain(&reply.additionals) {
        assert!(record.ttl <= 10, "{record:?}");
        assert!(!record.cache_flush, "{record:?}");
    }

    // QU, for a record last multicast more than a quarter of its TTL
    // (30 s) ago: multicast. Asked again 10 ms later: by unicast to the
    // asker's port 5353.
    let mut qu = Question::new(instance(), TYPE_SRV);
    qu.unicast_response = true;
    let first = now + 40_000;
    r.handle(IF, asker(5353), &query(vec![qu.clone()]), first);
    assert_eq!(drain(&mut r, first)[0].to, group());
    r.handle(IF, asker(5353), &query(vec![qu.clone()]), first + 10);
    let sent = drain(&mut r, first + 10);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, asker(5353));
    assert!(parse(&sent[0]).answers[0].cache_flush);
    // A quarter of the SRV's TTL (30 s) later, multicast again, so that
    // every cache on the link is refreshed.
    let later = first + HOST_TTL as u64 * 1000 / 4;
    r.handle(IF, asker(5353), &query(vec![qu]), later);
    assert_eq!(drain(&mut r, later)[0].to, group());
}

/// RFC 6762 §6.2 and §14: on each interface, only the addresses of
/// that interface.
#[test]
fn own_interface_addresses_only() {
    let other_ip = Ipv4Addr::new(198, 51, 100, 10);
    let mut r = responder(60);
    r.interface_up(IfIndex(1), &[OUR_IP], 0);
    r.interface_up(IfIndex(2), &[other_ip], 0);
    r.register(spec("Mix"), 0).unwrap();
    let sent = run(&mut r, 0, 3000);
    for (_, t) in &sent {
        let m = parse(t);
        let want = if t.interface == IfIndex(1) {
            OUR_IP
        } else {
            other_ip
        };
        for a in m
            .answers
            .iter()
            .chain(&m.authorities)
            .chain(&m.additionals)
            .filter(|r| r.record_type() == TYPE_A)
        {
            assert_eq!(a.data, RecordData::A(want), "on {:?}", t.interface);
        }
    }
    let ask = query(vec![Question::new(name("amp-1.local"), TYPE_A)]);
    for (index, want) in [(IfIndex(1), OUR_IP), (IfIndex(2), other_ip)] {
        r.handle(index, asker(5353), &ask, 5000);
        let sent = drain(&mut r, 5000);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].interface, index);
        let m = parse(&sent[0]);
        assert_eq!(m.answers.len(), 1);
        assert_eq!(m.answers[0].data, RecordData::A(want));
    }
}

/// RFC 6762 §8.1, §9: a conflicting response while probing renames the
/// instance "Mix (2)" and probes that; one before the first probe is
/// ignored.
#[test]
fn probe_conflict_renames_2() {
    let mut r = responder(70);
    r.interface_up(IF, &[OUR_IP], 0);
    let id = r.register(spec("Mix"), 0).unwrap();
    let theirs = response_from_other(vec![srv(&instance(), 4000, "amp-9.local")]);
    // Before the first probe is sent: ignored (RFC 6762 §8.1).
    r.handle(IF, asker(5353), &theirs, 0);
    assert!(events(&mut r).is_empty());
    assert_eq!(r.instance(id).as_deref(), Some("Mix"));
    let now = loop {
        let now = r.next_deadline().unwrap();
        if drain(&mut r, now)
            .iter()
            .any(|t| is_probe_for(&parse(t), &instance()))
        {
            break now;
        }
    };
    r.handle(IF, asker(5353), &theirs, now + 10);
    assert_eq!(
        events(&mut r),
        [ResponderEvent::Renamed {
            id,
            from: "Mix".into(),
            to: "Mix (2)".into()
        }]
    );
    assert_eq!(r.instance(id).as_deref(), Some("Mix (2)"));
    let renamed = name("Mix (2)._oca._tcp.local");
    let sent = run(&mut r, now + 10, now + 3000);
    assert_eq!(
        sent.iter()
            .filter(|(_, t)| is_probe_for(&parse(t), &renamed))
            .count(),
        3
    );
    assert!(sent
        .iter()
        .any(|(_, t)| has_answer(&parse(t), &renamed, TYPE_SRV)));
    assert!(!sent
        .iter()
        .any(|(_, t)| has_answer(&parse(t), &instance(), TYPE_SRV)));
    assert_eq!(
        events(&mut r),
        [ResponderEvent::Live {
            id,
            instance: "Mix (2)".into()
        }]
    );

    // A name already numbered counts on: "Desk (2)" becomes "Desk (3)".
    let mut r = responder(71);
    r.interface_up(IF, &[OUR_IP], 0);
    let id = r.register(spec("Desk (2)"), 0).unwrap();
    let desk = name("Desk (2)._oca._tcp.local");
    let mut now = 0;
    while !drain(&mut r, now)
        .iter()
        .any(|t| is_probe_for(&parse(t), &desk))
    {
        now = r.next_deadline().unwrap();
    }
    r.handle(
        IF,
        asker(5353),
        &response_from_other(vec![srv(&desk, 1, "x.local")]),
        now,
    );
    assert_eq!(r.instance(id).as_deref(), Some("Desk (3)"));
}

/// RFC 6762 §8.2: a simultaneous probe with lexicographically later
/// data wins; the loser waits one second and probes afresh. One with
/// earlier data is ignored.
#[test]
fn simultaneous_probe_lower_defers() {
    for (their_port, we_defer) in [(65001, true), (64999, false)] {
        let mut r = responder(80);
        r.interface_up(IF, &[OUR_IP], 0);
        r.register(spec("Mix"), 0).unwrap();
        let mut now = 0;
        while !drain(&mut r, now)
            .iter()
            .any(|t| is_probe_for(&parse(t), &instance()))
        {
            now = r.next_deadline().unwrap();
        }
        let theirs = vec![
            srv(&instance(), their_port, "amp-1.local"),
            Record::new(
                instance(),
                SERVICE_TTL,
                RecordData::Txt(Txt::new(["txtvers=1", "protovers=1"]).unwrap()),
            ),
        ];
        r.handle(
            IF,
            asker(5353),
            &probe_from_other(&instance(), theirs),
            now + 5,
        );
        let sent = run(&mut r, now + 5, now + 5000);
        let probes: Vec<u64> = sent
            .iter()
            .filter(|(_, t)| is_probe_for(&parse(t), &instance()))
            .map(|(at, _)| *at)
            .collect();
        if we_defer {
            // Three new probes, the first a second after the deferral.
            assert_eq!(probes.len(), 3, "{probes:?}");
            assert!(probes[0] >= now + 5 + 1000, "{probes:?}");
            assert!(probes[0] <= now + 5 + 1000 + 250, "{probes:?}");
        } else {
            // The two probes left, on time.
            assert_eq!(probes, [now + 250, now + 500]);
        }
        assert!(events(&mut r)
            .iter()
            .all(|e| !matches!(e, ResponderEvent::Renamed { .. })));
    }
}

/// RFC 6762 §9: a conflict after announcing sends the name back to
/// probing, without renaming; §8.1: after fifteen conflicts in ten
/// seconds, each probe attempt waits five seconds.
#[test]
fn late_conflict_reprobes() {
    let (mut r, now) = live(90);
    events(&mut r);
    r.handle(
        IF,
        asker(5353),
        &response_from_other(vec![srv(&instance(), 4000, "amp-9.local")]),
        now,
    );
    let sent = run(&mut r, now, now + 3000);
    let probes = sent
        .iter()
        .filter(|(_, t)| is_probe_for(&parse(t), &instance()))
        .count();
    assert_eq!(probes, 3);
    assert!(sent
        .iter()
        .any(|(_, t)| has_answer(&parse(t), &instance(), TYPE_SRV)));
    assert!(events(&mut r).is_empty(), "the name stays, and stays live");

    // Fifteen conflicts in quick succession, each against a probe just
    // sent: the instance is renamed each time and probes again within
    // 250 ms, until the fifteenth.
    let mut r = responder(91);
    r.interface_up(IF, &[OUR_IP], 0);
    let id = r.register(spec("Mix"), 0).unwrap();
    let mut now = 0;
    for conflict in 1..=15 {
        let current = Name::instance(&r.instance(id).unwrap(), &name("_oca._tcp.local")).unwrap();
        let mut probed_at = None;
        while probed_at.is_none() {
            now = r.next_deadline().unwrap();
            if drain(&mut r, now)
                .iter()
                .any(|t| is_probe_for(&parse(t), &current))
            {
                probed_at = Some(now);
            }
        }
        r.handle(
            IF,
            asker(5353),
            &response_from_other(vec![srv(&current, 1, "amp-9.local")]),
            now,
        );
        let next = r.next_deadline().unwrap();
        if conflict < 15 {
            assert!(next <= now + 250, "conflict {conflict}: {next} after {now}");
        } else {
            assert!(
                next >= now + 5000,
                "conflict {conflict}: {next} after {now}"
            );
        }
    }
    assert!(now < 10_000, "fifteen conflicts took {now} ms");
}

/// RFC 6762 §8.1, §9, §14: the host name is probed and, live, defended
/// at once against another host's probe; a conflict renames it
/// "amp-1-2", and the services' SRV records follow.
#[test]
fn host_name_probed_defended_renamed() {
    let (mut r, now) = live(100);
    let host = name("amp-1.local");
    let theirs = vec![Record::new(
        host.clone(),
        HOST_TTL,
        RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
    )];
    r.handle(
        IF,
        asker(5353),
        &probe_from_other(&host, theirs.clone()),
        now,
    );
    assert_eq!(r.next_deadline(), Some(now));
    let sent = drain(&mut r, now);
    assert_eq!(sent.len(), 1);
    let m = parse(&sent[0]);
    assert_eq!(sent[0].to, group());
    assert_eq!(
        record(&m.answers, &host, TYPE_A).map(|r| &r.data),
        Some(&RecordData::A(OUR_IP))
    );
    // Our own probe, heard back, is not answered.
    r.handle(
        IF,
        asker(5353),
        &probe_from_other(
            &host,
            vec![Record::new(host.clone(), HOST_TTL, RecordData::A(OUR_IP))],
        ),
        now + 2000,
    );
    assert!(run(&mut r, now + 2000, now + 2500).is_empty());

    // A conflict while probing the host name: renamed.
    let mut r = responder(101);
    r.interface_up(IF, &[OUR_IP], 0);
    let id = r.register(spec("Mix"), 0).unwrap();
    let mut now = 0;
    while !drain(&mut r, now)
        .iter()
        .any(|t| is_probe_for(&parse(t), &host))
    {
        now = r.next_deadline().unwrap();
    }
    r.handle(IF, asker(5353), &response_from_other(theirs), now);
    assert!(events(&mut r).contains(&ResponderEvent::HostRenamed {
        from: host.clone(),
        to: name("amp-1-2.local")
    }));
    assert_eq!(r.host(), &name("amp-1-2.local"));
    let sent = run(&mut r, now, now + 4000);
    let last_srv = sent
        .iter()
        .rev()
        .map(|(_, t)| parse(t))
        .find_map(|m| record(&m.answers, &instance(), TYPE_SRV).cloned())
        .unwrap();
    let RecordData::Srv { target, .. } = last_srv.data else {
        panic!()
    };
    assert_eq!(target, name("amp-1-2.local"));
    let _ = id;
}

/// RFC 6762 §6.1: for a name we own, a question for a type it does not
/// have is answered with an NSEC listing those it has (never NSEC
/// itself).
#[test]
fn nsec_for_missing_types() {
    let (mut r, now) = live(110);
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("amp-1.local"), TYPE_AAAA)]),
        now,
    );
    let sent = drain(&mut r, now);
    assert_eq!(
        sent.len(),
        1,
        "a negative answer for a unique name is at once"
    );
    let m = parse(&sent[0]);
    assert_eq!(m.answers.len(), 1);
    assert_eq!(
        m.answers[0].data,
        RecordData::Nsec {
            next: name("amp-1.local"),
            types: vec![TYPE_A]
        }
    );
    assert!(m.answers[0].cache_flush);

    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(instance(), TYPE_A)]),
        now + 10,
    );
    let m = parse(&drain(&mut r, now + 10)[0]);
    assert_eq!(
        m.answers[0].data,
        RecordData::Nsec {
            next: instance(),
            types: vec![TYPE_TXT, TYPE_SRV]
        }
    );
    // A name not ours: no answer at all.
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("amp-7.local"), TYPE_AAAA)]),
        now + 20,
    );
    assert!(run(&mut r, now + 20, now + 1000).is_empty());
}

/// RFC 6762 §10.1: withdrawing sends the records again with TTL 0; then
/// nothing more is answered for them.
#[test]
fn withdraw_goodbye() {
    let (mut r, now) = live(120);
    let id = r.register(spec("Other"), now).unwrap();
    run(&mut r, now, now + 3000);
    let now = now + 3000;
    let mix = r.services().next().unwrap();
    assert!(r.withdraw(mix, now));
    let sent = drain(&mut r, now);
    assert_eq!(sent.len(), 1);
    let m = parse(&sent[0]);
    assert_eq!(sent[0].to, group());
    for (owner, record_type) in [
        (name("_oca._tcp.local"), TYPE_PTR),
        (instance(), TYPE_SRV),
        (instance(), TYPE_TXT),
    ] {
        let record = record(&m.answers, &owner, record_type).unwrap();
        assert_eq!(record.ttl, 0, "{record:?}");
    }
    // The type is still served by "Other", so its enumeration stays.
    assert!(record(&m.answers, &name("_services._dns-sd._udp.local"), TYPE_PTR).is_none());
    assert!(!r.withdraw(mix, now));

    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(instance(), TYPE_SRV)]),
        now + 2000,
    );
    assert!(run(&mut r, now + 2000, now + 3000).is_empty());
    // The other service still answers.
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
        now + 4000,
    );
    let m = parse(&run(&mut r, now + 4000, now + 5000)[0].1);
    assert_eq!(
        m.answers[0].data,
        RecordData::Ptr(name("Other._oca._tcp.local"))
    );
    assert_eq!(r.instance(id).as_deref(), Some("Other"));
}

/// RFC 6763 §9: `_services._dns-sd._udp.local` lists each type once.
#[test]
fn services_enumeration() {
    let (mut r, now) = live(130);
    r.register(spec("Second"), now).unwrap();
    let mut ws = ServiceSpec::new(
        "Mix",
        ServiceType::new("_ocaws._tcp", "local").unwrap(),
        65001,
    );
    ws.txt = Txt::new(["txtvers=1"]).unwrap();
    r.register(ws, now).unwrap();
    run(&mut r, now, now + 3000);
    let now = now + 3000;
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(
            name("_services._dns-sd._udp.local"),
            TYPE_PTR,
        )]),
        now,
    );
    let m = parse(&run(&mut r, now, now + 1000)[0].1);
    let mut types: Vec<String> = m
        .answers
        .iter()
        .map(|r| match &r.data {
            RecordData::Ptr(target) => target.to_string(),
            other => panic!("{other:?}"),
        })
        .collect();
    types.sort();
    assert_eq!(types, ["_oca._tcp.local", "_ocaws._tcp.local"]);
    assert!(m.answers.iter().all(|r| !r.cache_flush));
}

/// RFC 6762 §6: responses not from port 5353 are ignored, so cannot
/// cause a conflict.
#[test]
fn non_5353_response_ignored() {
    let (mut r, now) = live(140);
    r.handle(
        IF,
        asker(40000),
        &response_from_other(vec![srv(&instance(), 4000, "amp-9.local")]),
        now,
    );
    assert!(run(&mut r, now, now + 3000).is_empty());
}

/// RFC 6762 §8.4: new data is announced again, twice, without probing.
#[test]
fn update_reannounces() {
    let (mut r, now) = live(150);
    let id = r.services().next().unwrap();
    r.update(
        id,
        Some(Txt::new(["txtvers=1", "protovers=2"]).unwrap()),
        None,
        now,
    )
    .unwrap();
    let sent = run(&mut r, now, now + 5000);
    assert!(!sent
        .iter()
        .any(|(_, t)| is_probe_for(&parse(t), &instance())));
    let txts: Vec<u64> = sent
        .iter()
        .filter(|(_, t)| {
            let m = parse(t);
            record(&m.answers, &instance(), TYPE_TXT).is_some_and(|r| {
                r.data == RecordData::Txt(Txt::new(["txtvers=1", "protovers=2"]).unwrap())
            })
        })
        .map(|(at, _)| *at)
        .collect();
    assert_eq!(txts, [now, now + 1000]);
}

#[test]
fn registration_is_checked_and_bounded() {
    let mut limits = ResponderLimits::default();
    limits.max_services = 2;
    let mut r = Responder::new(name("amp-1.local"), 1, limits).unwrap();
    // The type is checked where it is made (RFC 6763 §7).
    assert_eq!(
        ServiceType::new("oca._tcp", "local"),
        Err(ServiceTypeError::BadService)
    );
    assert_eq!(
        ServiceType::new("_oca._sctp", "local"),
        Err(ServiceTypeError::BadService)
    );
    assert_eq!(
        ServiceType::new("_oca._tcp", ""),
        Err(ServiceTypeError::BadDomain)
    );
    assert_eq!(
        oca().with_subtype(&"s".repeat(64)),
        Err(ServiceTypeError::BadSubtype)
    );
    let sub = oca().with_subtype("_amp").unwrap();
    assert_eq!(sub.subtype(), Some("_amp"));
    assert_eq!(sub.name(), &name("_oca._tcp.local"));
    assert_eq!(sub.subtype_name(), Some(&name("_amp._sub._oca._tcp.local")));
    assert_eq!(
        r.register(ServiceSpec::new("", oca(), 1), 0),
        Err(ResponderError::BadInstance)
    );
    assert_eq!(
        r.register(ServiceSpec::new("x".repeat(64), oca(), 1), 0),
        Err(ResponderError::BadInstance)
    );
    let mut big = ServiceSpec::new("x", oca(), 1);
    big.txt = Txt::new(vec![[b'a'; 255]; 6]).unwrap();
    assert_eq!(r.register(big, 0), Err(ResponderError::TxtTooLong));
    r.register(spec("One"), 0).unwrap();
    assert_eq!(r.register(spec("one"), 0), Err(ResponderError::BadInstance));
    r.register(spec("Two"), 0).unwrap();
    assert_eq!(
        r.register(spec("Three"), 0),
        Err(ResponderError::TooManyServices)
    );
    assert!(Responder::new(Name::root(), 1, ResponderLimits::default()).is_err());
}

/// Hostile input: a flood of queries, each for a shared answer from a
/// different asker, holds at most `max_pending` responses; random and
/// mutated bytes never panic.
#[test]
fn query_flood_bounded() {
    let (mut r, now) = live(160);
    let mut limits = ResponderLimits::default();
    limits.max_pending = 4;
    let mut small = Responder::new(name("amp-1.local"), 7, limits).unwrap();
    small.interface_up(IF, &[OUR_IP], 0);
    small.register(spec("Mix"), 0).unwrap();
    run(&mut small, 0, 3000);
    for (index, port) in (0..1000u16).zip(1000..) {
        // Legacy askers, each answered at once by unicast: the queue of
        // transmits holds at most `max_transmits`.
        let mut q = Message::query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]);
        q.id = index;
        small.handle(IF, asker(port), &q.write().unwrap(), now);
        // TC queries from many askers wait 400-500 ms each.
        let mut tc = Message::query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]);
        tc.truncated = true;
        let from = SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(192, 0, 2, (index % 200) as u8 + 1),
            5353,
        ));
        small.handle(IF, from, &tc.write().unwrap(), now);
    }
    let sent = drain(&mut small, now);
    assert!(
        sent.len() <= ResponderLimits::default().max_transmits,
        "{}",
        sent.len()
    );
    assert!(run(&mut small, now, now + 1000).len() <= 4);

    // Bytes from nowhere, and every one-byte change of a real probe.
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..2000 {
        let mut bytes = vec![0u8; (seed % 300) as usize];
        for byte in bytes.iter_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *byte = seed as u8;
        }
        r.handle(IF, asker(5353), &bytes, now);
    }
    let probe = probe_from_other(
        &instance(),
        vec![
            srv(&instance(), 1, "amp-9.local"),
            srv(&instance(), 2, "amp-9.local"),
        ],
    );
    for at in 0..probe.len() {
        for value in [0u8, 1, 0x7f, 0x80, 0xc0, 0xff] {
            let mut bytes = probe.clone();
            bytes[at] = value;
            r.handle(IF, asker(5353), &bytes, now);
            r.handle(IF, asker(40000), &bytes, now);
            bytes[2] |= 0x80;
            r.handle(IF, asker(5353), &bytes, now);
        }
    }
    run(&mut r, now, now + 60_000);
}

/// Two hosts on one simulated link, given the same host name and the
/// same instance name: they settle on two different names of each
/// (RFC 6762 §8.2, §9), and a third party then sees both services.
#[test]
fn two_responders_sim_link_converge() {
    for seed in (200..220).step_by(2) {
        converge(seed);
    }
}

fn converge(seed: u64) {
    let ips = [Ipv4Addr::new(192, 0, 2, 21), Ipv4Addr::new(192, 0, 2, 22)];
    let mut hosts: Vec<Responder> = (0..2).map(|index| responder(seed + index)).collect();
    for (r, ip) in hosts.iter_mut().zip(ips) {
        r.interface_up(IF, &[ip], 0);
        r.register(spec("Mix"), 0).unwrap();
    }
    let mut now = 0;
    let mut steps = 0;
    while now < 20_000 {
        steps += 1;
        assert!(steps < 100_000, "the link never quietened");
        let Some(next) = hosts.iter().filter_map(Responder::next_deadline).min() else {
            break;
        };
        now = now.max(next);
        // Deliver until nothing more is sent at this instant.
        loop {
            let mut sent = Vec::new();
            for (index, r) in hosts.iter_mut().enumerate() {
                for t in drain(r, now) {
                    sent.push((index, t));
                }
            }
            if sent.is_empty() {
                break;
            }
            for (from, t) in sent {
                let source = SocketAddr::V4(SocketAddrV4::new(ips[from], 5353));
                for (index, r) in hosts.iter_mut().enumerate() {
                    // Multicast reaches every host, the sender included
                    // (the loop-back a socket has on by default).
                    let to_it = t.to == group()
                        || t.to == SocketAddr::V4(SocketAddrV4::new(ips[index], 5353));
                    if to_it {
                        r.handle(IF, source, &t.bytes, now);
                    }
                }
            }
        }
    }
    // Quiet: every name settled, nothing more to send.
    assert!(
        hosts.iter().all(|r| r.next_deadline().is_none()),
        "seed {seed}: still busy at {now} ms"
    );
    // Measured: 3.6 to 3.9 s for these seeds.
    assert!(now < 10_000, "seed {seed}: quiet only after {now} ms");
    let host_names: Vec<Name> = hosts.iter().map(|r| r.host().clone()).collect();
    assert_ne!(host_names[0], host_names[1]);
    let instances: Vec<String> = hosts
        .iter()
        .map(|r| r.instance(r.services().next().unwrap()).unwrap())
        .collect();
    assert_ne!(instances[0], instances[1], "seed {seed}: {instances:?}");
    assert!(instances.contains(&"Mix".to_string()));
    assert!(instances.contains(&"Mix (2)".to_string()));

    // A third party asks: each host answers with its own instance.
    let mut found = Vec::new();
    for r in hosts.iter_mut() {
        events(r);
        r.handle(
            IF,
            asker(5353),
            &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
            now + 10_000,
        );
        for (_, t) in run(r, now + 10_000, now + 11_000) {
            for a in parse(&t).answers {
                if let RecordData::Ptr(target) = a.data {
                    found.push(target.to_string());
                }
            }
        }
    }
    found.sort();
    assert_eq!(
        found,
        ["Mix (2)._oca._tcp.local", "Mix._oca._tcp.local"],
        "seed {seed}: {host_names:?}"
    );
}

/// An interface that goes down is no longer served, and what waited to
/// go there is dropped; unknown ids are refused.
#[test]
fn interface_down_and_unknown_ids() {
    let (mut r, now) = live(170);
    let id = r.services().next().unwrap();
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
        now,
    );
    r.interface_down(IF);
    assert_eq!(r.next_deadline(), None);
    assert!(drain(&mut r, now + 1000).is_empty());
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
        now + 2000,
    );
    assert!(run(&mut r, now + 2000, now + 3000).is_empty());
    // Up again: probed afresh there.
    assert!(r.interface_up(IF, &[OUR_IP], now + 4000));
    let sent = run(&mut r, now + 4000, now + 7000);
    assert!(sent
        .iter()
        .any(|(_, t)| is_probe_for(&parse(t), &instance())));
    assert!(r.withdraw(id, now + 8000));
    assert_eq!(
        r.update(id, None, Some(1), now + 8000),
        Err(ResponderError::UnknownService)
    );
    assert!(!r.withdraw(id, now + 8000));
    assert_eq!(r.instance(id), None);
}

/// RFC 6762 §14: with two interfaces bridged, each hears what the other
/// sends, our own records with the other interface's address among
/// them. That is no conflict: nothing is renamed.
#[test]
fn bridged_interfaces_hear_themselves_without_conflict() {
    let ips = [OUR_IP, Ipv4Addr::new(198, 51, 100, 10)];
    let mut r = responder(180);
    r.interface_up(IfIndex(1), &[ips[0]], 0);
    r.interface_up(IfIndex(2), &[ips[1]], 0);
    r.register(spec("Mix"), 0).unwrap();
    let mut now = 0;
    for _ in 0..1000 {
        let Some(next) = r.next_deadline() else {
            break;
        };
        now = now.max(next);
        for t in drain(&mut r, now) {
            let from = ips[(t.interface.0 - 1) as usize];
            let source = SocketAddr::V4(SocketAddrV4::new(from, 5353));
            for interface in [IfIndex(1), IfIndex(2)] {
                r.handle(interface, source, &t.bytes, now);
            }
        }
    }
    assert!(r.next_deadline().is_none(), "still busy at {now}");
    assert_eq!(r.host(), &name("amp-1.local"));
    let id = r.services().next().unwrap();
    assert_eq!(r.instance(id).as_deref(), Some("Mix"));
    assert_eq!(
        events(&mut r),
        [ResponderEvent::Live {
            id,
            instance: "Mix".into()
        }]
    );
}
