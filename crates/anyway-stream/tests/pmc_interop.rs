// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Anyway Stream's answers to PTP management messages (IEEE 1588-2019
//! clause 15), read by linuxptp's `pmc`: a `PtpService` on PTP's own group
//! and ports on loopback, and `pmc -4 -i lo` asking it.
//!
//! Built only with the `test-hooks` feature, ignored by default, and does
//! nothing unless `ANYWAY_STREAM_PMC_TESTS=1`; then it fails, never skips,
//! when `pmc` is missing or hears no answer. It needs PTP's ports 319 and
//! 320 and the loopback interface to itself: run it in a network
//! namespace of its own, never beside a running ptp4l and never on a
//! real network (CI's Linux job runs it in its container; on a laptop):
//!
//! ```sh
//! cargo test -p anyway-stream --features test-hooks --test pmc_interop --no-run
//! unshare -rn sh -c 'ip link set lo up; ANYWAY_STREAM_PMC_TESTS=1 \
//!   cargo test -p anyway-stream --features test-hooks --test pmc_interop -- --ignored --nocapture'
//! ```
//!
//! Answers go by unicast to the address the request came from, and `pmc`
//! sends from the first address of global scope. In a namespace whose
//! only interface is lo that is 0.0.0.0 (the answer reaches this host on
//! lo); where another interface has one (CI's container), give lo one of
//! its own first (`ip addr add 192.0.2.1/32 dev lo`), or the answer goes
//! to that interface's address and `pmc`, bound to lo, does not see it.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::Ipv4Addr;
use std::process::Command;
use std::time::Duration;

use anyway_stream::net::LinkKind;
use anyway_stream::ordinary_clock::Role;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_service::{PtpConfig, PtpProfile, PtpService, TestNetwork};

fn enabled() -> bool {
    let on = env_alias::var("ANYWAY_STREAM_PMC_TESTS").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set ANYWAY_STREAM_PMC_TESTS=1 to run (in a network namespace)");
    }
    on
}

fn start(config: PtpConfig) -> PtpService {
    PtpService::start_for_test(
        Ipv4Addr::LOCALHOST,
        config,
        TestNetwork {
            group: Ipv4Addr::new(224, 0, 1, 129),
            event_port: 319,
            general_port: 320,
            link: Some(LinkKind::Wired),
        },
    )
    .expect("the clock starts on PTP's ports (run in a network namespace)")
}

/// What `pmc` prints for `requests`, sent to domain `domain`.
fn pmc(domain: u8, requests: &[&str]) -> String {
    let output = Command::new("pmc")
        .args(["-4", "-i", "lo", "-b", "0", "-d", &domain.to_string()])
        .args(requests)
        .output()
        .expect("pmc runs (install linuxptp)");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    eprintln!("{text}");
    text
}

/// The block `pmc` prints for a RESPONSE of `id` from `from`, if any.
fn response<'a>(text: &'a str, from: &str, kind: &str, id: &str) -> Option<&'a str> {
    let head = format!("{from} seq");
    let at = text.match_indices(&head).map(|(at, _)| at).find(|&at| {
        text[at..]
            .lines()
            .next()
            .is_some_and(|l| l.contains(&format!("RESPONSE {kind} {id}")))
    })?;
    let rest = &text[at..];
    let end = rest[1..]
        .find("\n\t0")
        .or_else(|| rest[1..].find("sending:"))
        .map_or(rest.len(), |e| e + 1);
    Some(&rest[..end])
}

fn field<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    block
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix(name).map(str::trim))
}

