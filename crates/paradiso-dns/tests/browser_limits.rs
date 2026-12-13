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

/// A TXT record for `label` that differs for each `n`, flushing the
/// one before.
fn fresh_txt(label: &str, n: u64) -> Record {
    let mut r = Record::new(
        instance(label),
        4500,
        RecordData::Txt(Txt::new([format!("n={n}").as_bytes()]).unwrap()),
    );
    r.cache_flush = true;
    r
}

/// 32 fakes take every place at 0; every `every` ms each gets a TXT it
/// did not hold (never an SRV). amp-1 comes at 1 s, answered by
/// `answer`. Returns when amp-1 was first asked for its SRV and when it
/// was found, if by `until`.
fn under_attack(
    every: u64,
    until: u64,
    mut answer: impl FnMut(&Message) -> Option<Vec<u8>>,
) -> (Option<u64>, Option<u64>) {
    let mut browser = browser_with(BrowseLimits::default());
    let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66)), 5353);
    let fakes: Vec<Record> = (0..32).map(|i| ptr(&format!("fake-{i}"), 4500)).collect();
    browser.handle(IF1, from, &response(fakes, vec![]), 0);
    let (mut asked, mut found) = (None, None);
    let mut now = 0;
    let mut n = 0;
    while now < until && found.is_none() {
        let next = now + every;
        if now <= 1_000 && 1_000 < next {
            let sent = drive(&mut browser, now, 1_000, &mut answer);
            asked = asked.or(sent
                .iter()
                .find(|(_, _, m)| asks(m, &instance("amp-1"), TYPE_SRV))
                .map(|(t, _, _)| *t));
            browser.handle(
                IF1,
                peer(),
                &response(vec![ptr("amp-1", 4500)], vec![]),
                1_000,
            );
        }
        let sent = drive(&mut browser, now, next, &mut answer);
        asked = asked.or(sent
            .iter()
            .find(|(_, _, m)| asks(m, &instance("amp-1"), TYPE_SRV))
            .map(|(t, _, _)| *t));
        now = next;
        n += 1;
        let feed = (0..32)
            .map(|i| fresh_txt(&format!("fake-{i}"), n))
            .collect();
        browser.handle(IF1, from, &response(feed, vec![]), now);
        if std::iter::from_fn(|| browser.poll_event())
            .any(|e| matches!(&e, BrowseEvent::Found(i) if i.instance == "amp-1"))
        {
            found = Some(now);
        }
    }
    (asked, found)
}

/// The bound on a place: four phases of at most 8.12 s each.
const PLACE_BUDGET: u64 = 4 * 8_120;

#[test]
fn fed_fakes_hold_places_a_bounded_time_500ms() {
    let (asked, found) = under_attack(500, 600_000, amp_answers);
    eprintln!("500 ms attack: amp-1 asked at {asked:?}, found at {found:?} ms");
    // Whatever the feed, amp-1 waits at most a place's budget, plus the
    // 20-120 ms before a first query. Here only the first TXT (at
    // 500 ms) fills a set the fakes had none of, so they start one more
    // phase, and give up at most 8.12 s after it.
    assert!(asked.is_some_and(|t| t <= PLACE_BUDGET + 120), "{asked:?}");
    assert!(
        asked.is_some_and(|t| t <= 500 + 8_120 + 120 + 120),
        "{asked:?}"
    );
    assert!(found.is_some(), "{found:?}");
}

#[test]
fn fed_fakes_hold_places_a_bounded_time_5s() {
    let (asked, found) = under_attack(5_000, 600_000, amp_answers);
    eprintln!("5 s attack: amp-1 asked at {asked:?}, found at {found:?} ms");
    assert!(asked.is_some_and(|t| t <= PLACE_BUDGET + 120), "{asked:?}");
    // The fakes park at 8.12 s, before the first feed at 5 s can count:
    // or, fed at 5 s while still asking, one phase more.
    assert!(
        asked.is_some_and(|t| t <= 5_000 + 8_120 + 120 + 120),
        "{asked:?}"
    );
    assert!(found.is_some(), "{found:?}");
}

/// A responder for amp-1 that stays silent for the first four queries
/// about it, then answers.
fn slow_amp() -> impl FnMut(&Message) -> Option<Vec<u8>> {
    let mut seen = 0;
    move |query: &Message| {
        let about = query
            .questions
            .iter()
            .any(|q| q.name == instance("amp-1") || q.name == name("amp-1.local"));
        if !about {
            return None;
        }
        seen += 1;
        if seen <= 4 {
            None
        } else {
            amp_answers(query)
        }
    }
}

