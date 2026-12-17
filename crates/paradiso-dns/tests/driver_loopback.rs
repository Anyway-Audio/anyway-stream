// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Drivers in one process, on real sockets, talking over loopback:
//! one registers, another browses.
//!
//! Built only with the `test-hooks` feature, ignored by default, and each
//! test that opens a socket does nothing unless `PARADISO_MDNS_TESTS=1`:
//!
//! `PARADISO_MDNS_TESTS=1 cargo test -p paradiso-dns --features test-hooks --test driver_loopback -- --ignored --nocapture`
//!
//! With `PARADISO_MDNS_TESTS=1` a test fails, never skips, if the drivers
//! cannot hear each other (no loopback multicast, say).
//!
//! Never on a real network, and never beside the system's responder:
//! every driver here is started by `Mdns::start_for_test`, which uses the
//! loopback interface only, a group (239.255.83.x) and a port (47300 +
//! x) of each test's own instead of 224.0.0.251 and 5353, a multicast
//! time to live of 0 (looped back to this machine's sockets, never
//! transmitted) and unicast to loopback addresses only.

use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use paradiso_dns::browser::{BrowseEvent, ServiceInfo};
use paradiso_dns::driver::{list_interfaces, BrowseHandle, Mdns, MdnsConfig, TestNetwork};
use paradiso_dns::responder::{Responder, ResponderEvent, ResponderLimits, ServiceSpec};
use paradiso_dns::sd::{IfIndex, ServiceType};
use paradiso_dns::{Message, Name, Txt};

fn enabled() -> bool {
    let on = std::env::var("PARADISO_MDNS_TESTS").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set PARADISO_MDNS_TESTS=1 to run");
    }
    on
}

/// Each test's own group and port.
fn network(test: u8) -> TestNetwork {
    TestNetwork {
        group: Ipv4Addr::new(239, 255, 83, test),
        port: 47300 + u16::from(test),
    }
}

fn driver(test: u8, host: &str, seed: u64) -> Mdns {
    driver_with(test, host, seed, |_| {})
}

fn driver_with(test: u8, host: &str, seed: u64, change: impl FnOnce(&mut MdnsConfig)) -> Mdns {
    let mut config = MdnsConfig::default();
    config.host = Some(Name::new(host).unwrap());
    config.seed = Some(seed);
    change(&mut config);
    Mdns::start_for_test(config, network(test)).expect("a test driver starts")
}

fn service_type() -> ServiceType {
    ServiceType::new("_paradiso-test._tcp", "local").unwrap()
}

fn spec(instance: &str, port: u16, txt: &[&str]) -> ServiceSpec {
    let mut spec = ServiceSpec::new(instance, service_type(), port);
    spec.txt = Txt::new(txt.iter().map(|s| s.as_bytes())).unwrap();
    spec
}

fn loopback_index() -> IfIndex {
    list_interfaces()
        .unwrap()
        .into_iter()
        .find(|i| i.loopback && i.ipv4().contains(&Ipv4Addr::LOCALHOST))
        .expect("a loopback interface with 127.0.0.1")
        .index
}

/// The first event `wanted` takes within `limit`, and when it came.
fn wait_for(
    browse: &BrowseHandle,
    limit: Duration,
    mut wanted: impl FnMut(&BrowseEvent) -> bool,
) -> Option<(BrowseEvent, Duration)> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Some(event) = browse.recv_timeout(Duration::from_millis(50)) {
            if wanted(&event) {
                return Some((event, start.elapsed()));
            }
        }
    }
    None
}

fn found_named(name: &'static str) -> impl FnMut(&BrowseEvent) -> bool {
    move |event| matches!(event, BrowseEvent::Found(info) if info.instance == name)
}

fn info(event: BrowseEvent) -> ServiceInfo {
    match event {
        BrowseEvent::Found(info) | BrowseEvent::Updated(info) => info,
        other => panic!("not found or updated: {other:?}"),
    }
}

