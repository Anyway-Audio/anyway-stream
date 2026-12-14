// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The service browser, driven with simulated time: what it asks, when,
//! and what it reports, from responses built here as a responder would
//! send them (RFC 6762, RFC 6763).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use paradiso_dns::browser::{BrowseEvent, BrowseLimits, Browser, IfIndex, ServiceType};
use paradiso_dns::{Message, Name, Record, RecordData, Txt, TYPE_A, TYPE_PTR, TYPE_SRV, TYPE_TXT};

const IF1: IfIndex = IfIndex(1);
const IF2: IfIndex = IfIndex(2);
const OWN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const AMP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 20);

fn name(text: &str) -> Name {
    Name::new(text).unwrap()
}

fn oca() -> ServiceType {
    ServiceType::new("_oca._tcp", "local").unwrap()
}

fn instance(label: &str) -> Name {
    Name::instance(label, &name("_oca._tcp.local")).unwrap()
}

fn peer() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(AMP), 5353)
}

fn ptr_at(owner: &str, label: &str, ttl: u32) -> Record {
    Record::new(name(owner), ttl, RecordData::Ptr(instance(label)))
}

fn ptr(label: &str, ttl: u32) -> Record {
    ptr_at("_oca._tcp.local", label, ttl)
}

fn srv(label: &str, host: &str, port: u16, ttl: u32) -> Record {
    let mut record = Record::new(
        instance(label),
        ttl,
        RecordData::Srv {
            priority: 0,
            weight: 0,
            port,
            target: name(host),
        },
    );
    record.cache_flush = true;
    record
}

fn txt(label: &str, strings: &[&str], ttl: u32) -> Record {
    let mut record = Record::new(
        instance(label),
        ttl,
        RecordData::Txt(Txt::new(strings.iter().map(|s| s.as_bytes())).unwrap()),
    );
    record.cache_flush = true;
    record
}

fn a(host: &str, address: Ipv4Addr, ttl: u32, flush: bool) -> Record {
    let mut record = Record::new(name(host), ttl, RecordData::A(address));
    record.cache_flush = flush;
    record
}

fn response(records: Vec<Record>) -> Vec<u8> {
    let mut message = Message::response();
    message.answers = records;
    message.write().unwrap()
}

/// What `amp-1` says of itself: PTR, SRV, TXT and A in one response.
fn full(label: &str, host: &str, address: Ipv4Addr, ttl: u32) -> Vec<u8> {
    response(vec![
        ptr(label, ttl),
        srv(label, host, 30000, ttl),
        txt(label, &["txtvers=1", "protovers=3"], ttl),
        a(host, address, ttl, true),
    ])
}

fn browser_with(types: Vec<ServiceType>, limits: BrowseLimits) -> Browser {
    let mut browser = Browser::new(types, limits);
    browser.interface_up(IF1, &[OWN], 0);
    browser
}

fn browser() -> Browser {
    browser_with(vec![oca()], BrowseLimits::default())
}

fn events(browser: &mut Browser) -> Vec<BrowseEvent> {
    std::iter::from_fn(|| browser.poll_event()).collect()
}

/// Runs the browser's timers up to and including `until`, as a driver
/// would: at each deadline, everything it has to send. Returns each
/// query with the time it was sent.
fn run(browser: &mut Browser, from: u64, until: u64) -> Vec<(u64, Message)> {
    let mut sent = Vec::new();
    let mut now = from;
    for _ in 0..100_000 {
        let Some(deadline) = browser.next_deadline() else {
            break;
        };
        if deadline > until {
            break;
        }
        now = now.max(deadline);
        while let Some(transmit) = browser.poll_transmit(now) {
            assert_eq!(transmit.to, "224.0.0.251:5353".parse().unwrap());
            assert!(transmit.bytes.len() <= 1472);
            sent.push((now, Message::parse(&transmit.bytes).unwrap()));
        }
    }
    sent
}

fn asks(message: &Message, asked: &Name, record_type: u16) -> bool {
    message
        .questions
        .iter()
        .any(|q| q.name == *asked && q.record_type == record_type)
}

fn found(events: &[BrowseEvent]) -> Vec<&paradiso_dns::browser::ServiceInfo> {
    events
        .iter()
        .filter_map(|e| match e {
            BrowseEvent::Found(info) => Some(info),
            _ => None,
        })
        .collect()
}

