// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The responder, driven as the socket thread will drive it: packets in
//! through `handle`, packets out through `poll_transmit`, time simulated
//! in milliseconds. Each test names the rule of RFC 6762 or RFC 6763 it
//! checks.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use paradiso_dns::responder::{
    Responder, ResponderError, ResponderEvent, ResponderLimits, ServiceSpec, HOST_TTL, SERVICE_TTL,
};
use paradiso_dns::sd::{IfIndex, ServiceType, Transmit};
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

/// Where our own multicast comes back from: our address, port 5353.
fn ourselves() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(OUR_IP, 5353))
}

/// Every transmit due at `now`. Each multicast one is heard back at
/// once on its interface, as a real socket hears its own multicast
/// (`IP_MULTICAST_LOOP` is on by default); [`drain_alone`] is the switch
/// for the few tests that must not.
fn drain(r: &mut Responder, now: u64) -> Vec<Transmit> {
    drain_with(r, now, true)
}

/// Every transmit due at `now`, none heard back.
fn drain_alone(r: &mut Responder, now: u64) -> Vec<Transmit> {
    drain_with(r, now, false)
}

fn drain_with(r: &mut Responder, now: u64, loopback: bool) -> Vec<Transmit> {
    let mut out = Vec::new();
    while let Some(t) = r.poll_transmit(now) {
        assert!(out.len() < 100_000, "our own packets feed on themselves");
        if loopback && t.to == group() {
            r.handle(t.interface, ourselves(), &t.bytes, now);
        }
        out.push(t);
    }
    out
}

/// Runs the responder from `from` to `until`, at each deadline, and
/// returns what it sent, with the time; its own multicast heard back.
fn run(r: &mut Responder, from: u64, until: u64) -> Vec<(u64, Transmit)> {
    run_with(r, from, until, true)
}

fn run_with(r: &mut Responder, from: u64, until: u64, loopback: bool) -> Vec<(u64, Transmit)> {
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
        for t in drain_with(r, now, loopback) {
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

        // Nothing announced before the last probe's 250 ms are up, nor
        // before the host name it names is won.
        let host_first = sent
            .iter()
            .find(|(_, t)| is_probe_for(&parse(t), &name("amp-1.local")))
            .map(|(at, _)| *at)
            .unwrap();
        let announced: Vec<u64> = sent
            .iter()
            .filter(|(_, t)| has_answer(&parse(t), &instance(), TYPE_SRV))
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(announced.first(), Some(&(first.max(host_first) + 750)));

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
    // And once more, 250 ms later (see goodbye_twice_and_never_lost).
    let again = run(&mut r, now, now + 1000);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].0, now + 250);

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
    // RFC 6763 §7: the protocol label is `_tcp` or `_udp`. `sd` lets the
    // browser look for anything; the responder publishes only these.
    let sctp = ServiceType::new("_oca._sctp", "local").unwrap();
    assert_eq!(
        r.register(ServiceSpec::new("Mix", sctp, 1), 0),
        Err(ResponderError::BadServiceType)
    );
    let udp = ServiceType::new("_oca._UDP", "local").unwrap();
    assert!(r.register(ServiceSpec::new("Mix", udp, 1), 0).is_ok());
    let id = r.services().next().unwrap();
    assert!(r.withdraw(id, 0));
    // The type's own rules are `sd`'s.
    assert!(ServiceType::new("oca._tcp", "local").is_err());
    assert!(ServiceType::new("_oca._tcp", "").is_err());
    assert!(oca().with_subtype(&"s".repeat(64)).is_err());
    // A type with no room under it for the longest name a rename makes.
    // "Mix" fits under it (247 bytes); "Mix (4294967295)" would not.
    let domain = [
        &"d".repeat(63)[..],
        &"d".repeat(63),
        &"d".repeat(63),
        &"e".repeat(40),
    ]
    .join(".");
    let crowded = ServiceType::new("_oca._tcp", &domain).unwrap();
    assert!(Name::instance("Mix", crowded.instance_parent()).is_ok());
    assert_eq!(
        r.register(ServiceSpec::new("Mix", crowded, 1), 0),
        Err(ResponderError::BadInstance)
    );
    let sub = oca().with_subtype("_amp").unwrap();
    assert_eq!(sub.subtype(), Some("_amp"));
    assert_eq!(sub.instance_parent(), &name("_oca._tcp.local"));
    assert_eq!(sub.browse_name(), &name("_amp._sub._oca._tcp.local"));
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

/// What one run of the simulated link left.
struct Outcome {
    hosts: Vec<Responder>,
    /// When the last packet went or arrived.
    quiet_at: u64,
    /// Every SRV target each host sent in a response, answers or
    /// additionals (probes propose SRV records too, and may: §8.1).
    srv_sent: Vec<(usize, Name)>,
}

/// Two hosts on one link, both given host name `amp-1.local` and
/// instance "Mix", from time 0. Each packet to another host arrives
/// after 0 to `latency` ms and is lost with `loss_percent` chance;
/// multicast loops back to its sender at once (the socket default).
fn simulate(seed: u64, latency: u64, loss_percent: u64) -> Outcome {
    let ips = [Ipv4Addr::new(192, 0, 2, 21), Ipv4Addr::new(192, 0, 2, 22)];
    let mut hosts: Vec<Responder> = (0..2).map(|index| responder(seed * 2 + index)).collect();
    for (r, ip) in hosts.iter_mut().zip(ips) {
        r.interface_up(IF, &[ip], 0);
        let mut service = spec("Mix");
        // Odd seeds: no TXT strings (one empty string on the wire).
        if seed % 2 == 1 {
            service.txt = Txt::default();
        }
        r.register(service, 0).unwrap();
    }
    let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut random = move |below: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % below
    };
    // (arrives at, to host, from host, bytes)
    let mut in_flight: Vec<(u64, usize, usize, Vec<u8>)> = Vec::new();
    let mut srv_sent = Vec::new();
    let mut now = 0;
    let mut quiet_at = 0;
    for _ in 0..1_000_000 {
        let next = hosts
            .iter()
            .filter_map(Responder::next_deadline)
            .chain(in_flight.iter().map(|f| f.0))
            .min();
        let Some(next) = next else {
            break;
        };
        assert!(next < 600_000, "seed {seed}: the link is busy at {next} ms");
        now = now.max(next);
        let (due, later): (Vec<_>, Vec<_>) = in_flight.into_iter().partition(|f| f.0 <= now);
        in_flight = later;
        for (_, to, from, bytes) in due {
            let source = SocketAddr::V4(SocketAddrV4::new(ips[from], 5353));
            hosts[to].handle(IF, source, &bytes, now);
            quiet_at = now;
        }
        for (from, r) in hosts.iter_mut().enumerate() {
            for t in drain_alone(r, now) {
                quiet_at = now;
                let m = parse(&t);
                if m.response {
                    for record in m.answers.iter().chain(&m.additionals) {
                        if let RecordData::Srv { target, .. } = &record.data {
                            srv_sent.push((from, target.clone()));
                        }
                    }
                }
                for (to, ip) in ips.iter().enumerate() {
                    let addressed =
                        t.to == group() || t.to == SocketAddr::V4(SocketAddrV4::new(*ip, 5353));
                    if !addressed {
                        continue;
                    }
                    if to == from {
                        in_flight.push((now, to, from, t.bytes.clone()));
                    } else if random(100) >= loss_percent {
                        in_flight.push((now + random(latency + 1), to, from, t.bytes.clone()));
                    }
                }
            }
        }
    }
    Outcome {
        hosts,
        quiet_at,
        srv_sent,
    }
}

