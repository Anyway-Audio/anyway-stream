// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The bounds under load: resolution places, displacement, the transmit
//! queue, TTLs, known answers and batching; and records as real
//! responders send them.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use paradiso_dns::browser::{BrowseEvent, BrowseLimits, Browser, IfIndex, ServiceType};
use paradiso_dns::{Message, Name, Record, RecordData, Txt, TYPE_A, TYPE_PTR, TYPE_SRV, TYPE_TXT};

const IF1: IfIndex = IfIndex(1);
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
fn ptr(label: &str, ttl: u32) -> Record {
    Record::new(
        name("_oca._tcp.local"),
        ttl,
        RecordData::Ptr(instance(label)),
    )
}
fn srv(label: &str, host: &str, ttl: u32) -> Record {
    let mut r = Record::new(
        instance(label),
        ttl,
        RecordData::Srv {
            priority: 0,
            weight: 0,
            port: 30000,
            target: name(host),
        },
    );
    r.cache_flush = true;
    r
}
fn txt(label: &str, ttl: u32) -> Record {
    let mut r = Record::new(
        instance(label),
        ttl,
        RecordData::Txt(Txt::new([&b"txtvers=1"[..]]).unwrap()),
    );
    r.cache_flush = true;
    r
}
fn a(host: &str, address: Ipv4Addr, ttl: u32) -> Record {
    let mut r = Record::new(name(host), ttl, RecordData::A(address));
    r.cache_flush = true;
    r
}
fn response(answers: Vec<Record>, additionals: Vec<Record>) -> Vec<u8> {
    let mut m = Message::response();
    m.answers = answers;
    m.additionals = additionals;
    m.write().unwrap()
}
fn browser_with(limits: BrowseLimits) -> Browser {
    let mut b = Browser::new(vec![oca()], limits);
    b.interface_up(IF1, &[Ipv4Addr::new(192, 0, 2, 1)], 0);
    b
}
fn asks(m: &Message, asked: &Name, t: u16) -> bool {
    m.questions
        .iter()
        .any(|q| q.name == *asked && q.record_type == t)
}

/// A responder for amp-1 on the simulated link: answers what is asked
/// of its records, as the answer section.
fn amp_answers(query: &Message) -> Option<Vec<u8>> {
    let all = [
        ptr("amp-1", 4500),
        srv("amp-1", "amp-1.local", 120),
        txt("amp-1", 4500),
        a("amp-1.local", AMP, 120),
    ];
    let answers: Vec<Record> = all
        .into_iter()
        .filter(|r| query.questions.iter().any(|q| q.answered_by(r)))
        .filter(|r| !matches!(&r.data, RecordData::Ptr(t) if *t != instance("amp-1")))
        .collect();
    (!answers.is_empty()).then(|| response(answers, vec![]))
}

/// Drives `browser` to `until`; `answer` may reply to each query sent.
fn drive(
    browser: &mut Browser,
    from: u64,
    until: u64,
    mut answer: impl FnMut(&Message) -> Option<Vec<u8>>,
) -> Vec<(u64, IfIndex, Message)> {
    let mut sent = Vec::new();
    let mut now = from;
    for _ in 0..1_000_000 {
        let Some(deadline) = browser.next_deadline() else {
            break;
        };
        if deadline > until {
            break;
        }
        now = now.max(deadline);
        while let Some(t) = browser.poll_transmit(now) {
            let m = Message::parse(&t.bytes).unwrap();
            if let Some(reply) = answer(&m) {
                browser.handle(t.interface, peer(), &reply, now);
            }
            sent.push((now, t.interface, m));
        }
    }
    sent
}

fn found_amp(browser: &mut Browser) -> bool {
    std::iter::from_fn(|| browser.poll_event())
        .any(|e| matches!(&e, BrowseEvent::Found(i) if i.instance == "amp-1"))
}