#[test]
fn found_from_one_response() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 10);
    let events = events(&mut browser);
    assert_eq!(events.len(), 1, "{events:?}");
    let BrowseEvent::Found(info) = &events[0] else {
        panic!("{events:?}");
    };
    assert_eq!(info.instance, "amp-1");
    assert_eq!(info.name, instance("amp-1"));
    assert_eq!(info.service, oca());
    assert_eq!(info.interface, IF1);
    assert_eq!(info.host, name("amp-1.local"));
    assert_eq!(info.addresses, vec![IpAddr::V4(AMP)]);
    assert_eq!(info.port, 30000);
    assert_eq!(info.txt.get("protovers"), Some(Some(&b"3"[..])));

    // The same again is no news.
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 500);
    assert!(browser.poll_event().is_none());
    assert_eq!(browser.instances().count(), 1);
}

#[test]
fn asks_missing_srv_then_a() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 4500)]), 0);
    assert!(browser.poll_event().is_none());

    // SRV and TXT asked for at 20-120 ms, then 1 s, then 2 s later
    // (RFC 6762 §5.2).
    let sent = run(&mut browser, 0, 3_400);
    let times: Vec<u64> = sent
        .iter()
        .filter(|(_, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, m)| {
            assert!(asks(m, &instance("amp-1"), TYPE_TXT), "{m:?}");
            assert!(!m.response);
            *t
        })
        .collect();
    assert_eq!(times.len(), 3, "{sent:?}");
    assert!((20..=120).contains(&times[0]), "{times:?}");
    assert_eq!(times[1] - times[0], 1000);
    assert_eq!(times[2] - times[1], 2000);

    // SRV and TXT come, without the address: the host's A is asked for.
    browser.handle(
        IF1,
        peer(),
        &response(vec![
            srv("amp-1", "amp-1.local", 30000, 120),
            txt("amp-1", &["txtvers=1"], 4500),
        ]),
        3_500,
    );
    assert!(browser.poll_event().is_none());
    let sent = run(&mut browser, 3_500, 6_000);
    assert!(
        !sent
            .iter()
            .any(|(_, m)| asks(m, &instance("amp-1"), TYPE_SRV)),
        "{sent:?}"
    );
    let a_times: Vec<u64> = sent
        .iter()
        .filter(|(_, m)| asks(m, &name("amp-1.local"), TYPE_A))
        .map(|(t, _)| *t)
        .collect();
    assert!(!a_times.is_empty(), "{sent:?}");
    assert!((3_520..=3_620).contains(&a_times[0]), "{a_times:?}");

    browser.handle(
        IF1,
        peer(),
        &response(vec![a("amp-1.local", AMP, 120, true)]),
        6_100,
    );
    let events = events(&mut browser);
    assert_eq!(found(&events).len(), 1, "{events:?}");
    // Nothing more is asked for the instance until its refresh.
    let sent = run(&mut browser, 6_100, 60_000);
    assert!(
        !sent
            .iter()
            .any(|(_, m)| asks(m, &name("amp-1.local"), TYPE_A)
                || asks(m, &instance("amp-1"), TYPE_SRV)),
        "{sent:?}"
    );
}

#[test]
fn browse_query_backoff_doubles_to_60_min() {
    let mut browser = browser();
    let sent = run(&mut browser, 0, 12 * 3_600_000);
    let times: Vec<u64> = sent
        .iter()
        .filter(|(_, m)| asks(m, &name("_oca._tcp.local"), TYPE_PTR))
        .map(|(t, _)| *t)
        .collect();
    assert!((20..=120).contains(&times[0]), "{times:?}");
    let intervals: Vec<u64> = times.windows(2).map(|w| w[1] - w[0]).collect();
    for (k, interval) in intervals.iter().enumerate() {
        let expected = (1000u64 << k.min(40)).min(3_600_000);
        assert_eq!(*interval, expected, "{intervals:?}");
    }
    assert!(intervals.iter().filter(|&&i| i == 3_600_000).count() >= 3);
    assert_eq!(sent.len(), times.len(), "only the browse question is asked");
}

#[test]
fn txt_change_updated() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    assert_eq!(found(&events(&mut browser)).len(), 1);

    browser.handle(
        IF1,
        peer(),
        &response(vec![txt("amp-1", &["txtvers=1", "protovers=4"], 4500)]),
        5_000,
    );
    let events = events(&mut browser);
    assert_eq!(events.len(), 1, "{events:?}");
    let BrowseEvent::Updated(info) = &events[0] else {
        panic!("{events:?}");
    };
    assert_eq!(info.txt.get("protovers"), Some(Some(&b"4"[..])));
    assert_eq!(info.port, 30000);
}

