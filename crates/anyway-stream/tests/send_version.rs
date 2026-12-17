// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The version in a stream's `o=` line rises with every change to the
//! description a receiver is shown, and so does the SAP message id hash
//! made from it. On the loopback interface, so that nothing is sent to a
//! real network.

use std::net::Ipv4Addr;

use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::sap;
use anyway_stream::send_session::{SendConfig, SendSession};

fn open(name: &str, id: u64) -> Option<SendSession> {
    let mut config = SendConfig::new(name, 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 88));
    config.session_id = Some(id);
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    match SendSession::open(Ipv4Addr::LOCALHOST, config, None, model) {
        Ok(session) => Some(session),
        Err(error) => {
            eprintln!("skipped: no multicast on the loopback interface here: {error}");
            None
        }
    }
}

fn version(session: &SendSession) -> u64 {
    session.stream().session_version
}

#[test]
fn a_changed_description_in_the_same_second_is_a_higher_version() {
    let Some(first) = open("version name one", 0x5eed_1001) else {
        return;
    };
    // At once, with the name changed: the same second, the same session.
    let second = open("version name two", 0x5eed_1001).unwrap();
    assert!(
        version(&second) > version(&first),
        "{} then {}",
        version(&first),
        version(&second)
    );
    // And any other field.
    let mut config = SendConfig::new("version name two", 4);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 88));
    config.session_id = Some(0x5eed_1001);
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let third = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
    assert!(version(&third) > version(&second));
}

#[test]
fn a_restart_never_announces_a_version_it_has_announced_or_a_lower_one() {
    let Some(first) = open("version restart", 0x5eed_1002) else {
        return;
    };
    let mut last = version(&first);
    drop(first);
    for _ in 0..5 {
        let again = open("version restart", 0x5eed_1002).unwrap();
        assert!(version(&again) > last);
        last = version(&again);
    }
    // The first is the time in whole seconds (TAI), as it always was.
    let now = net::system_tai_ns() as u64 / 1_000_000_000;
    assert!(
        last >= now.saturating_sub(1) && last < now + 100,
        "{last} at {now}"
    );
}

#[test]
fn sessions_of_other_ids_are_numbered_apart() {
    let Some(a) = open("version apart", 0x5eed_1003) else {
        return;
    };
    let a2 = open("version apart", 0x5eed_1003).unwrap();
    let a3 = open("version apart", 0x5eed_1003).unwrap();
    let b = open("version apart", 0x5eed_1004).unwrap();
    let b2 = open("version apart", 0x5eed_1004).unwrap();
    // Each session's versions rise by itself (a session forgotten
    // meanwhile may put others above it, so only the order is claimed).
    assert!(version(&a) < version(&a2) && version(&a2) < version(&a3));
    assert!(version(&b) < version(&b2));
}

#[test]
fn the_message_id_hash_follows_the_description() {
    let Some(first) = open("version hash", 0x5eed_1005) else {
        return;
    };
    let second = open("version hash", 0x5eed_1005).unwrap();
    let hash = |s: &SendSession| sap::id_hash(&s.stream().to_sdp());
    assert_ne!(hash(&first), hash(&second));
}
