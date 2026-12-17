// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The driver on multicast DNS's own port 5353, beside the system's
//! responder (Avahi or systemd-resolved on Linux, mDNSResponder on
//! macOS). Run by hand, by a person, on a machine whose responder is
//! running:
//!
//! `ANYWAY_STREAM_MDNS_SYSTEM_TESTS=1 cargo test -p anyway-dns --features std --test driver_system -- --ignored --nocapture --test-threads=1`
//!
//! Ignored by default, and each test does nothing unless
//! `ANYWAY_STREAM_MDNS_SYSTEM_TESTS=1`. Our drivers use the loopback interface
//! only (`InterfaceChoice::Addresses([127.0.0.1])`), so nothing they send
//! leaves the machine; but they share port 5353 with the system's
//! responder, and `daemon_lookups_still_work` asks the system's responder
//! to look up this machine's own name, which it may do with queries on
//! every network it serves. That is the daemon's doing, as it is for any
//! lookup on the machine.
//!
//! Two more are hand checks on a real interface, written for the macOS
//! list in the crate's README, and send on that interface's network:
//! `unicast_to_port_5353` (who gets a unicast query to port 5353 while
//! our driver shares the port) and `holds_a_registration` (a service
//! registered on the one interface whose address is in
//! `ANYWAY_STREAM_MDNS_INTERFACE`, held for `ANYWAY_STREAM_MDNS_HOLD` seconds,
//! 30 by default, with the driver's counts printed every 2 s; watch it
//! with `dns-sd -B _anyway-test._tcp` or `avahi-browse
//! _anyway-test._tcp`, and pull the interface to see it return).
//!
//! The lookup is `avahi-resolve-host-name -4 <host>.local` on Linux and
//! `dns-sd -G v4 <host>.local` on macOS (stopped after 5 s), or the
//! command in `ANYWAY_STREAM_MDNS_LOOKUP`, given the name as its argument; it
//! must print an IPv4 address.

#[path = "../../../testsupport/env_alias.rs"]
mod env_alias;

use std::net::{Ipv4Addr, UdpSocket};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyway_dns::browser::BrowseEvent;
use anyway_dns::driver::{InterfaceChoice, Mdns, MdnsConfig};
use anyway_dns::responder::ServiceSpec;
use anyway_dns::sd::ServiceType;
use anyway_dns::Name;

fn enabled() -> bool {
    let on = env_alias::var("ANYWAY_STREAM_MDNS_SYSTEM_TESTS").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set ANYWAY_STREAM_MDNS_SYSTEM_TESTS=1 to run (by hand, see the file)");
    }
    on
}

/// A driver on port 5353, on loopback only.
fn on_loopback(host: &str) -> Mdns {
    let mut config = MdnsConfig::default();
    config.host = Some(Name::new(host).unwrap());
    config.interfaces = InterfaceChoice::Addresses(vec![Ipv4Addr::LOCALHOST]);
    Mdns::start(config).expect("binds port 5353 beside the system's responder")
}

#[test]
#[ignore]
fn binds_beside_system_responder() {
    if !enabled() {
        return;
    }
    let publisher = on_loopback("anyway-system-test-a.local");
    let browser = on_loopback("anyway-system-test-b.local");
    let kind = ServiceType::new("_anyway-test._tcp", "local").unwrap();
    let browse = browser.browse(vec![kind.clone()]).unwrap();
    let _registration = publisher
        .register(ServiceSpec::new("System Test", kind, 9000))
        .unwrap();
    let start = Instant::now();
    let mut found = None;
    while found.is_none() && start.elapsed() < Duration::from_secs(5) {
        if let Some(BrowseEvent::Found(info)) = browse.recv_timeout(Duration::from_millis(50)) {
            found = Some(info);
        }
    }
    let found = found.expect("found on port 5353 beside the system's responder");
    println!("found after {} ms: {found:?}", start.elapsed().as_millis());
    for mdns in [&publisher, &browser] {
        println!("{:?}", mdns.stats().unwrap());
    }
}