/// Checks the hosts settled on two host names and the instance names
/// "Mix" and "Mix (2)", and that a third party asking sees both.
fn settled(seed: u64, outcome: &mut Outcome) {
    let hosts = &mut outcome.hosts;
    assert!(
        hosts.iter().all(|r| r.next_deadline().is_none()),
        "seed {seed}: not quiet"
    );
    let host_names: Vec<Name> = hosts.iter().map(|r| r.host().clone()).collect();
    assert_ne!(host_names[0], host_names[1], "seed {seed}");
    let mut instances: Vec<String> = hosts
        .iter()
        .map(|r| r.instance(r.services().next().unwrap()).unwrap())
        .collect();
    instances.sort();
    assert_eq!(instances, ["Mix", "Mix (2)"], "seed {seed}");
    let mut found = Vec::new();
    let at = outcome.quiet_at + 10_000;
    for r in hosts.iter_mut() {
        events(r);
        r.handle(
            IF,
            asker(5353),
            &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
            at,
        );
        for (_, t) in run(r, at, at + 1000) {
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
        "seed {seed}"
    );
}

/// Two hosts on one simulated link, given the same host name and the
/// same instance name, with 0 to 50 ms of latency and 10 % loss: they
/// settle on two different names of each (RFC 6762 §8.2, §9), within a
/// bound, over 200 seed pairs.
#[test]
fn two_responders_sim_link_converge() {
    let mut slowest = 0;
    for seed in 0..200 {
        let mut outcome = simulate(seed, 50, 10);
        settled(seed, &mut outcome);
        slowest = slowest.max(outcome.quiet_at);
    }
    eprintln!("200 seed pairs settled; the slowest after {slowest} ms");
    // Measured: see the bound's comment.
    assert!(slowest < SETTLE_BOUND, "slowest settled after {slowest} ms");
}

/// The bound on settling: the slowest of the 200 measured settled after
/// 6405 ms (own multicast heard back; odd seeds with an empty TXT);
/// about twice that, for margin.
const SETTLE_BOUND: u64 = 12_000;

/// No host ever answers with an SRV naming a host name that the other
/// host ends up owning: a service waits for its host name to be won
/// before anything names it (200 seed pairs, 0 to 50 ms latency).
#[test]
fn no_srv_names_a_host_name_won_by_another() {
    for seed in 0..200 {
        let mut outcome = simulate(seed + 1000, 50, 0);
        settled(seed, &mut outcome);
        let owners: Vec<Name> = outcome.hosts.iter().map(|r| r.host().clone()).collect();
        for (from, target) in &outcome.srv_sent {
            let other = &owners[1 - from];
            assert_ne!(
                target, other,
                "seed {seed}: host {from} sent an SRV naming {target}, which the other host owns"
            );
        }
    }
    // With 10 % loss a lost probe can leave both hosts thinking they won,
    // and no rule can stop that; measured, not asserted.
    let mut broken = 0;
    for seed in 0..200 {
        let outcome = simulate(seed + 2000, 50, 10);
        let owners: Vec<Name> = outcome.hosts.iter().map(|r| r.host().clone()).collect();
        if outcome
            .srv_sent
            .iter()
            .any(|(from, target)| *target == owners[1 - from])
        {
            broken += 1;
        }
    }
    eprintln!("with 10 % loss, {broken} of 200 seed pairs sent an SRV naming the other's name");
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

// Fix round 1.

/// Limits that cannot work are refused; a legacy reply never needs more
/// room than the smallest message allowed (512 bytes).
#[test]
fn limits_that_cannot_work_are_refused() {
    let host = || name("amp-1.local");
    for change in [
        |l: &mut ResponderLimits| l.max_message_len = 400,
        |l: &mut ResponderLimits| l.max_message_len = 511,
        |l: &mut ResponderLimits| l.max_message_len = 9001,
        |l: &mut ResponderLimits| l.max_interfaces = 0,
        |l: &mut ResponderLimits| l.max_addresses = 0,
        |l: &mut ResponderLimits| l.max_transmits = 0,
        |l: &mut ResponderLimits| l.max_events = 0,
        |l: &mut ResponderLimits| l.max_txt_len = 1200,
    ] {
        let mut limits = ResponderLimits::default();
        change(&mut limits);
        if limits.max_txt_len == 1200 {
            // A TXT of 1200 bytes is allowed only with room for it: at
            // 512 bytes a message it is not.
            limits.max_message_len = 512;
        }
        assert_eq!(
            Responder::new(host(), 1, limits.clone()).err(),
            Some(ResponderError::BadLimits),
            "{limits:?}"
        );
    }
    // At the smallest allowed, a legacy query is answered (it panicked
    // with a message limit under 512).
    let mut limits = ResponderLimits::default();
    limits.max_message_len = 512;
    limits.max_txt_len = 200;
    let mut r = Responder::new(host(), 1, limits).unwrap();
    r.interface_up(IF, &[OUR_IP], 0);
    r.register(spec("Mix"), 0).unwrap();
    run(&mut r, 0, 3000);
    let legacy = query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]);
    r.handle(IF, asker(40000), &legacy, 3000);
    let sent = drain(&mut r, 3000);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].bytes.len() <= 512);
    // The documented small configuration is accepted.
    assert!(Responder::new(host(), 1, ResponderLimits::small()).is_ok());
}

/// Time near the end of `u64` saturates rather than overflowing; time
/// that goes backwards does no harm.
#[test]
fn time_at_the_end_saturates() {
    for start in [u64::MAX - 1, u64::MAX - 300, u64::MAX] {
        let mut r = responder(1);
        r.interface_up(IF, &[OUR_IP], start);
        let id = r.register(spec("Mix"), start).unwrap();
        let mut now = start;
        for _ in 0..50 {
            let Some(next) = r.next_deadline() else {
                break;
            };
            now = now.max(next);
            drain(&mut r, now);
        }
        r.handle(
            IF,
            asker(5353),
            &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
            now,
        );
        r.handle(
            IF,
            asker(5353),
            &response_from_other(vec![srv(&instance(), 1, "amp-9.local")]),
            now,
        );
        r.handle(
            IF,
            asker(5353),
            &probe_from_other(&name("amp-1.local"), vec![srv(&instance(), 1, "x.local")]),
            now,
        );
        r.handle(
            IF,
            asker(40000),
            &query(vec![Question::new(instance(), TYPE_SRV)]),
            now,
        );
        drain(&mut r, u64::MAX);
        r.update(id, None, Some(2), u64::MAX).unwrap();
        drain(&mut r, u64::MAX);
        // Backwards.
        r.handle(
            IF,
            asker(5353),
            &response_from_other(vec![srv(&instance(), 1, "amp-9.local")]),
            0,
        );
        drain(&mut r, 0);
        r.withdraw(id, 5);
        drain(&mut r, 5);
        r.shutdown(u64::MAX);
        drain(&mut r, u64::MAX);
    }
}

/// RFC 6762 §8.1 under a sustained attack: another host answers every
/// probe for ten minutes. After the first fifteen conflicts each probe
/// attempt waits at least five seconds, so at most 12 probes a minute,
/// and while it stays that slow, a rename is not reported for each
/// name never made live.
#[test]
fn sustained_conflicts_stay_slow() {
    let mut r = responder(300);
    r.interface_up(IF, &[OUR_IP], 0);
    let id = r.register(spec("Mix"), 0).unwrap();
    let mut probes: Vec<u64> = Vec::new();
    let mut now = 0;
    while now < 600_000 {
        let Some(next) = r.next_deadline() else {
            break;
        };
        now = next;
        for t in drain(&mut r, now) {
            let m = parse(&t);
            let probed: Vec<Name> = m
                .questions
                .iter()
                .filter(|q| !m.response && q.name.is_instance_of(&name("_oca._tcp.local")))
                .map(|q| q.name.clone())
                .collect();
            for owner in probed {
                probes.push(now);
                r.handle(
                    IF,
                    asker(5353),
                    &response_from_other(vec![srv(&owner, 1, "amp-9.local")]),
                    now,
                );
            }
        }
    }
    assert!(probes.len() > 15, "{probes:?}");
    let after = probes[15];
    let mut per_minute = std::collections::BTreeMap::new();
    for at in probes.iter().filter(|&&at| at >= after) {
        *per_minute.entry((at - after) / 60_000).or_insert(0) += 1;
    }
    let most = per_minute.values().copied().max().unwrap();
    assert!(most <= 12, "{per_minute:?}");
    let renamed = events(&mut r)
        .iter()
        .filter(|e| matches!(e, ResponderEvent::Renamed { .. }))
        .count();
    assert!(renamed <= 15, "{renamed} renames reported");
    // The name keeps moving on, and is what `instance` says.
    assert_ne!(r.instance(id).as_deref(), Some("Mix"));
    eprintln!(
        "attack: {} probes in 10 min, {most} at most a minute after the first 15, {renamed} renames reported",
        probes.len()
    );
}

