// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The keywords and channel names of a send's description
//! ([`SendConfig::keywords`], [`SendConfig::channel_names`]), as a Dante
//! device writes them. On loopback.

use std::net::Ipv4Addr;

use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::sdp::Sdp;
use anyway_stream::send_session::{SecondaryLeg, SendConfig, SendError, SendSession};

fn base() -> SendConfig {
    let mut config = SendConfig::new("Stage amps", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 212));
    config.session_id = Some(0x5eed_3001);
    config
}

fn open(config: SendConfig) -> Result<SendSession, SendError> {
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    SendSession::open(Ipv4Addr::LOCALHOST, config, None, model)
}

/// The session, or `None`, said, where this machine cannot send.
fn opened(config: SendConfig) -> Option<SendSession> {
    match open(config) {
        Ok(session) => Some(session),
        Err(error) => {
            eprintln!("skipped: no stream can be sent here: {error}");
            None
        }
    }
}

#[test]
fn keywords_are_written_once_at_session_level_and_read_back() {
    let mut config = base();
    config.keywords = Some("Anyway Dante out".to_string());
    let Some(session) = opened(config) else {
        return;
    };
    let sdp = session.description();
    assert_eq!(sdp.matches("a=keywds:").count(), 1);
    assert!(sdp.find("a=keywds:Anyway Dante out\r\n").unwrap() < sdp.find("m=").unwrap());
    assert_eq!(
        Sdp::parse(sdp).unwrap().keywords(),
        Some("Anyway Dante out")
    );
}

#[test]
fn channel_names_are_written_as_a_dante_device_writes_them() {
    let mut config = base();
    config.channel_names = vec!["Amp L".to_string(), "Amp R".to_string()];
    let Some(session) = opened(config) else {
        return;
    };
    let sdp = session.description();
    let m = sdp.find("m=audio").unwrap();
    let after_m = &sdp[m..];
    let line_end = after_m.find("\r\n").unwrap() + 2;
    assert!(
        after_m[line_end..].starts_with("i=2 channels: Amp L, Amp R\r\n"),
        "{sdp}"
    );
}

#[test]
fn without_either_the_description_is_byte_for_byte_as_before() {
    let Some(session) = opened(base()) else {
        return;
    };
    let sdp = session.description();
    assert!(!sdp.contains("a=keywds") && !sdp.contains("\r\ni="));
    assert_eq!(sdp, session.stream().to_sdp());
}

#[test]
fn a_wrong_count_of_names_is_refused() {
    for names in [vec!["Amp L"], vec!["A", "B", "C"]] {
        let mut config = base();
        config.channel_names = names.into_iter().map(String::from).collect();
        assert!(matches!(open(config), Err(SendError::ChannelNames)));
    }
}

#[test]
fn a_comma_in_a_name_is_refused() {
    for bad in ["Amp, L", "Amp\rL", "Amp\nL"] {
        let mut config = base();
        config.channel_names = vec![bad.to_string(), "Amp R".to_string()];
        assert!(
            matches!(open(config), Err(SendError::ChannelNames)),
            "{bad:?}"
        );
    }
}

#[test]
fn names_of_the_wrong_size_and_bad_keywords_are_refused() {
    for bad in ["", &"x".repeat(32)] {
        let mut config = base();
        config.channel_names = vec![bad.to_string(), "Amp R".to_string()];
        assert!(
            matches!(open(config), Err(SendError::ChannelNames)),
            "{bad:?}"
        );
    }
    let mut config = base();
    config.channel_names = vec!["x".repeat(31), "y".repeat(31)];
    if let Some(session) = opened(config) {
        assert!(session.description().contains(&"x".repeat(31)));
    }
    for bad in ["a\nb", "a\rb", "a\0b", &"k".repeat(65)] {
        let mut config = base();
        config.keywords = Some(bad.to_string());
        assert!(matches!(open(config), Err(SendError::Keywords)), "{bad:?}");
    }
    let mut config = base();
    config.keywords = Some("k".repeat(64));
    assert!(!matches!(open(config), Err(SendError::Keywords)));
}