/// AES67-2023 A.2.1 and A.2.3, IEEE 1588-2019 15.5.3: a serving clock
/// in the default AES67 mode, read by `pmc`. 15.5.4: a GET of a data set
/// not offered and a SET come back NOT_SUPPORTED.
#[test]
#[ignore]
fn pmc_reads_a_serving_clock() {
    if !enabled() {
        return;
    }
    let mut config = PtpConfig::serve_by_quality(0);
    config.identity = Some(ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x42]));
    let service = start(config);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while service.status().role != Role::Leader {
        assert!(std::time::Instant::now() < deadline, "serves within 10 s");
        std::thread::sleep(Duration::from_millis(100));
    }
    let me = "020000.fffe.000042-1";
    let text = pmc(
        0,
        &[
            "GET DEFAULT_DATA_SET",
            "GET CURRENT_DATA_SET",
            "GET PARENT_DATA_SET",
            "GET TIME_PROPERTIES_DATA_SET",
            "GET PORT_DATA_SET",
            "GET CLOCK_DESCRIPTION",
            "GET NULL_MANAGEMENT",
            "GET USER_DESCRIPTION",
            // pmc stops listening soon after its last request: one more,
            // so that the answer before it is read.
            "GET NULL_MANAGEMENT",
        ],
    );
    let default = response(&text, me, "MANAGEMENT", "DEFAULT_DATA_SET").expect("DEFAULT_DATA_SET");
    assert_eq!(field(default, "twoStepFlag"), Some("1"));
    assert_eq!(field(default, "slaveOnly"), Some("0"));
    assert_eq!(field(default, "numberPorts"), Some("1"));
    assert_eq!(field(default, "priority1"), Some("250"));
    assert_eq!(field(default, "clockClass"), Some("248"));
    assert_eq!(field(default, "clockAccuracy"), Some("0xfe"));
    assert_eq!(field(default, "priority2"), Some("128"));
    assert_eq!(field(default, "clockIdentity"), Some("020000.fffe.000042"));
    assert_eq!(field(default, "domainNumber"), Some("0"));

    let current = response(&text, me, "MANAGEMENT", "CURRENT_DATA_SET").expect("CURRENT_DATA_SET");
    assert_eq!(field(current, "stepsRemoved"), Some("0"));

    let parent = response(&text, me, "MANAGEMENT", "PARENT_DATA_SET").expect("PARENT_DATA_SET");
    assert_eq!(field(parent, "parentPortIdentity"), Some(me));
    assert_eq!(
        field(parent, "grandmasterIdentity"),
        Some("020000.fffe.000042")
    );
    assert_eq!(field(parent, "gm.ClockClass"), Some("248"));

    let time =
        response(&text, me, "MANAGEMENT", "TIME_PROPERTIES_DATA_SET").expect("TIME_PROPERTIES");
    assert_eq!(field(time, "currentUtcOffset"), Some("37"));
    assert_eq!(field(time, "ptpTimescale"), Some("1"));
    assert_eq!(field(time, "timeSource"), Some("0xa0"));

    let port = response(&text, me, "MANAGEMENT", "PORT_DATA_SET").expect("PORT_DATA_SET");
    assert_eq!(field(port, "portIdentity"), Some(me));
    assert_eq!(field(port, "portState"), Some("MASTER"));
    assert_eq!(field(port, "logSyncInterval"), Some("-3"));
    assert_eq!(field(port, "delayMechanism"), Some("1"));
    assert_eq!(field(port, "versionNumber"), Some("2"));

    let description =
        response(&text, me, "MANAGEMENT", "CLOCK_DESCRIPTION").expect("CLOCK_DESCRIPTION");
    assert_eq!(field(description, "profileId"), Some("00:0b:5e:00:01:00"));
    assert_eq!(field(description, "protocolAddress"), Some("1 127.0.0.1"));
    assert!(field(description, "productDescription")
        .is_some_and(|d| d.starts_with("Anyway Audio;Anyway Stream;")));

    // pmc numbers its requests from 0 and names neither a NULL
    // management answer nor an error status's managementId: they are
    // found by sequence number (15.4.1.2).
    assert!(
        text.contains(&format!("{me} seq 6 RESPONSE MANAGEMENT \n")),
        "NULL_PTP_MANAGEMENT"
    );
    assert!(
        text.contains(&format!("{me} seq 7 RESPONSE MANAGEMENT_ERROR_STATUS")),
        "GET USER_DESCRIPTION: NOT_SUPPORTED"
    );
    // A SET is refused, and changes nothing.
    let set = pmc(0, &["SET PRIORITY1 100", "GET DEFAULT_DATA_SET"]);
    assert!(
        set.contains(&format!("{me} seq 0 RESPONSE MANAGEMENT_ERROR_STATUS")),
        "SET PRIORITY1: NOT_SUPPORTED"
    );
    let default = response(&set, me, "MANAGEMENT", "DEFAULT_DATA_SET").expect("DEFAULT_DATA_SET");
    assert_eq!(field(default, "priority1"), Some("250"));
    // Another domain's request is not answered.
    let other = pmc(5, &["GET DEFAULT_DATA_SET"]);
    assert!(response(&other, me, "MANAGEMENT", "DEFAULT_DATA_SET").is_none());
}

/// ST 2059-2:2021 6.1 and 6.3: a follower under ST 2059-2 names that
/// profile, and is follow-only.
#[test]
#[ignore]
fn pmc_reads_an_st_2059_2_follower() {
    if !enabled() {
        return;
    }
    let mut config = PtpConfig::follow(127);
    config.profile = PtpProfile::St2059_2;
    config.identity = Some(ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x43]));
    let _service = start(config);
    std::thread::sleep(Duration::from_millis(300));
    let me = "020000.fffe.000043-1";
    let text = pmc(
        127,
        &[
            "GET CLOCK_DESCRIPTION",
            "GET DEFAULT_DATA_SET",
            "GET PORT_DATA_SET",
        ],
    );
    let description =
        response(&text, me, "MANAGEMENT", "CLOCK_DESCRIPTION").expect("CLOCK_DESCRIPTION");
    assert_eq!(field(description, "profileId"), Some("68:97:e8:00:01:00"));
    let default = response(&text, me, "MANAGEMENT", "DEFAULT_DATA_SET").expect("DEFAULT_DATA_SET");
    assert_eq!(field(default, "slaveOnly"), Some("1"));
    // A follow-only clock's class (IEEE 1588-2008 Table 5; 2019 Table 4).
    assert_eq!(field(default, "clockClass"), Some("255"));
    assert_eq!(field(default, "domainNumber"), Some("127"));
    let port = response(&text, me, "MANAGEMENT", "PORT_DATA_SET").expect("PORT_DATA_SET");
    assert_eq!(field(port, "portState"), Some("LISTENING"));
    assert_eq!(field(port, "announceReceiptTimeout"), Some("3"));
}