/// The unicast budget: 1000 spoofed queries in one second make at most
/// the budget, in packets and bytes, on each of the three unicast paths
/// (legacy replies, QU answers, QU probe defences), whether from one
/// victim or from a thousand addresses.
#[test]
fn unicast_budget_holds_on_each_path() {
    let limits = ResponderLimits::default();
    let victim = |index: u16, many: bool, port: u16| {
        let address = if many {
            Ipv4Addr::new(198, 51, (index >> 8) as u8, index as u8)
        } else {
            Ipv4Addr::new(198, 51, 100, 99)
        };
        SocketAddr::V4(SocketAddrV4::new(address, port))
    };
    let mut legacy = Message::query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]);
    legacy.edns = Some(paradiso_dns::Edns::new(9000));
    let legacy = legacy.write().unwrap();
    let mut qu = Question::new(instance(), TYPE_SRV);
    qu.unicast_response = true;
    let qu = query(vec![qu]);
    let mut probe = Message::query(vec![{
        let mut q = Question::new(name("amp-1.local"), TYPE_ANY);
        q.unicast_response = true;
        q
    }]);
    probe.authorities = vec![Record::new(
        name("amp-1.local"),
        HOST_TTL,
        RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
    )];
    let probe = probe.write().unwrap();
    for (path, bytes, port) in [
        ("legacy", &legacy, 40000),
        ("QU", &qu, 5353),
        ("probe", &probe, 5353),
    ] {
        for many in [false, true] {
            let (mut r, now) = live(400);
            let mut unicast = Vec::new();
            let mut multicast = 0;
            for index in 0..1000u16 {
                let at = now + index as u64;
                r.handle(IF, victim(index, many, port), bytes, at);
                for t in drain(&mut r, at) {
                    if t.to == group() {
                        multicast += 1;
                    } else {
                        unicast.push(t.bytes.len());
                    }
                }
            }
            for (_, t) in run(&mut r, now + 1000, now + 1000) {
                if t.to != group() {
                    unicast.push(t.bytes.len());
                }
            }
            // In one second: the burst and one second of refill.
            let most = if many {
                (limits.unicast_burst + limits.unicast_rate) as usize
            } else {
                2 * limits.unicast_per_destination as usize
            };
            let total: usize = unicast.iter().sum();
            assert!(
                unicast.len() <= most,
                "{path}, many {many}: {} packets",
                unicast.len()
            );
            let size = if path == "legacy" {
                512
            } else {
                limits.max_message_len
            };
            assert!(unicast.iter().all(|&b| b <= size), "{path}: {unicast:?}");
            // A refused QU answer is not multicast instead beyond the
            // multicast limits: once a second, or every 250 ms defending.
            assert!(
                multicast <= 5,
                "{path}, many {many}: {multicast} multicasts"
            );
            assert!(r.dropped().unicast > 0, "{path}, many {many}");
            eprintln!(
                "{path}, many {many}: {} unicast packets, {total} bytes, {multicast} multicast",
                unicast.len()
            );
        }
    }
}

/// Events are not lost silently: with the queue full, a later rename of
/// the same name replaces the earlier one undelivered, and anything that
/// still cannot be kept is counted and reported once, so the application
/// can read the state again.
#[test]
fn full_event_queue_coalesces_and_says_so() {
    let mut limits = ResponderLimits::default();
    limits.max_events = 1;
    let mut r = Responder::new(name("amp-1.local"), 500, limits).unwrap();
    r.interface_up(IF, &[OUR_IP], 0);
    r.register(spec("Mix"), 0).unwrap();
    let host_probe = |r: &mut Responder, now: &mut u64, owner: &Name| loop {
        *now = r.next_deadline().unwrap();
        if drain(r, *now)
            .iter()
            .any(|t| is_probe_for(&parse(t), owner))
        {
            break;
        }
    };
    let mut now = 0;
    for _ in 0..2 {
        let host = r.host().clone();
        host_probe(&mut r, &mut now, &host);
        r.handle(
            IF,
            asker(5353),
            &response_from_other(vec![Record::new(
                host.clone(),
                HOST_TTL,
                RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
            )]),
            now,
        );
    }
    host_probe(&mut r, &mut now, &instance());
    r.handle(
        IF,
        asker(5353),
        &response_from_other(vec![srv(&instance(), 1, "amp-9.local")]),
        now,
    );
    let got = events(&mut r);
    assert_eq!(
        got,
        [
            ResponderEvent::HostRenamed {
                from: name("amp-1.local"),
                to: name("amp-1-3.local")
            },
            ResponderEvent::EventsDropped
        ]
    );
    assert_eq!(r.host(), &name("amp-1-3.local"));
    assert_eq!(r.dropped().events, 1);
}

/// RFC 6762 §6: a name is defended at once, but multicast at most every
/// 250 ms however fast the probes come.
#[test]
fn defence_waits_250ms_between_multicasts() {
    let (mut r, now) = live(600);
    let host = name("amp-1.local");
    let theirs = || {
        probe_from_other(
            &host,
            vec![Record::new(
                host.clone(),
                HOST_TTL,
                RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
            )],
        )
    };
    r.handle(IF, asker(5353), &theirs(), now + 1000);
    assert_eq!(drain(&mut r, now + 1000).len(), 1);
    r.handle(IF, asker(5353), &theirs(), now + 1100);
    assert!(drain(&mut r, now + 1100).is_empty());
    assert_eq!(r.next_deadline(), Some(now + 1250));
    let sent = drain(&mut r, now + 1250);
    assert_eq!(sent.len(), 1);
    assert!(has_answer(&parse(&sent[0]), &host, TYPE_A));
}

/// RFC 6762 §5.4: a QU question is answered by unicast if the record
/// was multicast within a quarter of its TTL, and by multicast if not.
#[test]
fn qu_answered_by_unicast_within_a_quarter_ttl() {
    let (mut r, now) = live(610);
    let mut qu = Question::new(instance(), TYPE_SRV);
    qu.unicast_response = true;
    let ask = query(vec![qu]);
    // The SRV was announced at most 3 s ago: well within 30 s.
    r.handle(IF, asker(5353), &ask, now);
    let sent = drain(&mut r, now);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, asker(5353));
    // 30 s after the last multicast: multicast again.
    let later = now + HOST_TTL as u64 * 1000 / 4;
    r.handle(IF, asker(5353), &ask, later);
    let sent = drain(&mut r, later);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, group());
    // And then within the quarter again: unicast.
    r.handle(IF, asker(5353), &ask, later + 1);
    assert_eq!(drain(&mut r, later + 1)[0].to, asker(5353));
}

