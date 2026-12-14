// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The driver on multicast DNS's own port 5353, beside the system's
//! responder (Avahi or systemd-resolved on Linux, mDNSResponder on
//! macOS). Run by hand, by a person, on a machine whose responder is
//! running:
//!
//! `PARADISO_MDNS_SYSTEM_TESTS=1 cargo test -p paradiso-dns --features std --test driver_system -- --ignored --nocapture --test-threads=1`
//!
//! Ignored by default, and each test does nothing unless
//! `PARADISO_MDNS_SYSTEM_TESTS=1`. Our drivers use the loopback interface
//! only (`InterfaceChoice::Addresses([127.0.0.1])`), so nothing they send
//! leaves the machine; but they share port 5353 with the system's
//! responder, and `daemon_lookups_still_work` asks the system's responder
//! to look up this machine's own name, which it may do with queries on
//! every network it serves. That is the daemon's doing, as it is for any
//! lookup on the machine.
//!
//! The lookup is `avahi-resolve-host-name -4 <host>.local` on Linux and
//! `dns-sd -G v4 <host>.local` on macOS (stopped after 5 s), or the
//! command in `PARADISO_MDNS_LOOKUP`, given the name as its argument; it
//! must print an IPv4 address.

use std::net::Ipv4Addr;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use paradiso_dns::browser::BrowseEvent;
use paradiso_dns::driver::{InterfaceChoice, Mdns, MdnsConfig};
use paradiso_dns::responder::ServiceSpec;
use paradiso_dns::sd::ServiceType;
use paradiso_dns::Name;

fn enabled() -> bool {
    let on = std::env::var("PARADISO_MDNS_SYSTEM_TESTS").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set PARADISO_MDNS_SYSTEM_TESTS=1 to run (by hand, see the file)");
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
    let publisher = on_loopback("paradiso-system-test-a.local");
    let browser = on_loopback("paradiso-system-test-b.local");
    let kind = ServiceType::new("_paradiso-test._tcp", "local").unwrap();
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

fn host_name() -> String {
    let output = Command::new("hostname").output().expect("hostname runs");
    let text = String::from_utf8_lossy(&output.stdout);
    let label = text.trim().split('.').next().unwrap_or("").to_string();
    assert!(!label.is_empty(), "a host name");
    format!("{label}.local")
}

/// Runs the system's lookup of `name`: whether it printed an IPv4 address.
fn daemon_lookup(name: &str) -> bool {
    let (program, mut args): (String, Vec<String>) = match std::env::var("PARADISO_MDNS_LOOKUP") {
        Ok(command) => (command, vec![]),
        Err(_) if cfg!(target_os = "macos") => ("dns-sd".into(), vec!["-G".into(), "v4".into()]),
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
    let publisher = on_loopback("paradiso-system-test-c.local");
    let kind = ServiceType::new("_paradiso-test._tcp", "local").unwrap();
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
