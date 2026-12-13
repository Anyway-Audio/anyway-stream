// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What the browser costs in CPU with its tables full, printed; ignored
//! by default. Run in a release build:
//! `cargo test --release -p paradiso-dns --test browser_bench -- --ignored --nocapture`

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Instant;

use paradiso_dns::browser::{BrowseLimits, Browser, IfIndex, ServiceType};
use paradiso_dns::{Message, Name, Record, RecordData, Txt};

const IF1: IfIndex = IfIndex(1);

fn name(text: &str) -> Name {
    Name::new(text).unwrap()
}

fn host(instance: usize, srv: usize) -> String {
    format!("host-{instance}-{srv}.local")
}

fn address(host: usize) -> Ipv4Addr {
    Ipv4Addr::new(198, 51, (host / 250) as u8, (host % 250) as u8 + 1)
}

/// 256 instances, each with 4 SRV records to hosts of their own and 8
/// addresses per host: the default limits, full.
fn full_browser() -> (Browser, SocketAddr) {
    let mut browser = Browser::new(
        vec![ServiceType::new("_oca._tcp", "local").unwrap()],
        BrowseLimits::default(),
    );
    browser.interface_up(IF1, &[Ipv4Addr::new(192, 0, 2, 1)], 0);
    let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 5353);
    let service = name("_oca._tcp.local");
    for i in 0..256 {
        let instance = Name::instance(&format!("amp-{i}"), &service).unwrap();
        let mut message = Message::response();
        message.answers.push(Record::new(
            service.clone(),
            4500,
            RecordData::Ptr(instance.clone()),
        ));
        message.answers.push(Record::new(
            instance.clone(),
            4500,
            RecordData::Txt(Txt::new([&b"txtvers=1"[..]]).unwrap()),
        ));
        for s in 0..4 {
            message.answers.push(Record::new(
                instance.clone(),
                120,
                RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port: 30000,
                    target: name(&host(i, s)),
                },
            ));
        }
        browser.handle(IF1, from, &message.write().unwrap(), 1);
        let mut message = Message::response();
        for s in 0..4 {
            for a in 0..8 {
                message.answers.push(Record::new(
                    name(&host(i, s)),
                    120,
                    RecordData::A(address((i * 4 + s) * 8 + a)),
                ));
            }
        }
        browser.handle(IF1, from, &message.write().unwrap(), 1);
    }
    while browser.poll_transmit(1).is_some() {}
    while browser.poll_event().is_some() {}
    assert_eq!(browser.instances().count(), 256);
    (browser, from)
}

/// The median and the largest of `runs` timings of `f`, in
/// microseconds.
fn time(runs: usize, mut f: impl FnMut(u64)) -> (f64, f64) {
    let mut times: Vec<f64> = (0..runs)
        .map(|run| {
            let start = Instant::now();
            f(run as u64);
            start.elapsed().as_secs_f64() * 1e6
        })
        .collect();
    times.sort_by(f64::total_cmp);
    (times[runs / 2], times[runs - 1])
}

#[test]
#[ignore = "a measurement: run in release with --ignored --nocapture"]
fn browser_cpu() {
    let (mut browser, from) = full_browser();
    let wrong_port = SocketAddr::new(from.ip(), 5354);
    let mut empty = Message::response().write().unwrap();
    let garbage = [0x12, 0x34, 0x56];
    let mut now = 2;

    let report = |label: &str, (median, worst): (f64, f64)| {
        eprintln!("browser_cpu: {label}: median {median:.3} us, worst {worst:.3} us")
    };

    let packet = Message::parse(&{
        let mut m = Message::response();
        m.answers.push(Record::new(
            name("_oca._tcp.local"),
            4500,
            RecordData::Ptr(name("x._oca._tcp.local")),
        ));
        m.write().unwrap()
    })
    .unwrap()
    .write()
    .unwrap();
    report(
        "rejected, wrong port",
        time(2000, |_| browser.handle(IF1, wrong_port, &packet, now)),
    );
    report(
        "rejected, 3 garbage bytes",
        time(2000, |_| browser.handle(IF1, from, &garbage, now)),
    );
    report(
        "rejected, empty response",
        time(2000, |_| browser.handle(IF1, from, &empty, now)),
    );
    empty.clear();
    now += 1;
    while browser.poll_transmit(now).is_some() {}
    report(
        "poll_transmit, nothing due",
        time(2000, |_| {
            let _ = browser.poll_transmit(now);
        }),
    );

    // 90 A records for held hosts: addresses they already have.
    let mut message = Message::response();
    for h in 0..90 {
        let (i, s) = (h / 4, h % 4);
        message.answers.push(Record::new(
            name(&host(i, s)),
            120,
            RecordData::A(address((i * 4 + s) * 8)),
        ));
    }
    let bytes = message.write().unwrap();
    report(
        "accepted, 90 A records for held hosts",
        time(500, |run| {
            browser.handle(IF1, from, &bytes, now + run);
        }),
    );

    // 90 PTRs for instances not held, into a full table: each run new
    // names, so each must find room or be dropped.
    let service = name("_oca._tcp.local");
    report(
        "accepted, 90 new bare PTRs into a full table",
        time(500, |run| {
            let mut message = Message::response();
            for k in 0..90 {
                let instance = Name::instance(&format!("new-{run}-{k}"), &service).unwrap();
                message.answers.push(Record::new(
                    service.clone(),
                    4500,
                    RecordData::Ptr(instance),
                ));
            }
            let bytes = message.write().unwrap();
            browser.handle(IF1, from, &bytes, now + 500 + run);
        }),
    );

    // Every SRV and A record (TTL 120 s) of all 256 instances expiring
    // in one call, on a fresh full table each run.
    let mut fresh: Vec<Browser> = (0..20).map(|_| full_browser().0).collect();
    report(
        "handle_timeout, all 256 instances' SRV and A expiring",
        time(20, |run| {
            fresh[run as usize].handle_timeout(121_000);
        }),
    );
    // Then their PTRs too (TTL 4500 s): all 256 instances lost at once.
    report(
        "handle_timeout, all 256 instances expiring",
        time(20, |run| {
            fresh[run as usize].handle_timeout(4_501_000);
        }),
    );
}