/// RFC 6762 §10.1: a goodbye goes twice, 250 ms apart, and one that
/// cannot be queued is sent later rather than lost.
#[test]
fn goodbye_twice_and_never_lost() {
    let (mut r, now) = live(620);
    let id = r.services().next().unwrap();
    r.withdraw(id, now);
    let sent = run(&mut r, now, now + 5000);
    let goodbyes: Vec<u64> = sent
        .iter()
        .filter(|(_, t)| {
            let m = parse(t);
            record(&m.answers, &instance(), TYPE_SRV).is_some_and(|r| r.ttl == 0)
        })
        .map(|(at, _)| *at)
        .collect();
    assert_eq!(goodbyes, [now, now + 250]);

    // A queue of one, already full: the goodbye waits its turn.
    let mut limits = ResponderLimits::default();
    limits.max_transmits = 1;
    let mut r = Responder::new(name("amp-1.local"), 621, limits).unwrap();
    r.interface_up(IF, &[OUR_IP], 0);
    let id = r.register(spec("Mix"), 0).unwrap();
    run(&mut r, 0, 3000);
    r.handle(
        IF,
        asker(40000),
        &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
        3000,
    );
    r.withdraw(id, 3000);
    let sent = run(&mut r, 3000, 8000);
    let goodbyes = sent
        .iter()
        .filter(|(_, t)| {
            let m = parse(t);
            record(&m.answers, &instance(), TYPE_SRV).is_some_and(|r| r.ttl == 0)
        })
        .count();
    assert_eq!(goodbyes, 2);
    assert_eq!(r.dropped().goodbyes, 0);

    // A queue of one and two interfaces: each call makes progress, and
    // a drain ends.
    let mut limits = ResponderLimits::default();
    limits.max_transmits = 1;
    let mut r = Responder::new(name("amp-1.local"), 622, limits).unwrap();
    r.interface_up(IfIndex(1), &[OUR_IP], 0);
    r.interface_up(IfIndex(2), &[Ipv4Addr::new(198, 51, 100, 10)], 0);
    let id = r.register(spec("Mix"), 0).unwrap();
    run(&mut r, 0, 3000);
    r.withdraw(id, 3000);
    let mut sent = 0;
    for _ in 0..100 {
        if r.poll_transmit(3000).is_none() {
            break;
        }
        sent += 1;
    }
    assert_eq!(sent, 2, "one goodbye per interface, then nothing");
    assert_eq!(run(&mut r, 3000, 8000).len(), 2);
}

/// `shutdown` says goodbye for every service and for the host's
/// addresses, on every interface, twice; then nothing more is sent or
/// answered.
#[test]
fn shutdown_says_goodbye_for_everything() {
    let mut r = responder(630);
    r.interface_up(IfIndex(1), &[OUR_IP], 0);
    r.interface_up(IfIndex(2), &[Ipv4Addr::new(198, 51, 100, 10)], 0);
    r.register(spec("Mix"), 0).unwrap();
    r.register(spec("Other"), 0).unwrap();
    run(&mut r, 0, 3000);
    r.shutdown(3000);
    let sent = run(&mut r, 3000, 10_000);
    for interface in [IfIndex(1), IfIndex(2)] {
        let goodbye = |owner: &Name, record_type: u16| {
            sent.iter()
                .filter(|(_, t)| t.interface == interface)
                .filter(|(_, t)| {
                    record(&parse(t).answers, owner, record_type).is_some_and(|r| r.ttl == 0)
                })
                .count()
        };
        assert_eq!(goodbye(&instance(), TYPE_SRV), 2, "{interface:?}");
        assert_eq!(goodbye(&name("Other._oca._tcp.local"), TYPE_SRV), 2);
        assert_eq!(goodbye(&name("amp-1.local"), TYPE_A), 2);
        // Each service withdrawn was the last of its type: both carry it.
        assert!(goodbye(&name("_services._dns-sd._udp.local"), TYPE_PTR) >= 2);
    }
    assert_eq!(r.next_deadline(), None);
    r.handle(
        IF,
        asker(5353),
        &query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]),
        20_000,
    );
    assert!(run(&mut r, 20_000, 30_000).is_empty());
}

// Fix round 2.

/// The unicast budget counts packets, not replies: 1000 spoofed sources
/// each ask, by QU, for ANY of 32 instances with TXT of 1300 bytes, all
/// within a second. At most the burst and one second of refill go, in
/// packets, and in bytes at most that many full messages.
#[test]
fn unicast_budget_counts_packets() {
    let limits = ResponderLimits::default();
    let mut r = responder(700);
    r.interface_up(IF, &[OUR_IP], 0);
    let long = Txt::new((0..5).map(|_| vec![b'a'; 255]).chain([vec![b'b'; 19]])).unwrap();
    let mut instances = Vec::new();
    for n in 0..32 {
        let mut spec = spec(&format!("Mix {n}"));
        spec.txt = long.clone();
        r.register(spec, 0).unwrap();
        instances.push(name(&format!("Mix {n}._oca._tcp.local")));
    }
    run(&mut r, 0, 5000);
    let now = 5000;
    let ask = query(
        instances
            .iter()
            .map(|i| {
                let mut q = Question::new(i.clone(), TYPE_ANY);
                q.unicast_response = true;
                q
            })
            .collect(),
    );
    let (mut packets, mut bytes) = (0usize, 0usize);
    for index in 0..1000u32 {
        let from = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(0xc633_6400 + index), 5353));
        let at = now + index as u64;
        r.handle(IF, from, &ask, at);
        for t in drain(&mut r, at) {
            if t.to != group() {
                packets += 1;
                bytes += t.bytes.len();
            }
        }
    }
    for (_, t) in run(&mut r, now + 1000, now + 1000) {
        if t.to != group() {
            packets += 1;
            bytes += t.bytes.len();
        }
    }
    let most = (limits.unicast_burst + limits.unicast_rate) as usize;
    eprintln!("1000 spoofed QU ANY x 32: {packets} unicast packets, {bytes} bytes");
    assert!(packets <= most, "{packets} packets");
    assert!(bytes <= most * limits.max_message_len, "{bytes} bytes");
    assert!(r.dropped().unicast > 0);
}

/// What one attack on the host name left.
struct Attack {
    /// Fractions of the queries whose reply held the host's A (for the
    /// current host name), the PTR, the TXT and the SRV (the SRV counted
    /// only while the host name is unchanged).
    answered: [f64; 4],
    /// When we probed the host name.
    probes: Vec<u64>,
    /// When we multicast a response.
    multicast: Vec<u64>,
    renamed: bool,
}

/// One attack on the host name: a conflicting A record every `period`
/// ms for `length` ms, with a legacy query every 100 ms for the host's
/// A, the PTR, the TXT and the SRV.
fn host_attack(seed: u64, period: u64, length: u64) -> Attack {
    let (mut r, start) = live(seed);
    let host = name("amp-1.local");
    let conflict = response_from_other(vec![Record::new(
        host.clone(),
        HOST_TTL,
        RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
    )]);
    let mut counts = [0u32; 4];
    let (mut asked, mut asked_same) = (0u32, 0u32);
    let mut probes = Vec::new();
    let mut multicast = Vec::new();
    let note = |sent: &[(u64, Transmit)], probes: &mut Vec<u64>, multicast: &mut Vec<u64>| {
        for (at, t) in sent {
            let m = parse(t);
            if is_probe_for(&m, &host) {
                probes.push(*at);
            }
            if m.response && t.to == group() {
                multicast.push(*at);
            }
        }
    };
    let mut now = start;
    let mut step = 0u64;
    while now < start + length {
        let next = now + 100;
        let sent = run(&mut r, now, next - 1);
        note(&sent, &mut probes, &mut multicast);
        now = next;
        step += 1;
        if (now - start) % period == 0 {
            r.handle(IF, asker(5353), &conflict, now);
        }
        let from = SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(198, 51, (step % 2) as u8 + 100, (step / 2 % 250) as u8),
            40000,
        ));
        let current = r.host().clone();
        let ask = query(vec![
            Question::new(current.clone(), TYPE_A),
            Question::new(name("_oca._tcp.local"), TYPE_PTR),
            Question::new(instance(), TYPE_TXT),
            Question::new(instance(), TYPE_SRV),
        ]);
        r.handle(IF, from, &ask, now);
        let same = current == host;
        let sent: Vec<(u64, Transmit)> = drain(&mut r, now).into_iter().map(|t| (now, t)).collect();
        note(&sent, &mut probes, &mut multicast);
        let reply = sent
            .iter()
            .find(|(_, t)| t.to == from)
            .map(|(_, t)| parse(t));
        asked += 1;
        asked_same += u32::from(same);
        if let Some(m) = reply {
            counts[0] += u32::from(has_answer(&m, &current, TYPE_A));
            counts[1] += u32::from(has_answer(&m, &name("_oca._tcp.local"), TYPE_PTR));
            counts[2] += u32::from(has_answer(&m, &instance(), TYPE_TXT));
            if same {
                counts[3] += u32::from(has_answer(&m, &instance(), TYPE_SRV));
            }
        }
    }
    let fraction = |n: u32, of: u32| if of == 0 { 1.0 } else { n as f64 / of as f64 };
    Attack {
        answered: [
            fraction(counts[0], asked),
            fraction(counts[1], asked),
            fraction(counts[2], asked),
            fraction(counts[3], asked_same),
        ],
        probes,
        multicast,
        renamed: *r.host() != host,
    }
}