/// This machine's own multicast DNS name. On macOS that is the local
/// host name (`scutil --get LocalHostName`), which need not be what
/// `hostname` prints.
fn host_name() -> String {
    let output = if cfg!(target_os = "macos") {
        Command::new("scutil")
            .args(["--get", "LocalHostName"])
            .output()
            .expect("scutil runs")
    } else {
        Command::new("hostname").output().expect("hostname runs")
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let label = text.trim().split('.').next().unwrap_or("").to_string();
    assert!(!label.is_empty(), "a host name");
    format!("{label}.local")
}

/// Runs the system's lookup of `name`: whether it printed an IPv4 address.
fn daemon_lookup(name: &str) -> bool {
    let (program, mut args): (String, Vec<String>) =
        match env_alias::var("ANYWAY_STREAM_MDNS_LOOKUP") {
            Ok(command) => (command, vec![]),
            Err(_) if cfg!(target_os = "macos") => {
                ("dns-sd".into(), vec!["-G".into(), "v4".into()])
            }
            Err(_) => ("avahi-resolve-host-name".into(), vec!["-4".into()]),
        };
    args.push(name.into());
    let mut child = Command::new(&program)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap_or_else(|e| panic!("{program} runs: {e}"));
    // `dns-sd -G` never ends by itself.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    println!("{program} {args:?}: {text}");
    text.split(|c: char| c.is_whitespace())
        .any(|word| word.parse::<Ipv4Addr>().is_ok_and(|a| !a.is_unspecified()))
}

#[test]
#[ignore]
fn daemon_lookups_still_work() {
    if !enabled() {
        return;
    }
    let name = host_name();
    assert!(
        daemon_lookup(&name),
        "the system's responder must answer before the test means anything"
    );
    let publisher = on_loopback("anyway-system-test-c.local");
    let kind = ServiceType::new("_anyway-test._tcp", "local").unwrap();
    let browse = publisher.browse(vec![kind.clone()]).unwrap();
    let _registration = publisher
        .register(ServiceSpec::new("System Test", kind, 9000))
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        daemon_lookup(&name),
        "the system's responder still answers with our driver on port 5353"
    );
    drop(browse);
    println!("{:?}", publisher.stats().unwrap());
}

/// The interface the hand checks use: the address in
/// `ANYWAY_STREAM_MDNS_INTERFACE`.
fn hand_check_interface() -> Ipv4Addr {
    env_alias::var("ANYWAY_STREAM_MDNS_INTERFACE")
        .ok()
        .and_then(|text| text.parse().ok())
        .expect("ANYWAY_STREAM_MDNS_INTERFACE is this machine's IPv4 address on the network to use")
}

/// A driver on port 5353 on the one interface holding `address`.
fn on_interface(host: &str, address: Ipv4Addr) -> Mdns {
    let mut config = MdnsConfig::default();
    config.host = Some(Name::new(host).unwrap());
    config.interfaces = InterfaceChoice::Addresses(vec![address]);
    Mdns::start(config).expect("binds port 5353 beside the system's responder")
}

/// A one-question query for `name`'s A record, as a resolver that is not
/// a multicast DNS responder sends it (RFC 6762 §6.7): a nonzero id,
/// class IN.
fn legacy_query(name: &str, id: u16) -> Vec<u8> {
    let mut packet = Vec::new();
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.').filter(|label| !label.is_empty()) {
        packet.push(u8::try_from(label.len()).expect("a label of at most 63 bytes"));
        packet.extend_from_slice(label.as_bytes());
    }
    packet.extend_from_slice(&[0, 0, 1, 0, 1]);
    packet
}