#[test]
fn a_test_driver_refuses_the_real_group_and_port() {
    for network in [
        TestNetwork {
            group: Ipv4Addr::new(239, 255, 83, 1),
            port: 5353,
        },
        TestNetwork {
            group: Ipv4Addr::new(224, 0, 0, 251),
            port: 47301,
        },
        TestNetwork {
            group: Ipv4Addr::new(192, 0, 2, 1),
            port: 47301,
        },
    ] {
        let error = Mdns::start_for_test(MdnsConfig::default(), network).unwrap_err();
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidInput,
            "{network:?}"
        );
    }
}

/// The bound: a responder is live about 0.8 s after registering (a random
/// 0-250 ms, three probes 250 ms apart, then its announcement), and a
/// browse resolves from the announcement; 5 s allows for a loaded machine.
const RESOLVE_BOUND: Duration = Duration::from_secs(5);

#[test]
#[ignore]
fn a_service_registered_is_browsed_and_resolved() {
    if !enabled() {
        return;
    }
    let publisher = driver(2, "alpha-test.local", 1);
    let browser = driver(2, "beta-test.local", 2);
    let browse = browser.browse(vec![service_type()]).unwrap();
    let started = Instant::now();
    let registration = publisher
        .register(spec("Desk Mix", 9000, &["txtvers=1", "mode=a"]))
        .unwrap();

    let (event, after) =
        wait_for(&browse, RESOLVE_BOUND, found_named("Desk Mix")).expect("found and resolved");
    println!("browse to resolve: {} ms", after.as_millis());
    let found = info(event);
    assert_eq!(found.host.to_string(), "alpha-test.local");
    assert_eq!(found.port, 9000);
    assert_eq!(found.txt.get("mode"), Some(Some(&b"a"[..])));
    assert_eq!(found.txt.get("txtvers"), Some(Some(&b"1"[..])));
    assert_eq!(found.addresses, [IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    // The interface the driver passed to the state machine is loopback's.
    assert_eq!(found.interface, loopback_index());

    let live = Instant::now();
    while !registration.is_live() && live.elapsed() < RESOLVE_BOUND {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(registration.is_live());
    assert_eq!(registration.instance(), "Desk Mix");
    let mut events = Vec::new();
    while let Some(event) = registration.next_event() {
        events.push(event);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ResponderEvent::Live { instance, .. } if instance == "Desk Mix")),
        "{events:?}"
    );
    println!("register to live: {} ms", started.elapsed().as_millis());

    for (name, mdns) in [("publisher", &publisher), ("browser", &browser)] {
        let stats = mdns.stats().unwrap();
        println!("{name}: {stats:?}");
        assert_eq!(
            stats.interfaces,
            [(loopback_index(), vec![Ipv4Addr::LOCALHOST])]
        );
        assert!(stats.sent > 0 && stats.accepted > 0, "{stats:?}");
        assert_eq!(stats.wrong_interface + stats.off_link + stats.truncated, 0);
        assert_eq!(stats.send_errors + stats.refused, 0, "{stats:?}");
    }
}

#[test]
#[ignore]
fn a_txt_update_is_seen() {
    if !enabled() {
        return;
    }
    let publisher = driver(3, "alpha-test.local", 3);
    let browser = driver(3, "beta-test.local", 4);
    let browse = browser.browse(vec![service_type()]).unwrap();
    let registration = publisher
        .register(spec("Desk Mix", 9000, &["mode=a"]))
        .unwrap();
    wait_for(&browse, RESOLVE_BOUND, found_named("Desk Mix")).expect("found");

    let updated_at = Instant::now();
    registration
        .update(Some(Txt::new([&b"mode=b"[..]]).unwrap()), Some(9001))
        .unwrap();
    // The new TXT and port can be seen one after the other (an answer
    // with the old SRV, sent just before the update, may arrive around
    // its announcement), each an Updated of its own: wait for one with
    // both, and count those before it.
    let mut updates = 0;
    let (event, after) = wait_for(&browse, Duration::from_secs(3), |event| {
        let BrowseEvent::Updated(info) = event else {
            return false;
        };
        updates += 1;
        info.txt.get("mode") == Some(Some(&b"b"[..])) && info.port == 9001
    })
    .expect("updated with the new TXT and port");
    println!(
        "update seen after {} ms ({} ms from the call), in {updates} Updated event(s)",
        after.as_millis(),
        updated_at.elapsed().as_millis()
    );
    let updated = info(event);
    assert_eq!(updated.txt.get("mode"), Some(Some(&b"b"[..])));
    assert_eq!(updated.port, 9001);
}

#[test]
#[ignore]
fn an_unregistered_service_is_lost() {
    if !enabled() {
        return;
    }
    let publisher = driver(4, "alpha-test.local", 5);
    let browser = driver(4, "beta-test.local", 6);
    let browse = browser.browse(vec![service_type()]).unwrap();
    let registration = publisher.register(spec("Desk Mix", 9000, &[])).unwrap();
    wait_for(&browse, RESOLVE_BOUND, found_named("Desk Mix")).expect("found");

    registration.unregister();
    // A goodbye's records are dropped a second after it (RFC 6762 §10.1).
    let (_, after) = wait_for(
        &browse,
        Duration::from_secs(3),
        |event| matches!(event, BrowseEvent::Lost { instance, .. } if instance == "Desk Mix"),
    )
    .expect("lost by its goodbye");
    println!("unregister to lost: {} ms", after.as_millis());
    assert!(after < Duration::from_millis(2500));
}

#[test]
#[ignore]
fn a_name_conflict_ends_with_distinct_names() {
    if !enabled() {
        return;
    }
    let first = driver(5, "alpha-test.local", 7);
    let second = driver(5, "beta-test.local", 8);
    let watcher = driver(5, "gamma-test.local", 9);
    let browse = watcher.browse(vec![service_type()]).unwrap();
    let one = first.register(spec("Mix", 9000, &[])).unwrap();
    let two = second.register(spec("Mix", 9002, &[])).unwrap();

    let start = Instant::now();
    while !(one.is_live() && two.is_live()) && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(one.is_live() && two.is_live(), "both live");
    println!(
        "settled after {} ms: {:?} and {:?}",
        start.elapsed().as_millis(),
        one.instance(),
        two.instance()
    );
    assert_ne!(one.instance(), two.instance());
    let mut renamed = 0;
    for registration in [&one, &two] {
        while let Some(event) = registration.next_event() {
            if let ResponderEvent::Renamed { from, to, .. } = event {
                assert_eq!(from, "Mix");
                assert_eq!(to, "Mix (2)");
                renamed += 1;
            }
        }
    }
    assert_eq!(renamed, 1);

    // The watcher finds both, under distinct names, at their own ports.
    let mut seen = std::collections::BTreeMap::new();
    let limit = Instant::now();
    while seen.len() < 2 && limit.elapsed() < RESOLVE_BOUND {
        if let Some(BrowseEvent::Found(info) | BrowseEvent::Updated(info)) =
            browse.recv_timeout(Duration::from_millis(50))
        {
            seen.insert(info.instance.clone(), info.port);
        }
    }
    let names: Vec<&String> = seen.keys().collect();
    assert_eq!(names, ["Mix", "Mix (2)"]);
    assert_ne!(seen["Mix"], seen["Mix (2)"]);
}

#[test]
#[ignore]
fn shutdown_and_drop_join_quickly_and_say_goodbye() {
    if !enabled() {
        return;
    }
    let browser = driver(6, "beta-test.local", 10);
    let browse = browser.browse(vec![service_type()]).unwrap();

    let publisher = driver(6, "alpha-test.local", 11);
    let _registration = publisher.register(spec("Stage", 9000, &[])).unwrap();
    wait_for(&browse, RESOLVE_BOUND, found_named("Stage")).expect("found");
    let start = Instant::now();
    publisher.shutdown();
    let shutdown = start.elapsed();
    println!("shutdown took {} ms", shutdown.as_millis());
    // The goodbyes take 250 ms; the thread may be asleep for 50 ms more.
    assert!(shutdown < Duration::from_millis(1000), "{shutdown:?}");
    assert!(publisher.stats().is_err(), "stopped");
    let (_, after) = wait_for(
        &browse,
        Duration::from_secs(3),
        |event| matches!(event, BrowseEvent::Lost { instance, .. } if instance == "Stage"),
    )
    .expect("lost by the shutdown's goodbye");
    println!("shutdown to lost: {} ms", after.as_millis());

    // Dropped: the same, from the last handle's drop.
    let publisher = driver(6, "delta-test.local", 12);
    let registration = publisher.register(spec("Booth", 9000, &[])).unwrap();
    wait_for(&browse, RESOLVE_BOUND, found_named("Booth")).expect("found");
    let start = Instant::now();
    drop(publisher);
    // The registration holds the driver: dropping it is the last.
    drop(registration);
    let dropped = start.elapsed();
    println!("drop took {} ms", dropped.as_millis());
    assert!(dropped < Duration::from_millis(1000), "{dropped:?}");
    wait_for(
        &browse,
        Duration::from_secs(3),
        |event| matches!(event, BrowseEvent::Lost { instance, .. } if instance == "Booth"),
    )
    .expect("lost by the goodbye");

    // A driver that only browsed stops as quickly.
    let start = Instant::now();
    drop(browse);
    drop(browser);
    let idle = start.elapsed();
    println!("drop of a browsing driver took {} ms", idle.as_millis());
    assert!(idle < Duration::from_millis(500), "{idle:?}");
}

#[test]
#[ignore]
fn a_slow_consumer_does_not_stall_the_thread() {
    if !enabled() {
        return;
    }
    const SERVICES: usize = 20;
    let publisher = driver(7, "alpha-test.local", 13);
    // Room for two events only.
    let browser = driver_with(7, "beta-test.local", 14, |c| c.event_capacity = 2);
    let slow = browser.browse(vec![service_type()]).unwrap();
    let names: Vec<String> = (0..SERVICES).map(|n| format!("Service {n}")).collect();
    let _registrations: Vec<_> = names
        .iter()
        .map(|name| publisher.register(spec(name, 9000, &[])).unwrap())
        .collect();

    // Nobody reads `slow` while all twenty are found: the thread still
    // answers at once and a second browse on it finds every one.
    let quick = browser.browse(vec![service_type()]).unwrap();
    let start = Instant::now();
    let mut found = std::collections::BTreeSet::new();
    while found.len() < SERVICES && start.elapsed() < Duration::from_secs(10) {
        if let Some(BrowseEvent::Found(info)) = quick.recv_timeout(Duration::from_millis(50)) {
            found.insert(info.instance);
        }
    }
    println!(
        "a second browse found {} of {SERVICES} in {} ms",
        found.len(),
        start.elapsed().as_millis()
    );
    assert_eq!(found.len(), SERVICES);
    let mut longest = Duration::ZERO;
    for _ in 0..20 {
        let asked = Instant::now();
        let stats = browser.stats().unwrap();
        longest = longest.max(asked.elapsed());
        assert_eq!(stats.browse_events_held, 1, "one event held for `slow`");
    }
    println!(
        "stats round trip with a stalled consumer: at most {} ms",
        longest.as_millis()
    );
    // The thread takes a command within COMMAND_POLL (50 ms).
    assert!(longest < Duration::from_millis(250), "{longest:?}");

    // Read at last, the slow browse has lost nothing: what waited in the
    // browser comes now, each instance once.
    let mut late = std::collections::BTreeSet::new();
    let start = Instant::now();
    while late.len() < SERVICES && start.elapsed() < Duration::from_secs(5) {
        if let Some(BrowseEvent::Found(info)) = slow.recv_timeout(Duration::from_millis(50)) {
            assert!(late.insert(info.instance), "each once");
        }
    }
    println!(
        "the slow browse, read late, gave {} of {SERVICES} in {} ms",
        late.len(),
        start.elapsed().as_millis()
    );
    assert_eq!(late, found);
}

/// The announcements a responder for `instance` on the address `at`
/// sends (state machine only, time simulated, nothing on a socket).
fn announcements(instance: &str, at: Ipv4Addr) -> Vec<Vec<u8>> {
    let mut responder = Responder::new(
        Name::new("gamma-test.local").unwrap(),
        8,
        ResponderLimits::default(),
    )
    .unwrap();
    assert!(responder.interface_up(IfIndex(1), &[at], 0));
    responder
        .register(spec(instance, 9000, &["txtvers=1"]), 0)
        .unwrap();
    let mut sent = Vec::new();
    for _ in 0..10_000 {
        let Some(due) = responder.next_deadline().filter(|due| *due <= 5_000) else {
            break;
        };
        while let Some(transmit) = responder.poll_transmit(due) {
            let message = Message::parse(&transmit.bytes).unwrap();
            if message.response && !message.answers.is_empty() {
                sent.push(transmit.bytes);
            }
        }
    }
    assert!(!sent.is_empty(), "the responder announced");
    sent
}

/// F-21 of the second security review: a response sent by unicast to the
/// browsing driver's port, from an address on its subnet and from the
/// multicast DNS port (as a spoofer off the link could), is not taken by
/// the browsers; the same response sent to the group is. On Linux the
/// unicast one does not reach the socket at all (it is bound to the
/// group); on Windows it does, and its destination, read with
/// `IP_PKTINFO`, keeps it from the browsers. Not on macOS: the sender is
/// 127.0.0.2, which macOS's lo0 does not hold unless it is given it.
#[test]
#[ignore]
#[cfg(not(target_os = "macos"))]
fn a_response_sent_by_unicast_is_not_browsed() {
    if !enabled() {
        return;
    }
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let network = network(8);
    let browser = driver(8, "beta-test.local", 8);
    let browse = browser.browse(vec![service_type()]).unwrap();
    let spoofer = Ipv4Addr::new(127, 0, 0, 2);
    let sent = announcements("Spoofed", spoofer);

    // From 127.0.0.2 and the test's port (the driver shows it to the
    // state machines as 5353), to 127.0.0.1, the driver's own address.
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    socket.set_reuse_address(true).unwrap();
    socket
        .bind(&SockAddr::from(SocketAddrV4::new(spoofer, network.port)))
        .unwrap();
    socket.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
    socket.set_multicast_ttl_v4(0).unwrap();
    socket.set_ttl(1).unwrap();
    let received_before = browser.stats().unwrap().received;
    let direct = SockAddr::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, network.port));
    for bytes in &sent {
        socket.send_to(bytes, &direct).unwrap();
    }
    assert!(
        wait_for(&browse, Duration::from_millis(1500), found_named("Spoofed")).is_none(),
        "a unicast response was browsed"
    );
    let stats = browser.stats().unwrap();
    println!("after the unicast responses: {stats:?}");
    if cfg!(windows) {
        // It did arrive: kept out by its destination, not by chance.
        assert!(stats.received > received_before, "{stats:?}");
    }

    let group = SockAddr::from(SocketAddrV4::new(network.group, network.port));
    for bytes in &sent {
        socket.send_to(bytes, &group).unwrap();
    }
    let (event, _) = wait_for(&browse, RESOLVE_BOUND, found_named("Spoofed"))
        .expect("the same response sent to the group is browsed");
    assert_eq!(info(event).port, 9000);
}