#[test]
fn cache_flush_replaces() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    assert_eq!(found(&events(&mut browser)).len(), 1);

    // A new address with the cache-flush bit: the old one, received more
    // than a second ago, has one second left (RFC 6762 §10.2).
    let new = Ipv4Addr::new(192, 0, 2, 21);
    browser.handle(
        IF1,
        peer(),
        &response(vec![a("amp-1.local", new, 120, true)]),
        2_000,
    );
    let events1 = events(&mut browser);
    let [BrowseEvent::Updated(info)] = &events1[..] else {
        panic!("{events1:?}");
    };
    assert_eq!(info.addresses, vec![IpAddr::V4(AMP), IpAddr::V4(new)]);

    run(&mut browser, 2_000, 2_999);
    assert!(browser.poll_event().is_none());
    run(&mut browser, 2_999, 3_000);
    let events2 = events(&mut browser);
    let [BrowseEvent::Updated(info)] = &events2[..] else {
        panic!("{events2:?}");
    };
    assert_eq!(info.addresses, vec![IpAddr::V4(new)]);
}

#[test]
fn cache_flush_spares_last_second() {
    // A record set sent as a burst of packets, each with the cache-flush
    // bit: records received within the last second are not flushed.
    let mut browser = browser();
    let second = Ipv4Addr::new(192, 0, 2, 21);
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    browser.handle(
        IF1,
        peer(),
        &response(vec![a("amp-1.local", second, 120, true)]),
        500,
    );
    run(&mut browser, 500, 5_000);
    let info = browser.instances().next().unwrap();
    assert_eq!(info.addresses, vec![IpAddr::V4(AMP), IpAddr::V4(second)]);
}

#[test]
fn goodbye_lost_after_1s() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    assert_eq!(found(&events(&mut browser)).len(), 1);

    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 0)]), 5_000);
    assert!(browser.poll_event().is_none());
    run(&mut browser, 5_000, 5_999);
    assert!(browser.poll_event().is_none());
    run(&mut browser, 5_999, 6_000);
    let events = events(&mut browser);
    assert_eq!(events.len(), 1, "{events:?}");
    let BrowseEvent::Lost {
        instance: label,
        name: lost,
        service,
        interface,
        ..
    } = &events[0]
    else {
        panic!("{events:?}");
    };
    assert_eq!(label, "amp-1");
    assert_eq!(*lost, instance("amp-1"));
    assert_eq!(*service, oca());
    assert_eq!(*interface, IF1);
    assert_eq!(browser.instances().count(), 0);
}

#[test]
fn goodbye_rescued_within_1s() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    events(&mut browser);
    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 0)]), 5_000);
    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 120)]), 5_500);
    run(&mut browser, 5_500, 10_000);
    assert!(browser.poll_event().is_none());
    assert_eq!(browser.instances().count(), 1);
}

#[test]
fn refresh_at_80pct() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 100), 0);
    assert_eq!(found(&events(&mut browser)).len(), 1);

    // Queries for the SRV at 80-82, 85-87, 90-92 and 95-97 % of its TTL
    // (RFC 6762 §5.2), none with it as a known answer; then it expires.
    let sent = run(&mut browser, 0, 99_999);
    let times: Vec<u64> = sent
        .iter()
        .filter(|(_, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, m)| {
            assert!(m.answers.iter().all(|r| r.name != instance("amp-1")));
            *t
        })
        .collect();
    assert_eq!(times.len(), 4, "{times:?}");
    for (time, percent) in times.iter().zip([80, 85, 90, 95]) {
        let low = percent * 1000;
        assert!((low..=low + 2_000).contains(time), "{times:?}");
    }
    for asked in [(name("amp-1.local"), TYPE_A), (instance("amp-1"), TYPE_TXT)] {
        let count = sent
            .iter()
            .filter(|(_, m)| asks(m, &asked.0, asked.1))
            .count();
        assert_eq!(count, 4, "{asked:?}");
    }
    assert!(browser.poll_event().is_none());
    run(&mut browser, 99_999, 100_000);
    let events = events(&mut browser);
    assert!(
        matches!(&events[..], [BrowseEvent::Lost { .. }]),
        "{events:?}"
    );
}