/// The most in any minute counted from `start`, from minute `from` on.
fn most_a_minute(times: &[u64], start: u64, from: u64) -> usize {
    let mut per_minute = std::collections::BTreeMap::new();
    for at in times {
        *per_minute
            .entry(at.saturating_sub(start) / 60_000)
            .or_insert(0) += 1;
    }
    per_minute
        .iter()
        .filter(|(minute, _)| **minute >= from)
        .map(|(_, count)| *count)
        .max()
        .unwrap_or(0)
}

/// RFC 6762 §9: a conflict for the host name sends it back to probing,
/// but its services keep answering: PTR and TXT always, the SRV too
/// while the host name stays the same (its target is unchanged).
#[test]
fn host_conflicts_keep_services_answered() {
    for period in [1000, 2000, 5000, 10_000] {
        let attack = host_attack(710, period, 60_000);
        let [_, ptr, txt, srv] = attack.answered;
        assert_eq!(ptr, 1.0, "{period}");
        assert_eq!(txt, 1.0, "{period}");
        assert!(srv >= 0.95, "{period}: SRV {srv}");
    }
}

/// A name we hold is defended while it is checked again (a stated
/// departure from RFC 6762 §9): a spoofed conflict for the host name
/// every second, every 10 s or every 10.5 s, for ten minutes, leaves the
/// host's address answered at least 99 % of the time and its services
/// always; the checks are paced to one each 5 s at most (3 probes), and
/// their re-announcements likewise.
#[test]
fn live_host_defended_under_blind_attack() {
    for period in [1000, 2000, 5000, 10_000, 10_500] {
        let attack = host_attack(750, period, 600_000);
        let [a, ptr, txt, srv] = attack.answered;
        let start = attack.probes.first().copied().unwrap_or(0);
        let probes = most_a_minute(&attack.probes, start, 0);
        let multicast = most_a_minute(&attack.multicast, start, 0);
        eprintln!(
            "conflict every {period} ms for 10 min: A {:.1} %, PTR {:.0} %, TXT {:.0} %, SRV {:.0} %, \
             {} probes (at most {probes} a minute), {} multicast (at most {multicast} a minute), renamed {}",
            a * 100.0,
            ptr * 100.0,
            txt * 100.0,
            srv * 100.0,
            attack.probes.len(),
            attack.multicast.len(),
            attack.renamed
        );
        for (what, fraction) in [("A", a), ("PTR", ptr), ("TXT", txt), ("SRV", srv)] {
            assert!(fraction >= 0.99, "{period}: {what} {fraction}");
        }
        assert!(probes <= 36, "{period}: {probes} probes a minute");
        assert!(multicast <= 13, "{period}: {multicast} multicast a minute");
    }
}

/// A slow, steady attacker (a conflict every second for ten minutes)
/// trips the long-window rule: after the first minute, at most 12
/// probes a minute for the host name.
#[test]
fn steady_host_attack_is_slowed() {
    for seed in [720, 721, 722] {
        let attack = host_attack(seed, 1000, 600_000);
        let start = attack.probes.first().copied().unwrap_or(0);
        let most = most_a_minute(&attack.probes, start, 1);
        eprintln!(
            "seed {seed}: {} probes, at most {most} a minute after the first",
            attack.probes.len()
        );
        assert!(most <= 12, "seed {seed}: {most} probes a minute");
    }
}

/// An attacker kept just under both rate rules: a conflict every 10.5 s
/// (29 in five minutes). Measured, and bounded by the 5 s spacing.
#[test]
fn attacker_under_both_rules() {
    let attack = host_attack(760, 10_500, 600_000);
    let start = attack.probes.first().copied().unwrap_or(0);
    let most = most_a_minute(&attack.probes, start, 0);
    eprintln!("a conflict every 10.5 s: at most {most} probes a minute");
    assert!(most <= 36);
}

/// A real owner of the host name (it announces, then defends the name
/// against our probes) still wins it: we rename within 2 s of its first
/// conflicting record.
#[test]
fn real_owner_still_takes_a_live_name() {
    for seed in 770..790 {
        let (mut r, now) = live(seed);
        let host = name("amp-1.local");
        let theirs = response_from_other(vec![Record::new(
            host.clone(),
            HOST_TTL,
            RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
        )]);
        r.handle(IF, asker(5353), &theirs, now);
        let mut at = now;
        while *r.host() == host && at < now + 10_000 {
            let Some(next) = r.next_deadline() else {
                break;
            };
            at = next;
            for t in drain(&mut r, at) {
                if is_probe_for(&parse(&t), &host) {
                    // It defends at once (§8.1: probes are answered
                    // within 250 ms, with no delay for unique records).
                    r.handle(IF, asker(5353), &theirs, at);
                }
            }
        }
        assert_ne!(*r.host(), host, "seed {seed}");
        assert!(
            at <= now + 2000,
            "seed {seed}: renamed after {} ms",
            at - now
        );
    }
}

/// A probe or announcement that finds the queue of packets full waits
/// for room: no name is answered as ours on an interface before three
/// probes for it actually left there.
#[test]
fn full_queue_does_not_skip_probes() {
    let mut limits = ResponderLimits::default();
    limits.max_transmits = 1;
    let mut r = Responder::new(name("amp-1.local"), 730, limits).unwrap();
    for index in 1..=16u32 {
        r.interface_up(IfIndex(index), &[Ipv4Addr::new(192, 0, 2, index as u8)], 0);
    }
    for n in 0..4 {
        r.register(spec(&format!("Mix {n}")), 0).unwrap();
    }
    let sent = run(&mut r, 0, 20_000);
    let mut probes: Vec<(IfIndex, Name, u32)> = Vec::new();
    let mut answered = 0;
    for (_, t) in &sent {
        let m = parse(t);
        if !m.response {
            for q in &m.questions {
                match probes
                    .iter_mut()
                    .find(|(i, n, _)| *i == t.interface && *n == q.name)
                {
                    Some(entry) => entry.2 += 1,
                    None => probes.push((t.interface, q.name.clone(), 1)),
                }
            }
            continue;
        }
        for a in m.answers.iter().chain(&m.additionals) {
            if [TYPE_A, TYPE_SRV, TYPE_TXT, TYPE_NSEC].contains(&a.record_type()) {
                let count = probes
                    .iter()
                    .find(|(i, n, _)| *i == t.interface && *n == a.name)
                    .map_or(0, |e| e.2);
                assert!(
                    count >= 3,
                    "{} answered on {:?} after {count} probes",
                    a.name,
                    t.interface
                );
                answered += 1;
            }
        }
    }
    // And everything does get there in the end.
    assert!(answered > 0);
    for index in 1..=16u32 {
        for owner in [
            "amp-1.local",
            "Mix 0._oca._tcp.local",
            "Mix 3._oca._tcp.local",
        ] {
            let count = probes
                .iter()
                .find(|(i, n, _)| *i == IfIndex(index) && *n == name(owner))
                .map_or(0, |e| e.2);
            assert_eq!(count, 3, "{owner} on {index}");
        }
    }
    eprintln!(
        "queue of one: {} packets, {} dropped",
        sent.len(),
        r.dropped().transmits
    );
}