#[test]
fn two_legs_both_carry_the_words() {
    // Linux has the whole of 127.0.0.0/8; the others only one address.
    if !cfg!(target_os = "linux") {
        return;
    }
    let mut config = base();
    config.keywords = Some("Anyway Dante out".to_string());
    config.channel_names = vec!["Amp L".to_string(), "Amp R".to_string()];
    let mut second = SecondaryLeg::new(Ipv4Addr::new(127, 0, 0, 2));
    second.destination = Some(Ipv4Addr::new(239, 69, 250, 213));
    config.secondary = Some(second);
    let Some(session) = opened(config) else {
        return;
    };
    assert_eq!(session.leg_count(), 2);
    let sdp = session.description();
    assert_eq!(sdp.matches("a=keywds:Anyway Dante out\r\n").count(), 1);
    assert_eq!(sdp.matches("i=2 channels: Amp L, Amp R\r\n").count(), 2);
    assert!(sdp.find("a=keywds:").unwrap() < sdp.find("m=").unwrap());
    let read = Sdp::parse(sdp).unwrap();
    assert_eq!(read.keywords(), Some("Anyway Dante out"));
    assert_eq!(read.duplicates().len(), 1);
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

#[test]
fn a_new_description_is_a_new_version_of_the_same_session() {
    let mut config = base();
    config.keywords = Some("Anyway Dante out".to_string());
    config.channel_names = names(&["1", "2"]);
    let Some(mut session) = opened(config) else {
        return;
    };
    let was = session.stream().clone();
    assert!(session
        .describe("Foyer", names(&["Amp L", "Amp R"]))
        .unwrap());
    let now = session.stream();
    assert!(now.session_version > was.session_version);
    assert_eq!(now.name, "Foyer");
    assert_eq!(
        (now.session_id, now.origin, now.destination, now.port),
        (was.session_id, was.origin, was.destination, was.port)
    );
    assert_eq!(now.payload_type, was.payload_type);
    let sdp = session.description();
    assert!(sdp.contains("s=Foyer\r\n"), "{sdp}");
    assert!(sdp.contains("i=2 channels: Amp L, Amp R\r\n"), "{sdp}");
    assert!(sdp.contains("a=keywds:Anyway Dante out\r\n"), "{sdp}");
    let read = Sdp::parse(sdp).unwrap();
    assert_eq!(read.streams()[0].session_version, now.session_version);
    // The same again is no new version.
    let version = now.session_version;
    assert!(!session
        .describe("Foyer", names(&["Amp L", "Amp R"]))
        .unwrap());
    assert_eq!(session.stream().session_version, version);
}

#[test]
fn a_longer_description_than_at_the_open_is_announced_whole() {
    let mut config = SendConfig::new("A", 8);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 214));
    config.session_id = Some(0x5eed_3002);
    let Some(mut session) = opened(config) else {
        return;
    };
    let long: Vec<String> = (0..8).map(|n| format!("{n}").repeat(31)).collect();
    let name = "n".repeat(200);
    assert!(session.describe(name.clone(), long.clone()).unwrap());
    let sdp = session.description();
    assert!(sdp.contains(&format!("s={name}\r\n")), "{sdp}");
    assert!(sdp.contains(&format!("i=8 channels: {}\r\n", long.join(", "))));
    assert_eq!(session.announcement_overflows(), 0);
    // And back to none.
    assert!(session.describe("A", Vec::new()).unwrap());
    assert!(!session.description().contains("\r\ni="));
}

#[test]
fn a_new_description_refused_changes_nothing() {
    let mut config = base();
    config.channel_names = names(&["Amp L", "Amp R"]);
    let Some(mut session) = opened(config) else {
        return;
    };
    let (sdp, version) = (
        session.description().to_string(),
        session.stream().session_version,
    );
    for bad in [
        names(&["Amp, L", "Amp R"]),
        names(&["Amp L"]),
        names(&["", "Amp R"]),
        vec!["x".repeat(32), "Amp R".to_string()],
    ] {
        assert!(
            matches!(
                session.describe("Foyer", bad.clone()),
                Err(SendError::ChannelNames)
            ),
            "{bad:?}"
        );
        assert_eq!(session.description(), sdp);
        assert_eq!(session.stream().session_version, version);
        assert_eq!(session.stream().name, "Stage amps");
    }
}

#[test]
fn two_legs_are_described_anew_together() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let mut config = base();
    config.channel_names = names(&["1", "2"]);
    let mut second = SecondaryLeg::new(Ipv4Addr::new(127, 0, 0, 2));
    second.destination = Some(Ipv4Addr::new(239, 69, 250, 215));
    config.secondary = Some(second);
    let Some(mut session) = opened(config) else {
        return;
    };
    assert!(session
        .describe("Foyer", names(&["Amp L", "Amp R"]))
        .unwrap());
    let sdp = session.description();
    assert_eq!(sdp.matches("i=2 channels: Amp L, Amp R\r\n").count(), 2);
    let read = Sdp::parse(sdp).unwrap();
    let legs = read.duplicates();
    assert_eq!(legs.len(), 1);
    let streams = legs[0].as_ref().unwrap().streams();
    assert!(streams
        .iter()
        .all(|s| s.name == "Foyer" && s.session_version == session.stream().session_version));
}