#[test]
fn fake_ptrs_cannot_stall_resolution() {
    let mut browser = browser_with(BrowseLimits::default());
    let fakes = (0..32).map(|i| ptr(&format!("fake-{i}"), 4500)).collect();
    let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66)), 5353);
    browser.handle(IF1, from, &response(fakes, vec![]), 0);
    browser.handle(
        IF1,
        peer(),
        &response(vec![ptr("amp-1", 4500)], vec![]),
        100,
    );
    let sent = drive(&mut browser, 100, 20_000, amp_answers);
    let first = sent
        .iter()
        .find(|(_, _, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, _, _)| *t);
    // Bound: the 32 fakes hold every place for at most 8.12 s (four
    // queries, then a second for the answer); amp-1 is next.
    assert!(first.is_some_and(|t| t <= 8_240), "{first:?}");
    assert!(found_amp(&mut browser));
}

#[test]
fn hundred_unresolved_all_asked() {
    let mut browser = browser_with(BrowseLimits::default());
    let ptrs = (0..100).map(|i| ptr(&format!("dev-{i}"), 4500)).collect();
    browser.handle(IF1, peer(), &response(ptrs, vec![]), 0);
    let sent = drive(&mut browser, 0, 40_000, |_| None);
    for i in 0..100 {
        let asked = sent
            .iter()
            .any(|(_, _, m)| asks(m, &instance(&format!("dev-{i}")), TYPE_SRV));
        assert!(asked, "dev-{i} never asked");
    }
}

#[test]
fn empty_packets_count_nothing() {
    let mut browser = browser_with(BrowseLimits::default());
    let ptrs = (0..100).map(|i| ptr(&format!("dev-{i}"), 4500)).collect();
    browser.handle(IF1, peer(), &response(ptrs, vec![]), 0);
    let before = browser.dropped();
    browser.handle(IF1, peer(), &response(vec![], vec![]), 10);
    browser.handle(IF1, peer(), &response(vec![], vec![]), 20);
    assert_eq!(browser.dropped(), before);
}

#[test]
fn record_with_one_second_left_not_known_answer() {
    let mut browser = browser_with(BrowseLimits::default());
    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 1)], vec![]), 0);
    let sent = drive(&mut browser, 0, 150, |_| None);
    let browse = sent
        .iter()
        .find(|(_, _, m)| asks(m, &name("_oca._tcp.local"), TYPE_PTR))
        .unwrap();
    assert!(browse.2.answers.is_empty(), "{:?}", browse.2.answers);
}

#[test]
fn progress_protects_from_displacement() {
    let mut browser = browser_with(BrowseLimits::default());
    browser.handle(
        IF1,
        peer(),
        &response(
            vec![ptr("amp-1", 4500), srv("amp-1", "amp-1.local", 120)],
            vec![],
        ),
        0,
    );
    let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66)), 5353);
    for p in 0..3 {
        let fakes = (0..90)
            .map(|i| ptr(&format!("fake-{p}-{i}"), 4500))
            .collect();
        browser.handle(IF1, from, &response(fakes, vec![]), 10 + p);
    }
    browser.handle(
        IF1,
        peer(),
        &response(vec![txt("amp-1", 4500), a("amp-1.local", AMP, 120)], vec![]),
        50,
    );
    assert!(found_amp(&mut browser));
}

#[test]
fn transmit_bound_serves_every_interface() {
    let mut limits = BrowseLimits::default();
    limits.max_transmits = 2;
    let mut browser = Browser::new(vec![oca()], limits);
    for i in 0..16 {
        browser.interface_up(IfIndex(i), &[Ipv4Addr::new(192, 0, 2, i as u8 + 1)], 0);
    }
    // The driver is late: every interface is due in the same tick.
    let mut sent = Vec::new();
    while let Some(t) = browser.poll_transmit(500) {
        sent.push((500, t.interface, Message::parse(&t.bytes).unwrap()));
    }
    sent.extend(drive(&mut browser, 500, 60_000, |_| None));
    for i in 0..16 {
        let n = sent.iter().filter(|(_, at, _)| *at == IfIndex(i)).count();
        assert!(n >= 5, "interface {i} sent {n}");
    }
}