/// Sends `count` unicast queries for this machine's own name to
/// `address`:5353 from a port of its own, 100 ms apart, and counts the
/// answers that come back to it (only the system's responder knows the
/// name, so each answer is a query the system's socket was given).
fn unicast_queries(address: Ipv4Addr, name: &str, count: u16) -> u16 {
    let socket = UdpSocket::bind((address, 0)).expect("a socket on the interface");
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut answered = std::collections::BTreeSet::new();
    let mut buf = [0u8; 1500];
    // An answer may come later than the next query goes out: each is
    // counted by its id, whenever it comes, until a second after the last.
    let mut note = |socket: &UdpSocket| {
        if let Ok((length, _)) = socket.recv_from(&mut buf) {
            if length >= 2 {
                answered.insert(u16::from_be_bytes([buf[0], buf[1]]));
            }
        }
    };
    for id in 1..=count {
        socket
            .send_to(&legacy_query(name, id), (address, 5353))
            .expect("sends to port 5353");
        note(&socket);
    }
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end {
        note(&socket);
    }
    u16::try_from(answered.range(1..=count).count()).unwrap()
}

/// Hand check: with our driver sharing port 5353, who is given a unicast
/// packet to that port. Prints, for 20 queries without our driver and 20
/// with it, how many the system's responder answered, and how many
/// packets our driver counted in that time beside what it counts when
/// nothing is sent. Asserts nothing about the split: it is what is to be
/// learned.
#[test]
#[ignore]
fn unicast_to_port_5353() {
    if !enabled() {
        return;
    }
    let address = hand_check_interface();
    let name = host_name();
    let before = unicast_queries(address, &name, 20);
    println!("without our driver: the system answered {before} of 20 unicast queries");
    assert!(
        before > 0,
        "the system's responder must answer unicast queries before the check means anything"
    );
    let driver = on_interface("anyway-system-test-d.local", address);
    std::thread::sleep(Duration::from_secs(1));
    let quiet_start = driver.stats().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let start = driver.stats().unwrap();
    let with = unicast_queries(address, &name, 20);
    let end = driver.stats().unwrap();
    println!("with our driver on port 5353: the system answered {with} of 20 unicast queries");
    println!(
        "our driver received {} packets while they were sent ({} accepted, {} wrong interface, {} off link); \
         in the 2 s before, with nothing sent, it received {}",
        end.received - start.received,
        end.accepted - start.accepted,
        end.wrong_interface - start.wrong_interface,
        end.off_link - start.off_link,
        start.received - quiet_start.received,
    );
    println!("{end:?}");
}

/// Hand check: a service registered on one named interface, browsed for
/// by a second driver on the same interface, held while a person watches
/// with the system's own browser and, if they like, takes the interface
/// away and brings it back. Prints both drivers' counts and interfaces
/// every 2 s.
#[test]
#[ignore]
fn holds_a_registration() {
    if !enabled() {
        return;
    }
    let address = hand_check_interface();
    let hold = env_alias::var("ANYWAY_STREAM_MDNS_HOLD")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(30);
    let publisher = on_interface("anyway-system-test-e.local", address);
    let browser = on_interface("anyway-system-test-f.local", address);
    let kind = ServiceType::new("_anyway-test._tcp", "local").unwrap();
    let browse = browser.browse(vec![kind.clone()]).unwrap();
    let _registration = publisher
        .register(ServiceSpec::new("Hand Check", kind, 9000))
        .unwrap();
    let start = Instant::now();
    let mut printed = 0;
    let mut found = false;
    while start.elapsed() < Duration::from_secs(hold) {
        if let Some(event) = browse.recv_timeout(Duration::from_millis(50)) {
            found |= matches!(event, BrowseEvent::Found(_));
            println!("{:6.1} s  browse: {event:?}", start.elapsed().as_secs_f64());
        }
        if start.elapsed().as_secs() >= printed {
            printed = start.elapsed().as_secs() + 2;
            for (who, mdns) in [("publisher", &publisher), ("browser", &browser)] {
                let stats = mdns.stats().unwrap();
                println!(
                    "{:6.1} s  {who}: received {} accepted {} wrong interface {} off link {} sent {} \
                     send errors {} join errors {} rescans {} interfaces {:?}",
                    start.elapsed().as_secs_f64(),
                    stats.received,
                    stats.accepted,
                    stats.wrong_interface,
                    stats.off_link,
                    stats.sent,
                    stats.send_errors,
                    stats.join_errors,
                    stats.rescans,
                    stats.interfaces,
                );
            }
        }
    }
    assert!(found, "our own browser found the service on the interface");
}
