// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Finding the streams a recording was asked for.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyway_stream::browse::{Browser, Lookup, SessionKey, StreamEvent};
use anyway_stream::net;
use anyway_stream::proto::sdp::{Sdp, StreamInfo};
use anyway_stream::proto::text::shown;
use anyway_stream::receive_session::StreamDescription;
use anyway_stream::redescribe::DescriptionSource;

use crate::lines::say;
use crate::{redundant, Result};

/// A stream to record: one, or the first path of one sent twice.
#[derive(Clone)]
pub(super) struct Found {
    pub stream: StreamInfo,
    pub described: StreamDescription,
    pub text: String,
}

/// What one word of the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Wanted {
    File(PathBuf),
    Rtsp(String),
    Address(Ipv4Addr, Option<u16>),
    Name(String),
}

impl Wanted {
    pub fn read(word: &str) -> Wanted {
        let path = Path::new(word);
        if word.starts_with("rtsp://") {
            Wanted::Rtsp(word.into())
        } else if path.is_file() || word.to_lowercase().ends_with(".sdp") {
            Wanted::File(path.into())
        } else if let Ok(address) = word.parse::<Ipv4Addr>() {
            Wanted::Address(address, None)
        } else if let Ok(address) = word.parse::<SocketAddrV4>() {
            Wanted::Address(*address.ip(), Some(address.port()))
        } else {
            Wanted::Name(word.into())
        }
    }
}

/// The streams of a description, one for each that is sent twice.
pub(super) fn streams_of(text: &str, source: &DescriptionSource) -> Result<Vec<Found>> {
    let sdp = Sdp::parse(text)?;
    let found: Vec<Found> = sdp
        .streams()
        .into_iter()
        .filter(|stream| redundant::leg_of(text, stream).is_none_or(|(leg, _)| leg == 0))
        .map(|stream| Found {
            described: StreamDescription::from_sdp(&sdp, &stream).read_again_from(source.clone()),
            text: text.into(),
            stream,
        })
        .collect();
    if found.is_empty() {
        crate::description_stream(text)?; // says why there is none
    }
    Ok(found)
}

/// Adds what is not there yet: a stream may be announced in two ways.
pub(super) fn add(to: &mut Vec<Found>, more: Vec<Found>) {
    for found in more {
        let place = |f: &Found| (f.stream.destination, f.stream.port, f.stream.origin);
        if !to.iter().any(|known| place(known) == place(&found)) {
            to.push(found);
        }
    }
}

/// The streams announced so far.
#[derive(Default)]
struct Heard(Vec<(SessionKey, Vec<Found>)>);

impl Heard {
    fn take(&mut self, browser: &Browser, event: &StreamEvent) {
        match event {
            StreamEvent::Found { key, .. } => {
                let source = match key {
                    SessionKey::Sap { origin, session_id }
                    | SessionKey::SapBy {
                        origin, session_id, ..
                    } => DescriptionSource::Sap {
                        origin: *origin,
                        session_id: *session_id,
                    },
                    _ => DescriptionSource::Fixed,
                };
                let Some(text) = browser.description_of(key) else {
                    return;
                };
                let Ok(mut streams) = streams_of(text, &source) else {
                    return;
                };
                if let SessionKey::Ravenna { session, address } = key {
                    // Read again where the device lists it.
                    let named = browser.choose_with_description(&format!("{session}@{address}"));
                    if let Ok(Some((_, described, _))) = named {
                        for found in &mut streams {
                            found.described = found
                                .described
                                .clone()
                                .read_again_from(described.source.clone());
                        }
                    }
                }
                self.0.retain(|(known, _)| known != key);
                self.0.push((key.clone(), streams));
            }
            StreamEvent::Lost { key, .. } => self.0.retain(|(known, _)| known != key),
            _ => {}
        }
    }

    fn all(&self) -> Vec<Found> {
        let mut all = Vec::new();
        for (_, streams) in &self.0 {
            add(&mut all, streams.clone());
        }
        all.sort_by(|a, b| a.stream.name.cmp(&b.stream.name));
        all
    }