#[test]
fn ttl_clamped_to_75_min() {
    let mut browser = browser_with(BrowseLimits::default());
    let week = 7 * 24 * 3600;
    browser.handle(
        IF1,
        peer(),
        &response(
            vec![ptr("amp-1", week)],
            vec![
                srv("amp-1", "amp-1.local", week),
                txt("amp-1", week),
                a("amp-1.local", AMP, week),
            ],
        ),
        0,
    );
    assert!(found_amp(&mut browser));
    drive(&mut browser, 0, 4_499_999, |_| None);
    assert!(browser.poll_event().is_none());
    drive(&mut browser, 4_499_999, 4_500_000, |_| None);
    let events: Vec<_> = std::iter::from_fn(|| browser.poll_event()).collect();
    assert!(
        matches!(&events[..], [BrowseEvent::Lost { .. }]),
        "{events:?}"
    );
}

#[test]
fn additionals_like_a_real_responder() {
    let mut browser = browser_with(BrowseLimits::default());
    browser.handle(
        IF1,
        peer(),
        &response(
            vec![ptr("amp-1", 4500)],
            vec![
                srv("amp-1", "amp-1.local", 120),
                txt("amp-1", 4500),
                a("amp-1.local", AMP, 120),
            ],
        ),
        0,
    );
    assert!(found_amp(&mut browser));
}

#[test]
fn separate_packets_worst_order() {
    let mut browser = browser_with(BrowseLimits::default());
    for (at, record) in [
        a("amp-1.local", AMP, 120),
        txt("amp-1", 4500),
        srv("amp-1", "amp-1.local", 120),
        ptr("amp-1", 4500),
    ]
    .into_iter()
    .enumerate()
    {
        browser.handle(IF1, peer(), &response(vec![record], vec![]), at as u64);
    }
    // What came before the PTR is asked again, and answered.
    drive(&mut browser, 3, 3_000, amp_answers);
    assert!(found_amp(&mut browser));
}

#[test]
fn refresh_jitter_spreads() {
    let mut browser = browser_with(BrowseLimits::default());
    for i in 0..40 {
        let label = format!("amp-{i}");
        let host = format!("amp-{i}.local");
        browser.handle(
            IF1,
            peer(),
            &response(
                vec![
                    ptr(&label, 100),
                    srv(&label, &host, 100),
                    txt(&label, 100),
                    a(&host, AMP, 100),
                ],
                vec![],
            ),
            0,
        );
    }
    let sent = drive(&mut browser, 0, 84_000, |_| None);
    let times: Vec<u64> = sent
        .iter()
        .filter(|(_, _, m)| m.questions.iter().any(|q| q.record_type == TYPE_SRV))
        .map(|(t, _, _)| *t)
        .collect();
    assert!(
        times.iter().all(|t| (80_000..=82_000).contains(t)),
        "{times:?}"
    );
    let spread = times.iter().max().unwrap() - times.iter().min().unwrap();
    assert!(spread >= 500, "{times:?}");
}

#[test]
fn refresh_storm_batched() {
    let mut browser = browser_with(BrowseLimits::default());
    for i in 0..256 {
        let label = format!("amp-{i}");
        let host = format!("amp-{i}.local");
        browser.handle(
            IF1,
            peer(),
            &response(
                vec![
                    ptr(&label, 120),
                    srv(&label, &host, 120),
                    txt(&label, 120),
                    a(&host, AMP, 120),
                ],
                vec![],
            ),
            0,
        );
    }
    drive(&mut browser, 0, 90_000, |_| None);
    let sent = drive(&mut browser, 90_000, 125_000, |_| None);
    // Each instance's SRV asked at 80, 85, 90 and 95 % (96-114 s).
    for i in [0, 100, 255] {
        let srv = sent
            .iter()
            .filter(|(_, _, m)| asks(m, &instance(&format!("amp-{i}")), TYPE_SRV))
            .count();
        assert_eq!(srv, 4, "amp-{i}");
    }
    let questions: usize = sent.iter().map(|(_, _, m)| m.questions.len()).sum();
    assert!(questions >= 4 * 256 * 3, "{questions}");
    assert!(sent.len() <= 400, "{} packets", sent.len());
}