#[test]
fn refresh_answered_starts_again() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 100), 0);
    events(&mut browser);
    let sent = run(&mut browser, 0, 83_000);
    let first = sent
        .iter()
        .find(|(_, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, _)| *t)
        .unwrap();
    assert!((80_000..=82_000).contains(&first));
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 100), 83_000);
    let sent = run(&mut browser, 83_000, 170_000);
    let next = sent
        .iter()
        .find(|(_, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, _)| *t)
        .unwrap();
    assert!((163_000..=165_000).contains(&next), "{next}");
    assert!(browser.poll_event().is_none());
}

#[test]
fn known_answers_over_half_ttl() {
    let mut browser = browser();
    browser.handle(
        IF1,
        peer(),
        &response(vec![ptr("amp-1", 4500), ptr("amp-2", 100)]),
        0,
    );
    let sent = run(&mut browser, 0, 70_000);
    let browse: Vec<&(u64, Message)> = sent
        .iter()
        .filter(|(_, m)| asks(m, &name("_oca._tcp.local"), TYPE_PTR))
        .collect();
    assert!(browse.len() >= 7, "{browse:?}");
    for (time, message) in &browse {
        let known: Vec<&Record> = message.answers.iter().collect();
        for record in &known {
            assert_eq!(record.record_type(), TYPE_PTR);
            assert!(!record.cache_flush, "§10.2: never in known answers");
        }
        let has = |label: &str| {
            known
                .iter()
                .find(|r| r.data == RecordData::Ptr(instance(label)))
        };
        // The remaining TTL, never more than half gone (RFC 6762 §7.1).
        let one = has("amp-1").expect("amp-1 always known");
        assert_eq!(one.ttl as u64, (4_500_000 - time) / 1000);
        let expected_two = (100_000 - time) * 2 > 100_000;
        assert_eq!(has("amp-2").is_some(), expected_two, "at {time}");
    }
    assert!(browse.iter().any(|(t, _)| *t > 50_000));
}

#[test]
fn many_known_answers_span_packets() {
    let mut browser = browser();
    let labels: Vec<String> = (0..60)
        .map(|i| format!("{i:02}-{}", "x".repeat(57)))
        .collect();
    let records = labels.iter().map(|l| ptr(l, 4500)).collect();
    browser.handle(IF1, peer(), &response(records), 0);
    let sent = run(&mut browser, 0, 200);
    let start = sent
        .iter()
        .position(|(_, m)| asks(m, &name("_oca._tcp.local"), TYPE_PTR))
        .unwrap();
    // The question and as many known answers as fit, with TC set; then
    // packets of known answers alone, TC on all but the last (§7.2).
    let mut known = 0;
    let mut packets = 0;
    for (_, message) in &sent[start..] {
        if packets > 0 && !message.questions.is_empty() {
            break;
        }
        packets += 1;
        known += message.answers.len();
        if !message.truncated {
            break;
        }
    }
    assert!(packets >= 3, "{packets}");
    assert_eq!(known, 60);
}

#[test]
fn non_5353_ignored() {
    let mut browser = browser();
    let from = SocketAddr::new(IpAddr::V4(AMP), 5354);
    browser.handle(IF1, from, &full("amp-1", "amp-1.local", AMP, 120), 0);
    assert!(browser.poll_event().is_none());
    assert_eq!(browser.instances().count(), 0);
    // Not asked about either: nothing of it was kept.
    let sent = run(&mut browser, 0, 5_000);
    assert!(sent
        .iter()
        .all(|(_, m)| !asks(m, &instance("amp-1"), TYPE_SRV)));

    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 5_000);
    assert_eq!(found(&events(&mut browser)).len(), 1);
}

#[test]
fn known_answers_of_others_not_cached() {
    // RFC 6762 §7.1: records in another querier's known-answer list are
    // what it believes, not what is true.
    let mut browser = browser();
    let mut query = Message::query(vec![]);
    query.answers = Message::parse(&full("amp-1", "amp-1.local", AMP, 120))
        .unwrap()
        .answers
        .into_iter()
        .map(|mut r| {
            r.cache_flush = false;
            r
        })
        .collect();
    browser.handle(IF1, peer(), &query.write().unwrap(), 0);
    assert_eq!(browser.instances().count(), 0);
    assert!(browser.poll_event().is_none());
}