/// The cost of the unicast budget, as documented: under a flood of
/// legacy queries from 1000 forged sources in a second, a real legacy
/// resolver asking ten times in that second is mostly not answered.
#[test]
fn legacy_client_under_a_forged_flood() {
    let (mut r, now) = live(740);
    let ask = query(vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)]);
    let real = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 77), 40000));
    let mut answered = 0;
    for index in 0..1000u32 {
        let at = now + index as u64;
        let forged = SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::from(0xc633_6400 + index),
            40000,
        ));
        r.handle(IF, forged, &ask, at);
        if index % 100 == 50 {
            r.handle(IF, real, &ask, at);
        }
        answered += drain(&mut r, at).iter().filter(|t| t.to == real).count();
    }
    eprintln!("a real legacy resolver among 1000 forged: {answered} of 10 answered");
    assert!(answered <= 2, "{answered}");
}

// Fix round 4.

/// What a heal left.
struct Heal {
    hosts: Vec<Responder>,
    quiet_at: u64,
    healed_at: u64,
    /// From when both host names and both instance names were distinct,
    /// and stayed so to the end.
    distinct_at: Option<u64>,
    /// Packets each host sent.
    sent: [usize; 2],
    log: Vec<String>,
}

/// A run of two hosts on one link.
#[derive(Clone, Copy)]
struct Plan {
    seed: u64,
    /// The link is cut in two until then.
    healed_at: u64,
    /// A third party asks for the PTR and the host's A 100 ms after the
    /// heal, and then every `asks_every` ms if not zero, until 130 s.
    ask: bool,
    asks_every: u64,
    /// Each packet to the other host takes 0 to `latency` ms and is lost
    /// with `loss` % chance.
    latency: u64,
    loss: u64,
    /// The services carry no TXT strings (one empty string on the wire).
    empty_txt: bool,
    /// The second host starts then (the first holds the names before).
    joins_at: u64,
    /// Each host hears its own multicast at once (the socket default).
    loopback: bool,
}

impl Plan {
    fn heal(seed: u64, healed_at: u64, ask: bool) -> Plan {
        Plan {
            seed,
            healed_at,
            ask,
            asks_every: 0,
            latency: 50,
            loss: 0,
            empty_txt: false,
            joins_at: 0,
            loopback: true,
        }
    }
}

/// Two hosts with the same host name and instance name, on a link cut
/// in two from time 0 and healed at `healed_at`; afterwards each packet
/// takes 0 to 50 ms; each host hears its own multicast. If `ask`, a
/// third party asks for the PTR and the host's A 100 ms after the heal.
fn heal(seed: u64, healed_at: u64, ask: bool) -> Heal {
    link(Plan::heal(seed, healed_at, ask))
}

fn link(plan: Plan) -> Heal {
    let Plan {
        seed, healed_at, ..
    } = plan;
    let ips = [Ipv4Addr::new(192, 0, 2, 31), Ipv4Addr::new(192, 0, 2, 32)];
    let mut hosts: Vec<Responder> = (0..2).map(|i| responder(seed * 2 + i + 5000)).collect();
    let service = || {
        let mut s = spec("Mix");
        if plan.empty_txt {
            s.txt = Txt::default();
        }
        s
    };
    hosts[0].interface_up(IF, &[ips[0]], 0);
    hosts[0].register(service(), 0).unwrap();
    let mut joined = plan.joins_at == 0;
    if joined {
        hosts[1].interface_up(IF, &[ips[1]], 0);
        hosts[1].register(service(), 0).unwrap();
    }
    let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut random = move |below: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % below
    };
    let mut in_flight: Vec<(u64, usize, SocketAddr, Vec<u8>)> = Vec::new();
    if plan.ask {
        let q = query(vec![
            Question::new(name("_oca._tcp.local"), TYPE_PTR),
            Question::new(name("amp-1.local"), TYPE_A),
        ]);
        let mut at = healed_at + 100;
        while at < 130_000 {
            for to in 0..2 {
                if random(100) >= plan.loss {
                    in_flight.push((at, to, asker(5353), q.clone()));
                }
            }
            if plan.asks_every == 0 {
                break;
            }
            at += plan.asks_every;
        }
    }
    let names = |hosts: &[Responder]| -> (bool, bool) {
        let instances: Vec<Option<String>> = hosts
            .iter()
            .map(|r| r.services().next().and_then(|id| r.instance(id)))
            .collect();
        (
            hosts[0].host() != hosts[1].host(),
            instances[0] != instances[1],
        )
    };
    let mut log = Vec::new();
    let mut now = 0;
    let mut quiet_at = 0;
    let mut distinct_at = None;
    let mut sent = [0usize; 2];
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(
            rounds < 200_000,
            "seed {seed}: a deadline that never passes"
        );
        let next = hosts
            .iter()
            .filter_map(Responder::next_deadline)
            .chain(in_flight.iter().map(|f| f.0))
            .chain((!joined).then_some(plan.joins_at))
            .min();
        let Some(next) = next else {
            break;
        };
        assert!(next < 600_000, "seed {seed}: busy at {next}");
        now = now.max(next);
        if !joined && now >= plan.joins_at {
            joined = true;
            hosts[1].interface_up(IF, &[ips[1]], now);
            hosts[1].register(service(), now).unwrap();
        }
        let (due, later): (Vec<_>, Vec<_>) = in_flight.into_iter().partition(|f| f.0 <= now);
        in_flight = later;
        for (_, to, from, bytes) in due {
            hosts[to].handle(IF, from, &bytes, now);
            quiet_at = now;
        }
        for (from, r) in hosts.iter_mut().enumerate() {
            for t in drain_alone(r, now) {
                quiet_at = now;
                sent[from] += 1;
                let m = parse(&t);
                let what: Vec<String> = m
                    .questions
                    .iter()
                    .map(|q| format!("?{}", q.name))
                    .chain(m.answers.iter().map(|a| match &a.data {
                        RecordData::Srv { target, .. } => format!("{} SRV {target}", a.name),
                        RecordData::A(ip) => format!("{} A {ip}", a.name),
                        _ => format!("{} {}", a.name, a.record_type()),
                    }))
                    .collect();
                log.push(format!("{now} host {from}: {}", what.join(", ")));
                let source = SocketAddr::V4(SocketAddrV4::new(ips[from], 5353));
                for (to, ip) in ips.iter().enumerate() {
                    let addressed =
                        t.to == group() || t.to == SocketAddr::V4(SocketAddrV4::new(*ip, 5353));
                    if !addressed {
                        continue;
                    }
                    if to == from {
                        if plan.loopback {
                            in_flight.push((now, to, source, t.bytes.clone()));
                        }
                    } else if now >= healed_at && random(100) >= plan.loss {
                        let delay = random(plan.latency + 1);
                        in_flight.push((now + delay, to, source, t.bytes.clone()));
                    }
                }
            }
        }
        if joined {
            match (names(&hosts), distinct_at) {
                ((true, true), None) => distinct_at = Some(now),
                ((true, true), Some(_)) => {}
                _ => distinct_at = None,
            }
        }
    }
    Heal {
        hosts,
        quiet_at,
        healed_at,
        distinct_at,
        sent,
        log,
    }
}