#[test]
fn many_types_many_interfaces_share_packets() {
    let types = (0..32)
        .map(|t| ServiceType::new(&format!("_s{t}._tcp"), "local").unwrap())
        .collect();
    let mut browser = Browser::new(types, BrowseLimits::default());
    for i in 0..16 {
        browser.interface_up(IfIndex(i), &[Ipv4Addr::new(192, 0, 2, i as u8 + 1)], 0);
    }
    let sent = drive(&mut browser, 0, 200, |_| None);
    let questions: usize = sent.iter().map(|(_, _, m)| m.questions.len()).sum();
    assert_eq!(questions, 512);
    assert!(sent.len() <= 16, "{} packets", sent.len());
    let sent = drive(&mut browser, 200, 7_200_000, |_| None);
    let zero = sent.iter().filter(|(_, i, _)| *i == IfIndex(0)).count();
    assert!(zero <= 14, "{zero}");
}

#[test]
fn doomed_not_known_answer() {
    // A goodbye in the very millisecond a browse query goes: the record
    // has a full second left, but is withdrawn, so it is not offered.
    let mut browser = browser_with(BrowseLimits::default());
    browser.handle(
        IF1,
        peer(),
        &response(
            vec![ptr("amp-1", 4500), ptr("amp-2", 4500), ptr("amp-3", 4500)],
            vec![],
        ),
        0,
    );
    // The second browse query goes exactly a second after the first.
    let sent = drive(&mut browser, 0, 150, |_| None);
    let first = sent
        .iter()
        .find(|(_, _, m)| asks(m, &name("_oca._tcp.local"), TYPE_PTR))
        .unwrap()
        .0;
    let at = first + 1000;
    drive(&mut browser, 150, at - 1, |_| None);
    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 0)], vec![]), at);
    // A doomed record has at most a second left, so the half-TTL rule
    // leaves it out too, except one of a TTL of 1 s withdrawn at once:
    // only its being withdrawn keeps it out.
    browser.handle(IF1, peer(), &response(vec![ptr("amp-4", 1)], vec![]), at);
    browser.handle(IF1, peer(), &response(vec![ptr("amp-4", 0)], vec![]), at);
    let mut sent = Vec::new();
    while let Some(t) = browser.poll_transmit(at) {
        sent.push(Message::parse(&t.bytes).unwrap());
    }
    let browse = sent
        .iter()
        .find(|m| asks(m, &name("_oca._tcp.local"), TYPE_PTR))
        .expect("browse query due");
    let known: Vec<_> = browse.answers.iter().map(|r| r.data.clone()).collect();
    assert_eq!(
        known,
        vec![
            RecordData::Ptr(instance("amp-2")),
            RecordData::Ptr(instance("amp-3"))
        ]
    );
    let _ = (TYPE_A, TYPE_TXT);
}

#[test]
fn places_go_to_the_longest_waiting() {
    let mut browser = browser_with(BrowseLimits::default());
    let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66)), 5353);
    let fakes: Vec<Record> = (0..32).map(|i| ptr(&format!("fake-{i}"), 4500)).collect();
    browser.handle(IF1, from, &response(fakes.clone(), vec![]), 0);
    let devices = (0..40).map(|i| ptr(&format!("dev-{i}"), 4500)).collect();
    browser.handle(IF1, peer(), &response(devices, vec![]), 100);
    let mut sent = drive(&mut browser, 100, 9_000, |_| None);
    // The fakes, parked by now, come again: they wait behind the
    // devices that have waited since 100 ms.
    browser.handle(IF1, from, &response(fakes, vec![]), 9_000);
    sent.extend(drive(&mut browser, 9_000, 17_000, |_| None));
    for i in 0..40 {
        let asked = sent
            .iter()
            .any(|(_, _, m)| asks(m, &instance(&format!("dev-{i}")), TYPE_SRV));
        assert!(asked, "dev-{i} not asked by 17 s");
    }
}