#[test]
fn slow_device_found_after_retry() {
    let mut browser = browser_with(BrowseLimits::default());
    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 4500)], vec![]), 0);
    let mut answer = slow_amp();
    let mut found = None;
    let mut now = 0;
    while now < 120_000 && found.is_none() {
        drive(&mut browser, now, now + 100, &mut answer);
        now += 100;
        if std::iter::from_fn(|| browser.poll_event())
            .any(|e| matches!(&e, BrowseEvent::Found(i) if i.instance == "amp-1"))
        {
            found = Some(now);
        }
    }
    eprintln!("slow device found at {found:?} ms");
    // Parked at most 8.12 s after its place came; tried again 20 s
    // later; then found within a few queries.
    assert!(found.is_some_and(|t| t <= 30_000), "{found:?}");
}

#[test]
fn slow_device_found_under_attack() {
    let (_, found) = under_attack(500, 600_000, slow_amp());
    eprintln!("slow device under attack found at {found:?} ms");
    assert!(found.is_some_and(|t| t <= 120_000), "{found:?}");
}

#[test]
fn retries_never_starve_newcomers() {
    let mut browser = browser_with(BrowseLimits::default());
    let dead = (0..64).map(|i| ptr(&format!("dead-{i}"), 4500)).collect();
    browser.handle(IF1, peer(), &response(dead, vec![]), 0);
    drive(&mut browser, 0, 120_000, |_| None);
    browser.handle(
        IF1,
        peer(),
        &response(vec![ptr("amp-1", 4500)], vec![]),
        120_000,
    );
    let sent = drive(&mut browser, 120_000, 200_000, amp_answers);
    let asked = sent
        .iter()
        .find(|(_, _, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, _, _)| *t - 120_000);
    eprintln!("newcomer among 64 retrying: asked {asked:?} ms after it came");
    // Ahead of every retry: at most one place's budget.
    assert!(asked.is_some_and(|t| t <= PLACE_BUDGET + 120), "{asked:?}");
    assert!(found_amp(&mut browser));
}

#[test]
fn phases_are_limited() {
    // 32 fakes with no TXT, fed a first SRV (to 4 hosts) at 7 s, then a
    // first address for one host after another every 7 s: each fills a
    // set they had none of, but a place has at most four phases.
    let mut browser = browser_with(BrowseLimits::default());
    let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66)), 5353);
    let fakes: Vec<Record> = (0..32).map(|i| ptr(&format!("fake-{i}"), 4500)).collect();
    browser.handle(IF1, from, &response(fakes, vec![]), 0);
    browser.handle(
        IF1,
        peer(),
        &response(vec![ptr("amp-1", 4500)], vec![]),
        1_000,
    );
    let mut sent = drive(&mut browser, 0, 7_000, amp_answers);
    for step in 1..=4u64 {
        let now = step * 7_000;
        let feed: Vec<Record> = (0..32)
            .flat_map(|i| {
                if step == 1 {
                    (0..4)
                        .map(|h| srv(&format!("fake-{i}"), &format!("f{i}-{h}.local"), 4500))
                        .collect::<Vec<_>>()
                } else {
                    vec![a(&format!("f{i}-{}.local", step - 2), AMP, 4500)]
                }
            })
            .collect();
        browser.handle(IF1, from, &response(feed, vec![]), now);
        sent.extend(drive(&mut browser, now, now + 7_000, amp_answers));
    }
    let asked = sent
        .iter()
        .find(|(_, _, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, _, _)| *t);
    // Phases begin at 0, 7, 14 and 21 s; the fourth ends by 29.12 s.
    assert!(
        asked.is_some_and(|t| t <= 21_000 + 120 + 8_120 + 120),
        "{asked:?}"
    );
}

#[test]
fn newcomers_go_before_a_backlog_of_retries() {
    // One place, ten instances that never answer: by 120 s retries
    // queue for the place.
    let mut limits = BrowseLimits::default();
    limits.max_resolving = 1;
    let mut browser = browser_with(limits);
    let dead = (0..10).map(|i| ptr(&format!("dead-{i}"), 4500)).collect();
    browser.handle(IF1, peer(), &response(dead, vec![]), 0);
    drive(&mut browser, 0, 120_000, |_| None);
    browser.handle(
        IF1,
        peer(),
        &response(vec![ptr("amp-1", 4500)], vec![]),
        120_000,
    );
    let sent = drive(&mut browser, 120_000, 200_000, amp_answers);
    let asked = sent
        .iter()
        .find(|(_, _, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, _, _)| *t - 120_000);
    eprintln!("newcomer behind retries for one place: asked {asked:?} ms after it came");
    // The first place to free is its: within one phase.
    assert!(asked.is_some_and(|t| t <= 8_120 + 120), "{asked:?}");
}