    /// The one stream sent to an address, on any of its paths.
    fn at(&self, address: Ipv4Addr, port: Option<u16>) -> Result<Option<Found>> {
        let sent_there =
            |s: &StreamInfo| s.destination == address && port.is_none_or(|port| port == s.port);
        let mut there = self.all();
        there.retain(|found| {
            sent_there(&found.stream)
                || Sdp::parse(&found.text).is_ok_and(|sdp| {
                    sdp.streams()
                        .iter()
                        .any(|s| sent_there(s) && redundant::leg_of(&found.text, s).is_some())
                })
        });
        match there.len() {
            0 | 1 => Ok(there.pop()),
            _ => Err(format!(
                "several streams are sent to {address}: name one, or give its port ({})",
                there
                    .iter()
                    .map(|f| format!("\"{}\" :{}", shown(&f.stream.name), f.stream.port))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .into()),
        }
    }
}

/// Finds everything asked for, in its order, or says what is not there.
pub(super) fn find(
    interface: Ipv4Addr,
    words: &[String],
    all: bool,
    seconds: u64,
    lookup: &Lookup,
) -> Result<Vec<Found>> {
    let wanted: Vec<Wanted> = words.iter().map(|word| Wanted::read(word)).collect();
    let mut found: Vec<Option<Vec<Found>>> = Vec::new();
    for wanted in &wanted {
        found.push(match wanted {
            Wanted::File(path) => {
                let text = std::fs::read_to_string(path)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                Some(streams_of(&text, &DescriptionSource::Fixed)?)
            }
            Wanted::Rtsp(url) => {
                let text = anyway_stream::ravenna::describe_url(url, Duration::from_secs(3))
                    .map_err(|error| format!("could not fetch {url}: {error}"))?;
                Some(streams_of(
                    &text,
                    &DescriptionSource::Rtsp { url: url.clone() },
                )?)
            }
            _ => None,
        });
    }
    let mut heard = Heard::default();
    if all || found.iter().any(Option::is_none) {
        let mut browser = crate::start_browser(interface, lookup)?;
        let mut told = browser.ravenna_unavailable().is_some();
        say!(
            "Looking for {} (up to {seconds} s)...",
            if all {
                "every stream that is announced"
            } else {
                "the streams"
            }
        );
        let until = crate::until(Some(seconds));
        let mut events = Vec::new();
        while crate::running(until) && (all || found.iter().any(Option::is_none)) {
            browser.poll(&mut events)?;
            crate::say_unavailable(&browser, &mut told);
            for event in events.drain(..) {
                heard.take(&browser, &event);
            }
            for (wanted, found) in wanted.iter().zip(&mut found) {
                if found.is_some() {
                    continue;
                }
                *found = match wanted {
                    Wanted::Address(address, port) => heard.at(*address, *port)?.map(|f| vec![f]),
                    Wanted::Name(name) => match browser.choose_with_description(name) {
                        Ok(Some((stream, described, text))) => Some(vec![Found {
                            stream,
                            described,
                            text,
                        }]),
                        Ok(None) => None,
                        Err(several) => return Err(several.to_string().into()),
                    },
                    _ => None,
                };
            }
        }
        if browser.left_out() > 0 && all {
            say!(
                "{} announced stream(s) are in a form this build cannot read and are not recorded \
                 (see anyway discover).",
                browser.left_out()
            );
        }
    }
    let mut streams = Vec::new();
    for (word, found) in words.iter().zip(found) {
        let Some(found) = found else {
            let names: Vec<String> = heard
                .all()
                .iter()
                .map(|f| format!("\"{}\"", shown(&f.stream.name)))
                .collect();
            return Err(format!(
                "\"{}\" was not found; heard: [{}]",
                shown(word),
                names.join(", ")
            )
            .into());
        };
        add(&mut streams, found);
    }
    if all {
        let here: Vec<Ipv4Addr> = net::interfaces().into_iter().map(|(_, a)| a).collect();
        let (mine, others): (Vec<Found>, Vec<Found>) = heard.all().into_iter().partition(|f| {
            let to = f.stream.destination;
            to.is_multicast() || to.is_loopback() || here.contains(&to)
        });
        for found in others {
            say!(
                "\"{}\" is sent to another computer only ({}): not recorded.",
                shown(&found.stream.name),
                found.stream.destination
            );
        }
        add(&mut streams, mine);
    }
    if streams.is_empty() {
        return Err("no stream was found".into());
    }
    Ok(streams)
}