#[test]
fn unknown_interface_ignored() {
    let mut browser = browser();
    browser.handle(IF2, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    assert!(browser.poll_event().is_none());
}

#[test]
fn instance_per_interface() {
    let mut browser = browser();
    browser.interface_up(IF2, &[Ipv4Addr::new(192, 0, 2, 129)], 0);
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 10);
    let other = Ipv4Addr::new(192, 0, 2, 140);
    let from = SocketAddr::new(IpAddr::V4(other), 5353);
    browser.handle(IF2, from, &full("amp-1", "amp-1.local", other, 120), 20);
    let events1 = events(&mut browser);
    let found = found(&events1);
    assert_eq!(found.len(), 2, "{events1:?}");
    assert_eq!(found[0].interface, IF1);
    assert_eq!(found[0].addresses, vec![IpAddr::V4(AMP)]);
    assert_eq!(found[1].interface, IF2);
    assert_eq!(found[1].addresses, vec![IpAddr::V4(other)]);

    // Each interface asks its own questions.
    let sent = run(&mut browser, 20, 200);
    assert!(sent.len() >= 2);

    // An interface going down loses what was found on it, at once
    // (RFC 6762 §10.3).
    browser.interface_down(IF1, 300);
    let events2 = events(&mut browser);
    assert!(
        matches!(&events2[..], [BrowseEvent::Lost { interface: IF1, .. }]),
        "{events2:?}"
    );
    assert_eq!(browser.instances().count(), 1);
}

#[test]
fn several_addresses_kept_bounded() {
    let mut limits = BrowseLimits::default();
    limits.max_addresses_per_host = 3;
    let mut browser = browser_with(vec![oca()], limits);
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    let more: Vec<Record> = (21..30)
        .map(|i| a("amp-1.local", Ipv4Addr::new(192, 0, 2, i), 120, false))
        .collect();
    browser.handle(IF1, peer(), &response(more), 10);
    let info = browser.instances().next().unwrap();
    let expect: Vec<IpAddr> = [20, 21, 22]
        .into_iter()
        .map(|i| IpAddr::V4(Ipv4Addr::new(192, 0, 2, i)))
        .collect();
    assert_eq!(info.addresses, expect);
    assert!(browser.dropped().records >= 6);
}

#[test]
fn subtype_browse() {
    let mixer = oca().with_subtype("_mixer").unwrap();
    assert_eq!(mixer.browse_name(), &name("_mixer._sub._oca._tcp.local"));
    let mut browser = browser_with(vec![mixer.clone()], BrowseLimits::default());
    let sent = run(&mut browser, 0, 200);
    assert!(sent
        .iter()
        .any(|(_, m)| asks(m, &name("_mixer._sub._oca._tcp.local"), TYPE_PTR)));

    // A plain PTR is not what was asked for.
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 300);
    assert!(browser.poll_event().is_none());

    browser.handle(
        IF1,
        peer(),
        &response(vec![
            ptr_at("_mixer._sub._oca._tcp.local", "amp-1", 4500),
            srv("amp-1", "amp-1.local", 30000, 120),
            txt("amp-1", &["txtvers=1"], 4500),
            a("amp-1.local", AMP, 120, true),
        ]),
        400,
    );
    let events = events(&mut browser);
    let found = found(&events);
    assert_eq!(found.len(), 1, "{events:?}");
    assert_eq!(found[0].service, mixer);
    assert_eq!(found[0].service.subtype(), Some("_mixer"));
}