/// After a partition heals, two hosts holding the same host name and
/// instance name settle on distinct ones, with nothing left pending,
/// over 200 seeds: with a third party asking once after the heal, and
/// without (the heal then comes before the second announcement, so
/// that the announcements cross).
#[test]
fn partition_heal_settles_on_distinct_names() {
    let mut slowest = 0;
    let mut failures = Vec::new();
    let (mut both_renamed, mut many_renames) = (0, 0);
    for ask in [true, false] {
        for seed in 0..200u64 {
            let healed_at = if ask {
                seed * 50 % 10_000
            } else {
                seed * 17 % 1700
            };
            let outcome = heal(seed, healed_at, ask);
            let hosts = &outcome.hosts;
            let quiet = hosts.iter().all(|r| r.next_deadline().is_none());
            let host_names: Vec<&Name> = hosts.iter().map(Responder::host).collect();
            let instances: Vec<String> = hosts
                .iter()
                .map(|r| r.instance(r.services().next().unwrap()).unwrap())
                .collect();
            if !quiet || host_names[0] == host_names[1] || instances[0] == instances[1] {
                failures.push((ask, seed, host_names[0].to_string(), instances.clone()));
                if failures.len() == 1 {
                    for line in &outcome.log {
                        eprintln!("{line}");
                    }
                }
            }
            slowest = slowest.max(outcome.quiet_at.saturating_sub(outcome.healed_at));
            // Renames: the number a name carries, less one.
            let host_renames: Vec<u32> = hosts
                .iter()
                .map(|r| {
                    r.host()
                        .to_string()
                        .trim_end_matches(".local")
                        .rsplit_once('-')
                        .and_then(|(_, n)| n.parse::<u32>().ok())
                        .filter(|n| *n >= 2)
                        .map_or(0, |n| n - 1)
                })
                .collect();
            let instance_renames: u32 = instances
                .iter()
                .map(|i| {
                    i.strip_suffix(')')
                        .and_then(|i| i.rsplit_once(" ("))
                        .and_then(|(_, n)| n.parse::<u32>().ok())
                        .map_or(0, |n| n - 1)
                })
                .sum();
            if host_renames.iter().all(|n| *n > 0) {
                both_renamed += 1;
            }
            if host_renames.iter().sum::<u32>() + instance_renames > 2 {
                many_renames += 1;
            }
        }
    }
    eprintln!(
        "heal: {} of 400 failed; slowest quiet {slowest} ms after the heal; \
         both hosts renamed in {both_renamed}, more than 2 renames in {many_renames}",
        failures.len()
    );
    assert!(failures.is_empty(), "{failures:?}");
    assert!(slowest < HEAL_BOUND, "{slowest}");
}

/// The bound on settling after a heal: the slowest of the 400 measured
/// (own multicast heard back) was quiet 5964 ms after it; about twice
/// that.
const HEAL_BOUND: u64 = 12_000;

/// A conflict within 5 s of the last check is remembered, not lost: a
/// real owner that appears 2 s after a check began, announces once and
/// then only answers our probes, still takes the name, by a check at
/// the end of the spacing.
#[test]
fn conflict_within_the_spacing_is_remembered() {
    let (mut r, now) = live(800);
    let host = name("amp-1.local");
    let theirs = response_from_other(vec![Record::new(
        host.clone(),
        HOST_TTL,
        RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
    )]);
    // A stray conflict: a check, uncontested.
    r.handle(IF, asker(5353), &theirs, now);
    let mut at = now;
    let mut owner_here = false;
    while *r.host() == host && at < now + 20_000 {
        if !owner_here && at >= now + 2000 {
            // The owner arrives: one announcement, inside the spacing.
            owner_here = true;
            r.handle(IF, asker(5353), &theirs, at);
        }
        let next = r.next_deadline().unwrap_or(at + 100).min(at + 100);
        at = next.max(at);
        for t in drain(&mut r, at) {
            if owner_here && is_probe_for(&parse(&t), &host) {
                r.handle(IF, asker(5353), &theirs, at);
            }
        }
        if r.next_deadline().is_none_or(|d| d > at) {
            at += 1;
        }
    }
    assert_ne!(*r.host(), host, "the owner never took its name");
    assert!(at <= now + 7000, "renamed only at +{} ms", at - now);
    // Nothing left in the past.
    assert!(r.next_deadline().is_none_or(|d| d >= at));
}

/// A blind attacker cannot use the remembered conflict to check a name
/// more than once each 5 s: a conflict every second for a minute (none
/// inside a probe window: the check is never contested).
#[test]
fn remembered_conflicts_keep_the_spacing() {
    let attack = host_attack(810, 1000, 60_000);
    // The first probe of each check.
    let mut firsts: Vec<u64> = Vec::new();
    for at in &attack.probes {
        if firsts.last().is_none_or(|first| at - first >= 1000) {
            firsts.push(*at);
        }
    }
    for pair in firsts.windows(2) {
        assert!(pair[1] - pair[0] >= 5000, "checks at {pair:?}");
    }
    eprintln!(
        "a conflict every second for a minute: {} probes in {} checks",
        attack.probes.len(),
        firsts.len()
    );
    assert!(attack.probes.len() <= 36);
    assert!(!attack.renamed);
}

// Fix round 5: our own packets heard back.

/// A responder live on two interfaces (192.0.2.10 and .11), its one
/// service with `txt`, its own multicast heard back throughout.
fn live_on_two(seed: u64, txt: Txt) -> (Responder, u64) {
    let mut r = responder(seed);
    assert!(r.interface_up(IF, &[OUR_IP], 0));
    assert!(r.interface_up(IfIndex(2), &[Ipv4Addr::new(192, 0, 2, 11)], 0));
    let mut service = spec("Mix");
    service.txt = txt;
    r.register(service, 0).unwrap();
    run(&mut r, 0, 3000);
    assert!(r.next_deadline().is_none(), "live and quiet");
    (r, 3000)
}

/// One forged conflicting record, once, on any name we hold (the host
/// name: A, NSEC; the instance: SRV, TXT, NSEC), with an empty TXT and
/// with strings in it, and our own multicast heard back as a socket
/// hears it: one check on the interface it came in on (3 probes and
/// one announcement), none on the other, no rename, and nothing pending
/// at all within 15 s (the responder keeps no timer for a record's
/// TTL: nothing is due once a check is over).
#[test]
fn one_forged_conflict_leaves_us_quiet() {
    let host = name("amp-1.local");
    let forged: Vec<(&str, Record)> = vec![
        (
            "host A",
            Record::new(
                host.clone(),
                HOST_TTL,
                RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
            ),
        ),
        (
            "host NSEC",
            Record::new(
                host.clone(),
                HOST_TTL,
                RecordData::Nsec {
                    next: host.clone(),
                    types: vec![TYPE_A, TYPE_AAAA],
                },
            ),
        ),
        ("instance SRV", srv(&instance(), 9, "evil.local")),
        (
            "instance TXT",
            Record::new(
                instance(),
                SERVICE_TTL,
                RecordData::Txt(Txt::new(["evil=1"]).unwrap()),
            ),
        ),
        (
            "instance NSEC",
            Record::new(
                instance(),
                HOST_TTL,
                RecordData::Nsec {
                    next: instance(),
                    types: vec![TYPE_TXT],
                },
            ),
        ),
    ];
    for (label, txt) in [
        ("empty TXT", Txt::default()),
        ("TXT", Txt::new(["txtvers=1"]).unwrap()),
    ] {
        for (what, record) in &forged {
            let (mut r, start) = live_on_two(900, txt.clone());
            events(&mut r);
            let at = start + 1000;
            r.handle(
                IF,
                asker(5353),
                &response_from_other(vec![record.clone()]),
                at,
            );
            let sent = run(&mut r, at, at + 15_000);
            let on = |index: IfIndex| sent.iter().filter(|(_, t)| t.interface == index).count();
            let probes = sent.iter().filter(|(_, t)| !parse(t).response).count();
            eprintln!(
                "{label}, one forged {what}: {} packets on the first interface ({probes} probes), \
                 {} on the other, last at +{} ms",
                on(IF),
                on(IfIndex(2)),
                sent.last().map_or(0, |(t, _)| t - at)
            );
            assert_eq!(probes, 3, "{label}, {what}: probes");
            assert!(on(IF) <= 4, "{label}, {what}: {} packets", on(IF));
            assert_eq!(on(IfIndex(2)), 0, "{label}, {what}");
            assert_eq!(
                r.next_deadline(),
                None,
                "{label}, {what}: not quiet at +15 s"
            );
            assert_eq!(*r.host(), host, "{label}, {what}");
            assert_eq!(r.instance(r.services().next().unwrap()).unwrap(), "Mix");
            assert!(events(&mut r).is_empty(), "{label}, {what}");
        }
    }
}