#[test]
fn parked_retries_back_off() {
    // One instance that never answers: four queries a round; rounds 20,
    // 40, 80 and 160 s apart after each gives up: five in ten minutes.
    let mut browser = browser_with(BrowseLimits::default());
    browser.handle(IF1, peer(), &response(vec![ptr("dead", 4500)], vec![]), 0);
    let sent = drive(&mut browser, 0, 600_000, |_| None);
    let times: Vec<u64> = sent
        .iter()
        .filter(|(_, _, m)| asks(m, &instance("dead"), TYPE_SRV))
        .map(|(t, _, _)| *t)
        .collect();
    let rounds: Vec<u64> = times
        .iter()
        .enumerate()
        .filter(|(k, t)| *k == 0 || **t - times[k - 1] > 10_000)
        .map(|(_, t)| *t)
        .collect();
    assert_eq!(times.len(), 20, "{times:?}");
    assert_eq!(rounds.len(), 5, "{rounds:?}");
    for (k, pair) in rounds.windows(2).enumerate() {
        let gap = pair[1] - pair[0];
        let backoff = 20_000 << k;
        assert!(
            (backoff + 8_000..=backoff + 8_240).contains(&gap),
            "{rounds:?}"
        );
    }
}

#[test]
fn place_cap_binds_when_polled_late() {
    // A caller that runs the browser only every 5 s: each phase of the
    // one place stretches to about 20 s, and a fake fills an empty set
    // (SRV, TXT, then its host's address) just before each would end.
    // Only the 32.48 s cap from the grant ends its place.
    let mut limits = BrowseLimits::default();
    limits.max_resolving = 1;
    let mut browser = browser_with(limits);
    let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66)), 5353);
    browser.handle(IF1, from, &response(vec![ptr("fake", 4500)], vec![]), 0);
    browser.handle(
        IF1,
        peer(),
        &response(vec![ptr("amp-1", 4500)], vec![]),
        1_000,
    );
    let feeds = [
        (12_500, srv("fake", "fake.local", 4500)),
        (27_500, txt("fake", 4500)),
        (42_500, a("fake.local", Ipv4Addr::new(192, 0, 2, 67), 4500)),
    ];
    let mut asked = None;
    let mut now = 0;
    while now <= 120_000 {
        for (at, record) in &feeds {
            if now < *at && *at <= now + 5_000 {
                browser.handle(IF1, from, &response(vec![record.clone()], vec![]), *at);
            }
        }
        now += 5_000;
        while let Some(t) = browser.poll_transmit(now) {
            let m = Message::parse(&t.bytes).unwrap();
            if asked.is_none() && asks(&m, &instance("amp-1"), TYPE_SRV) {
                asked = Some(now);
            }
        }
    }
    // The fake parks at the first poll at or past 32.48 s (35 s); amp-1
    // is asked at the next (40 s).
    assert_eq!(asked, Some(40_000));
}

#[test]
fn back_off_resets_once_resolved() {
    let mut browser = browser_with(BrowseLimits::default());
    browser.handle(IF1, peer(), &response(vec![ptr("amp-1", 4500)], vec![]), 0);
    // Silent: parked at about 8.1 s, tried at 28.1 s, parked at about
    // 36.2 s; the next back-off would be 40 s.
    drive(&mut browser, 0, 40_000, |_| None);
    let all = vec![
        srv("amp-1", "amp-1.local", 4500),
        txt("amp-1", 4500),
        a("amp-1.local", AMP, 4500),
    ];
    browser.handle(IF1, peer(), &response(all, vec![]), 40_000);
    assert!(found_amp(&mut browser));
    // Its SRV withdrawn: it asks again, silent, and parks at about
    // 59.2 s. With the back-off reset it tries again 20 s later, not
    // 80 s later.
    let mut goodbye = srv("amp-1", "amp-1.local", 0);
    goodbye.ttl = 0;
    browser.handle(IF1, peer(), &response(vec![goodbye], vec![]), 50_000);
    let sent = drive(&mut browser, 50_000, 100_000, |_| None);
    let times: Vec<u64> = sent
        .iter()
        .filter(|(_, _, m)| asks(m, &instance("amp-1"), TYPE_SRV))
        .map(|(t, _, _)| *t)
        .collect();
    assert_eq!(times.len(), 8, "{times:?}");
    // 1 s after the 4th it parks; 20 s later it waits again; 20-120 ms
    // later it asks.
    let gap = times[4] - times[3];
    assert!((21_020..=21_120).contains(&gap), "{times:?}");
}