#[test]
fn spoof_flood_bounded() {
    let mut limits = BrowseLimits::default();
    limits.max_instances = 8;
    limits.max_events = 16;
    limits.max_transmits = 4;
    limits.max_resolving = 4;
    limits.max_addresses_per_host = 4;
    let mut browser = browser_with(vec![oca()], limits);
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    assert_eq!(found(&events(&mut browser)).len(), 1);

    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut lost_amp = false;
    let mut most_tx = 0;
    for step in 1..=3_000u64 {
        let now = step * 20;
        let mut records = Vec::new();
        for _ in 0..20 {
            let label = format!("spoof-{:x}", random());
            let host = format!("h{:x}.local", random());
            records.push(ptr(&label, 4500));
            // Half of them complete sets, to take resolved places.
            if random() % 2 == 0 {
                records.push(srv(&label, &host, 1, 4500));
                records.push(txt(&label, &["x"], 4500));
                records.push(a(&host, Ipv4Addr::new(192, 0, 2, 99), 4500, true));
            }
        }
        // Addresses for the real host, without the cache-flush bit.
        let spoofed = Ipv4Addr::new(192, 0, 2, (random() % 200) as u8 + 30);
        records.push(a("amp-1.local", spoofed, 4500, false));
        let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66)), 5353);
        browser.handle(IF1, from, &response(records), now);
        // The real one answers its queries, now and then.
        if step % 100 == 0 {
            browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), now);
        }
        let mut tx = 0;
        while browser.poll_transmit(now).is_some() {
            tx += 1;
        }
        most_tx = most_tx.max(tx);
        if step % 50 == 0 {
            // At most one per instance held, and 16 for instances gone.
            let events = events(&mut browser);
            assert!(events.len() <= 16 + 8, "{}", events.len());
            lost_amp |= events
                .iter()
                .any(|e| matches!(e, BrowseEvent::Lost { instance, .. } if instance == "amp-1"));
        }
        assert!(browser.instances().count() <= 8);
    }
    assert!(!lost_amp, "a live, refreshed instance was evicted");
    assert!(most_tx <= 4, "{most_tx}");
    let amp = browser
        .instances()
        .find(|i| i.instance == "amp-1")
        .expect("amp-1 kept");
    assert!(amp.addresses.contains(&IpAddr::V4(AMP)));
    assert!(amp.addresses.len() <= 4);
    let dropped = browser.dropped();
    assert!(dropped.instances > 0 && dropped.records > 0, "{dropped:?}");
}

#[test]
fn hostile_bytes_never_panic() {
    let mut browser = browser();
    let good = full("amp-1", "amp-1.local", AMP, 120);
    let mut now = 0;
    for at in 0..good.len() {
        for value in (0..=255u8)
            .step_by(15)
            .chain([1, 0x3f, 0x40, 0x80, 0xc0, 0xff])
        {
            let mut bytes = good.clone();
            bytes[at] = value;
            now += 1;
            browser.handle(IF1, peer(), &bytes, now);
            while browser.poll_transmit(now).is_some() {}
            while browser.poll_event().is_some() {}
        }
    }
    for len in 0..good.len() {
        browser.handle(IF1, peer(), &good[..len], now);
    }
    browser.handle(IF1, peer(), &[0xff; 9000], now);
    browser.handle(IF1, peer(), &[], now);
}

#[test]
fn service_type_names() {
    let t = oca();
    assert_eq!(t.service(), &name("_oca._tcp"));
    assert_eq!(t.domain(), &name("local"));
    assert_eq!(t.browse_name(), &name("_oca._tcp.local"));
    assert_eq!(t.subtype(), None);
    assert_eq!(ServiceType::new("_OCA._TCP", "Local").unwrap(), t);
    assert!(ServiceType::new("oca", "local").is_err());
    assert!(ServiceType::new("_oca._tcp", "").is_err());
    assert!(t.clone().with_subtype(&"s".repeat(64)).is_err());
    assert_ne!(t.clone().with_subtype("_a").unwrap(), t);
}

#[test]
fn time_near_its_end_no_panic() {
    let mut browser = Browser::new(vec![oca()], BrowseLimits::default());
    let late = u64::MAX - 10;
    browser.interface_up(IF1, &[OWN], late);
    browser.handle(
        IF1,
        peer(),
        &full("amp-1", "amp-1.local", AMP, u32::MAX),
        late,
    );
    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 0)]), late);
    while browser.poll_transmit(u64::MAX).is_some() {}
    // Earlier times are taken as the latest seen.
    while browser.poll_transmit(0).is_some() {}
    // Everything has expired, and queries are put off for ever.
    assert_eq!(browser.next_deadline(), None);
}

/// What an instance reports now, as the browser lists it.
fn now_reported(browser: &Browser) -> paradiso_dns::browser::ServiceInfo {
    browser.instances().next().unwrap()
}