/// Packets and questions sent while `browser` runs from `from` to
/// `until`, by interface.
fn count(browser: &mut Browser, from: u64, until: u64) -> (usize, usize, Vec<(u32, usize)>) {
    let (mut packets, mut questions) = (0, 0);
    let mut by_interface = std::collections::BTreeMap::new();
    let mut now = from;
    while let Some(deadline) = browser.next_deadline() {
        if deadline > until {
            break;
        }
        now = now.max(deadline);
        while let Some(t) = browser.poll_transmit(now) {
            packets += 1;
            questions += Message::parse(&t.bytes).unwrap().questions.len();
            *by_interface.entry(t.interface.0).or_insert(0) += 1;
        }
    }
    (packets, questions, by_interface.into_iter().collect())
}

#[test]
#[ignore = "a measurement: run with --ignored --nocapture"]
fn browser_storms() {
    // 256 complete sets, every record with a TTL of 120 s.
    let mut browser = Browser::new(
        vec![ServiceType::new("_oca._tcp", "local").unwrap()],
        BrowseLimits::default(),
    );
    browser.interface_up(IF1, &[Ipv4Addr::new(192, 0, 2, 1)], 0);
    let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 5353);
    let service = name("_oca._tcp.local");
    for i in 0..256 {
        let instance = Name::instance(&format!("amp-{i}"), &service).unwrap();
        let host = name(&format!("amp-{i}.local"));
        let mut message = Message::response();
        message.answers = vec![
            Record::new(service.clone(), 120, RecordData::Ptr(instance.clone())),
            Record::new(
                instance.clone(),
                120,
                RecordData::Txt(Txt::new([&b"a=1"[..]]).unwrap()),
            ),
            Record::new(
                instance,
                120,
                RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port: 1,
                    target: host.clone(),
                },
            ),
            Record::new(host, 120, RecordData::A(address(i))),
        ];
        browser.handle(IF1, from, &message.write().unwrap(), 0);
    }
    count(&mut browser, 0, 90_000);
    let (packets, questions, _) = count(&mut browser, 90_000, 125_000);
    eprintln!("browser_storms: refresh, 256 sets of TTL 120 s, 90-125 s: {packets} packets, {questions} questions");

    // 32 types on 16 interfaces.
    let types = (0..32)
        .map(|t| ServiceType::new(&format!("_s{t}._tcp"), "local").unwrap())
        .collect();
    let mut browser = Browser::new(types, BrowseLimits::default());
    for i in 0..16 {
        browser.interface_up(IfIndex(i), &[Ipv4Addr::new(192, 0, 2, i as u8 + 1)], 0);
    }
    let (packets, questions, _) = count(&mut browser, 0, 200);
    eprintln!("browser_storms: 32 types x 16 interfaces, first 200 ms: {packets} packets, {questions} questions");
    let (_, _, by_interface) = count(&mut browser, 200, 7_200_000);
    eprintln!(
        "browser_storms: same, interface 0 over 2 h: {} packets",
        by_interface
            .iter()
            .find(|(i, _)| *i == 0)
            .map_or(0, |(_, n)| *n)
    );
}
