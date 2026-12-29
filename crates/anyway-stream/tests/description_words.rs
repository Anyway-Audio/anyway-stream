// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The keywords and channel names of a send's description
//! ([`SendConfig::keywords`], [`SendConfig::channel_names`]), as a Dante
//! device writes them. On loopback.

use std::net::Ipv4Addr;

use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::sdp::Sdp;
use anyway_stream::send_session::{SendConfig, SendError, SendSession};

fn config() -> SendConfig {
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
    let mut config = config();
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
    let mut config = config();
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
    let Some(session) = opened(config()) else {
        return;
    };
    let sdp = session.description();
    assert!(!sdp.contains("a=keywds") && !sdp.contains("\r\ni="));
    assert_eq!(sdp, session.stream().to_sdp());
}

#[test]
fn a_wrong_count_of_names_is_refused() {
    for names in [vec!["Amp L"], vec!["A", "B", "C"]] {
        let mut config = config();
        config.channel_names = names.into_iter().map(String::from).collect();
        assert!(matches!(open(config), Err(SendError::ChannelNames)));
    }
}

#[test]
fn a_comma_in_a_name_is_refused() {
    for bad in ["Amp, L", "Amp\rL", "Amp\nL"] {
        let mut config = config();
        config.channel_names = vec![bad.to_string(), "Amp R".to_string()];
        assert!(
            matches!(open(config), Err(SendError::ChannelNames)),
            "{bad:?}"
        );
    }
}