/// Our own records, heard back, are never a conflict: the empty TXT as
/// written (one empty string, RFC 6763 §6.1) is the record we hold.
#[test]
fn own_empty_txt_heard_back_is_no_conflict() {
    let (mut r, start) = live_on_two(901, Txt::default());
    let ask = query(vec![Question::new(instance(), TYPE_ANY)]);
    r.handle(IF, asker(5353), &ask, start + 1000);
    // Our answer, heard back by `run`, starts nothing.
    let sent = run(&mut r, start + 1000, start + 30_000);
    assert_eq!(sent.len(), 1, "one answer, and nothing after it");
    assert!(parse(&sent[0].1).response);
    assert_eq!(r.next_deadline(), None);
}

/// The bound on settling after a heal with our own packets heard back:
/// the slowest of the 800 measured was quiet 5160 ms after it (4598 ms
/// at 0 ms latency); about twice that.
const HEAL_QUIET_BOUND: u64 = 12_000;

/// After a heal, at 0 ms latency and at 0 to 50 ms, over 200 seeds each,
/// with each host hearing its own multicast and with an empty TXT and
/// strings in it: distinct names, and both hosts quiet (nothing pending
/// at all) within [`HEAL_QUIET_BOUND`] of the heal.
#[test]
fn heal_with_our_own_packets_heard_goes_quiet() {
    for latency in [0, 50] {
        for empty_txt in [true, false] {
            let mut slowest = 0;
            let mut most_sent = 0;
            for seed in 0..200u64 {
                let mut plan = Plan::heal(seed, seed * 50 % 10_000, true);
                plan.latency = latency;
                plan.empty_txt = empty_txt;
                let outcome = link(plan);
                let hosts = &outcome.hosts;
                assert!(hosts.iter().all(|r| r.next_deadline().is_none()));
                assert_ne!(hosts[0].host(), hosts[1].host(), "seed {seed}");
                let instances: Vec<String> = hosts
                    .iter()
                    .map(|r| r.instance(r.services().next().unwrap()).unwrap())
                    .collect();
                assert_ne!(instances[0], instances[1], "seed {seed}");
                slowest = slowest.max(outcome.quiet_at.saturating_sub(outcome.healed_at));
                most_sent = most_sent.max(outcome.sent[0].max(outcome.sent[1]));
            }
            eprintln!(
                "heal, latency 0-{latency} ms, empty TXT {empty_txt}: 200 seeds distinct and quiet; \
                 slowest quiet {slowest} ms after the heal; at most {most_sent} packets from a host"
            );
            assert!(slowest < HEAL_QUIET_BOUND, "{slowest}");
        }
    }
}

/// A host that holds its names keeps them when a newcomer with the same
/// names joins the link: over 200 seeds, at 0 to 50 ms, with an empty
/// TXT and with strings, own multicast heard back. The newcomer renames
/// both, and both hosts end quiet.
#[test]
fn a_newcomer_never_takes_a_held_name() {
    let mut lost = Vec::new();
    let mut slowest = 0;
    for empty_txt in [true, false] {
        for seed in 0..200u64 {
            let mut plan = Plan::heal(seed, 0, false);
            plan.empty_txt = empty_txt;
            plan.joins_at = 5000 + seed * 37;
            let outcome = link(plan);
            let hosts = &outcome.hosts;
            let instances: Vec<String> = hosts
                .iter()
                .map(|r| r.instance(r.services().next().unwrap()).unwrap())
                .collect();
            if hosts[0].host() != &name("amp-1.local") || instances[0] != "Mix" {
                lost.push((
                    empty_txt,
                    seed,
                    hosts[0].host().to_string(),
                    instances[0].clone(),
                ));
            }
            assert_ne!(hosts[1].host(), &name("amp-1.local"), "seed {seed}");
            assert_ne!(instances[1], "Mix", "seed {seed}");
            slowest = slowest.max(outcome.quiet_at - plan.joins_at);
        }
    }
    eprintln!(
        "newcomer: the holder lost a name in {} of 400; slowest quiet {slowest} ms after it joined",
        lost.len()
    );
    assert!(lost.is_empty(), "{lost:?}");
}

/// A real owner on a lossy link (30 % loss, 0 to 200 ms, a third party
/// asking every 10 s): how long two hosts hold the same name after a
/// heal before it is given up, over 200 seeds. Measured; documented
/// under "Limits that remain".
#[test]
fn lossy_heal_is_measured() {
    let mut times = Vec::new();
    let mut never = 0;
    for seed in 0..200u64 {
        let mut plan = Plan::heal(seed, 5000, true);
        plan.asks_every = 10_000;
        plan.latency = 200;
        plan.loss = 30;
        plan.empty_txt = seed % 2 == 1;
        let outcome = link(plan);
        match outcome.distinct_at {
            Some(at) => times.push(at.saturating_sub(plan.healed_at)),
            None => never += 1,
        }
        assert!(outcome.hosts.iter().all(|r| r.next_deadline().is_none()));
    }
    times.sort_unstable();
    let worst = times.last().copied().unwrap_or(0);
    let over = |bound: u64| times.iter().filter(|t| **t > bound).count();
    eprintln!(
        "lossy heal: distinct in {} of 200 (never {never}); median {} ms, worst {worst} ms \
         after the heal; over 10 s {}, over 30 s {}, over 60 s {}",
        times.len(),
        times.get(times.len() / 2).copied().unwrap_or(0),
        over(10_000),
        over(30_000),
        over(60_000)
    );
    assert_eq!(never, 0);
}

/// RFC 6762 §5.5: a query that came to this host's own address (direct
/// unicast) is answered as a QU query is: by unicast to the asker, here
/// where the record was multicast lately (the announcements). The same
/// query sent to the group is answered to the group.
#[test]
fn direct_unicast_query_answered_like_qu() {
    let asked = query(vec![Question::new(instance(), TYPE_SRV)]);
    let (mut r, now) = live(500);
    r.handle(IF, asker(5353), &asked, now);
    let to_group = run(&mut r, now, now + 1000);
    assert!(!to_group.is_empty());
    assert!(
        to_group.iter().all(|(_, t)| t.to == group()),
        "{to_group:?}"
    );

    let (mut r, now) = live(500);
    r.handle_direct(IF, asker(5353), &asked, now);
    let sent = run(&mut r, now, now + 1000);
    let direct: Vec<_> = sent.iter().filter(|(_, t)| t.to == asker(5353)).collect();
    assert_eq!(direct.len(), 1, "{sent:?}");
    assert!(has_answer(&parse(&direct[0].1), &instance(), TYPE_SRV));
}