/// Old and new SRV held at once, received in the same millisecond (the
/// old one answered just before the update's announcement, within the
/// second RFC 6762 §10.2 spares): the later arrival is reported, with
/// one `Updated`, and nothing flips afterwards: not the update's second
/// announcement one second later (which, exactly a second after the
/// old record, does not flush it), not the old record's expiry.
#[test]
fn srv_received_in_the_same_millisecond_the_later_is_reported() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    assert_eq!(found(&events(&mut browser)).len(), 1);

    // The old SRV again, with a TTL of 10 s, then the new one, both at
    // 5000 ms.
    browser.handle(
        IF1,
        peer(),
        &response(vec![srv("amp-1", "amp-1.local", 30000, 10)]),
        5_000,
    );
    assert!(browser.poll_event().is_none());
    browser.handle(
        IF1,
        peer(),
        &response(vec![srv("amp-1", "amp-1.local", 30001, 120)]),
        5_000,
    );
    let seen = events(&mut browser);
    let [BrowseEvent::Updated(info)] = &seen[..] else {
        panic!("{seen:?}");
    };
    assert_eq!(info.port, 30001);

    // The update's second announcement, one second later.
    browser.handle(
        IF1,
        peer(),
        &response(vec![srv("amp-1", "amp-1.local", 30001, 120)]),
        6_000,
    );
    // Past the old record's expiry (15 s).
    run(&mut browser, 6_000, 20_000);
    let after = events(&mut browser);
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(now_reported(&browser).port, 30001);
}

/// The same for TXT: the later arrival, one `Updated`, no flip back at
/// the old record's expiry.
#[test]
fn txt_received_in_the_same_millisecond_the_later_is_reported() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    assert_eq!(found(&events(&mut browser)).len(), 1);

    browser.handle(
        IF1,
        peer(),
        &response(vec![txt("amp-1", &["txtvers=1", "protovers=3"], 10)]),
        5_000,
    );
    assert!(browser.poll_event().is_none());
    browser.handle(
        IF1,
        peer(),
        &response(vec![txt("amp-1", &["txtvers=1", "protovers=4"], 120)]),
        5_000,
    );
    let seen = events(&mut browser);
    let [BrowseEvent::Updated(info)] = &seen[..] else {
        panic!("{seen:?}");
    };
    assert_eq!(info.txt.get("protovers"), Some(Some(&b"4"[..])));

    run(&mut browser, 5_000, 20_000);
    let after = events(&mut browser);
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(
        now_reported(&browser).txt.get("protovers"),
        Some(Some(&b"4"[..]))
    );
}

/// SRV and TXT follow one rule: the one received last, by arrival, not
/// by where it sits in the cache. Here the old records arrive again
/// after the new ones, in the same millisecond, as a late answer would:
/// both go back to the old, together.
#[test]
fn srv_and_txt_follow_the_same_arrival_rule() {
    let mut browser = browser();
    browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
    events(&mut browser);
    browser.handle(
        IF1,
        peer(),
        &response(vec![
            srv("amp-1", "amp-1.local", 30001, 120),
            txt("amp-1", &["txtvers=1", "protovers=4"], 120),
        ]),
        5_000,
    );
    browser.handle(
        IF1,
        peer(),
        &response(vec![
            srv("amp-1", "amp-1.local", 30000, 120),
            txt("amp-1", &["txtvers=1", "protovers=3"], 120),
        ]),
        5_000,
    );
    let info = now_reported(&browser);
    assert_eq!(info.port, 30000);
    assert_eq!(info.txt.get("protovers"), Some(Some(&b"3"[..])));
}

/// Addresses are a set, not a choice (a host may have several): two
/// received in the same millisecond are both reported, in ascending
/// order whichever came first, with one `Updated`; the older one's
/// expiry is one more `Updated`, as it should be (it is gone).
#[test]
fn addresses_received_in_the_same_millisecond_are_both_reported() {
    let other = Ipv4Addr::new(192, 0, 2, 9);
    for order in [[AMP, other], [other, AMP]] {
        let mut browser = browser();
        browser.handle(IF1, peer(), &full("amp-1", "amp-1.local", AMP, 120), 0);
        events(&mut browser);
        for (address, ttl) in order.iter().zip([10, 120]) {
            browser.handle(
                IF1,
                peer(),
                &response(vec![a("amp-1.local", *address, ttl, true)]),
                5_000,
            );
        }
        let seen = events(&mut browser);
        let [BrowseEvent::Updated(info)] = &seen[..] else {
            panic!("{seen:?}");
        };
        assert_eq!(info.addresses, vec![IpAddr::V4(other), IpAddr::V4(AMP)]);
        run(&mut browser, 5_000, 20_000);
        let after = events(&mut browser);
        let [BrowseEvent::Updated(info)] = &after[..] else {
            panic!("{after:?}");
        };
        assert_eq!(info.addresses, vec![IpAddr::V4(order[1])]);
    }
}
