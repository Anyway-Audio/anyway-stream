// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Looking for streams on the network: SAP announcements, and the sessions
//! RAVENNA devices list, as one stream of events.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::Duration;

use anyway_stream_proto::rtsp;
use anyway_stream_proto::sap;
use anyway_stream_proto::sdp::{LeftOut, Sdp, StreamInfo};
use anyway_stream_proto::text::shown;

use crate::discovery::{named_exactly, named_like, Directory, DirectoryLimits, Event, Session};
use crate::link::Membership;
use crate::media_clock::MediaClockKind;
use crate::net::{self, local_now_ns};
use crate::ravenna::{RavennaBrowser, RavennaEvent, RavennaSession};
use crate::receive_session::StreamDescription;
use crate::redescribe::DescriptionSource;

/// Where to look for streams.
#[non_exhaustive]
pub enum Lookup {
    /// On the local network, with multicast: SAP announcements, and
    /// multicast DNS for the sessions RAVENNA devices list.
    Multicast,
    /// By asking a DNS server for the sessions listed in a domain. Nothing
    /// is sent to, or heard from, a multicast group.
    Dns {
        /// The DNS server to ask (IPv4 address and UDP port).
        server: SocketAddrV4,
        /// The DNS domain whose RAVENNA sessions are listed.
        domain: String,
    },
}

/// How a stream was found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Via {
    /// Announced over SAP.
    Sap,
    /// Listed by a RAVENNA device, under this session name.
    Ravenna {
        /// The session name the device lists.
        session: String,
    },
}

/// Which announcement a stream came from: what stays the same while one
/// sender announces its session again, even at a new address or port, and
/// tells apart two senders that use one name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum SessionKey {
    /// A SAP announcement: the host it names as its origin, and the session
    /// id of its description's origin (`o=`) line. From a [`Browser`] it
    /// came from that host's address; from a [`Directory`] fed by
    /// [`Directory::handle_packet`], which is not told the sender, that is
    /// not known.
    Sap {
        /// The address of the host it names as its origin.
        origin: IpAddr,
        /// The session id of the description's origin (`o=`) line.
        session_id: u64,
    },
    /// A SAP announcement sent from another address than the origin it
    /// names. It is held beside the origin's own ([`SessionKey::Sap`]) and
    /// beside other senders' of the same session, never in place of them.
    ///
    /// This library does not judge it, since it may be right: a gateway or
    /// a controller announces for devices that cannot, and a device with
    /// two addresses may announce from both, naming one. It may also be a
    /// host speaking in a device's name. A program should
    ///
    /// * show who sent it, and not let it stand for the origin's own;
    /// * not let it change, or end, what plays from another key, unless a
    ///   person has allowed `sender` to announce for others (keep that by
    ///   `sender`, or by `sender` and `origin`);
    /// * treat [`StreamEvent::WithdrawnByAnother`] the same way.
    ///
    /// That the addresses agree is no proof: a host on the same network can
    /// forge the address it sends from. It stops mistakes, and hosts that
    /// cannot forge.
    SapBy {
        /// The address of the host it names as its origin.
        origin: IpAddr,
        /// The session id of the description's origin (`o=`) line.
        session_id: u64,
        /// The address it came from.
        sender: IpAddr,
    },
    /// A session a RAVENNA device lists: the name it lists it under (which
    /// may differ from the name its description gives the stream) and the
    /// device's address.
    Ravenna {
        /// The session name the device lists it under.
        session: String,
        /// The device's IPv4 address.
        address: Ipv4Addr,
    },
}

impl SessionKey {
    /// The key of a session a SAP [`Directory`] holds.
    pub fn of_sap(session: &Session) -> SessionKey {
        let (origin, session_id) = (session.origin, session.session_id());
        match session.announced_by_another() {
            Some(sender) => SessionKey::SapBy {
                origin,
                session_id,
                sender,
            },
            None => SessionKey::Sap { origin, session_id },
        }
    }

    /// The address that spoke for another host: the sender of a
    /// [`SessionKey::SapBy`], whose documentation says what to do with it.
    /// `None` for the others.
    pub fn announced_by_another(&self) -> Option<IpAddr> {
        match self {
            SessionKey::SapBy { sender, .. } => Some(*sender),
            _ => None,
        }
    }
}

impl fmt::Display for SessionKey {
    /// `sap <origin> <session id>`, the same and `by <sender>`, or
    /// `ravenna <address> <listed name>`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionKey::Sap { origin, session_id } => write!(f, "sap {origin} {session_id}"),
            SessionKey::SapBy {
                origin,
                session_id,
                sender,
            } => write!(f, "sap {origin} {session_id} by {sender}"),
            SessionKey::Ravenna { session, address } => {
                write!(f, "ravenna {address} {}", shown(session))
            }
        }
    }
}

/// A change in what is on offer. (Not [`crate::ravenna::BrowseEvent`],
/// which is one RAVENNA browser's view.)
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum StreamEvent {
    /// A stream, from a session not seen before or a new version of one.
    Found {
        /// The stream, as its description gives it.
        stream: StreamInfo,
        /// The address of the host that offers it: for SAP, the origin the
        /// announcement names, which `key` says another sent if one did
        /// ([`SessionKey::SapBy`]).
        from: IpAddr,
        /// How it was found.
        via: Via,
        /// The announcement it came from. A new version of a session is
        /// found again under the same key, with no Lost before it.
        key: SessionKey,
    },
    /// A session is no longer offered. For SAP the name is the session's
    /// name; for RAVENNA, the session name the device lists. `from` is the
    /// address its streams were found from, which tells apart sessions of
    /// one name from different senders.
    Lost {
        /// The session's name.
        name: String,
        /// The address its streams were found from.
        from: IpAddr,
        /// How it was found.
        via: Via,
        /// The announcement that went: the key its streams were found under.
        key: SessionKey,
    },
    /// A stream a session offers that is over a limit
    /// ([`anyway_stream_proto::sdp::MAX_SAMPLE_RATE`],
    /// [`anyway_stream_proto::sdp::MAX_RING_BYTES`]): not offered, and said
    /// once per session or version, with the session's [`SessionKey`].
    /// [`Browser::left_out`] counts them.
    LeftOut {
        /// The stream left out, and which limit it is over.
        left_out: LeftOut,
        /// The address of the host that offers it, as for `Found`.
        from: IpAddr,
        /// How it was found.
        via: Via,
        /// The announcement it came from.
        key: SessionKey,
    },
    /// A host asked over SAP for the deletion of a session it did not
    /// announce. The session is still on offer, and its own sender's
    /// repeats bring no new event. A program that believes `sender` (see
    /// [`SessionKey::SapBy`]) treats it as Lost and calls
    /// [`Browser::forget`], so that the session is found again if it is
    /// still announced.
    WithdrawnByAnother {
        /// The session's name.
        name: String,
        /// The address its streams were found from.
        from: IpAddr,
        /// The session named, as it was found.
        key: SessionKey,
        /// The address the deletion came from.
        sender: IpAddr,
    },
}

impl StreamEvent {
    /// The announcement the event is about.
    pub fn key(&self) -> &SessionKey {
        match self {
            StreamEvent::Found { key, .. }
            | StreamEvent::Lost { key, .. }
            | StreamEvent::LeftOut { key, .. }
            | StreamEvent::WithdrawnByAnother { key, .. } => key,
        }
    }

    /// The events a change in a SAP [`Directory`] makes, as the browser
    /// makes them: one Found per stream of an added session, one Lost for
    /// a removed one, one WithdrawnByAnother for a deletion by a host that
    /// did not announce it.
    pub fn from_sap(event: Event) -> Vec<StreamEvent> {
        match event {
            Event::Added(session) => {
                let key = SessionKey::of_sap(&session);
                let found = session
                    .streams
                    .into_iter()
                    .map(|stream| StreamEvent::Found {
                        stream,
                        from: session.origin,
                        via: Via::Sap,
                        key: key.clone(),
                    });
                let left_out = session
                    .left_out
                    .into_iter()
                    .map(|left_out| StreamEvent::LeftOut {
                        left_out,
                        from: session.origin,
                        via: Via::Sap,
                        key: key.clone(),
                    });
                found.chain(left_out).collect()
            }
            Event::Removed(session) => vec![StreamEvent::sap_lost(&session)],
            Event::DeletionByAnother { session, sender } => {
                vec![StreamEvent::WithdrawnByAnother {
                    name: session.name().to_string(),
                    from: session.origin,
                    key: SessionKey::of_sap(&session),
                    sender,
                }]
            }
        }
    }

    /// The event a SAP session no longer offered makes: one of those
    /// [`Directory::expire`] returns, or one deleted.
    pub fn sap_lost(session: &Session) -> StreamEvent {
        StreamEvent::Lost {
            name: session.name().to_string(),
            from: session.origin,
            via: Via::Sap,
            key: SessionKey::of_sap(session),
        }
    }

    /// The events a RAVENNA session being listed makes: one Found per stream.
    pub fn from_ravenna(session: &RavennaSession) -> Vec<StreamEvent> {
        let key = SessionKey::Ravenna {
            session: session.name.clone(),
            address: session.address,
        };
        let via = Via::Ravenna {
            session: session.name.clone(),
        };
        let found = session.streams.iter().map(|stream| StreamEvent::Found {
            stream: stream.clone(),
            from: IpAddr::V4(session.address),
            via: via.clone(),
            key: key.clone(),
        });
        let left_out = session
            .left_out
            .iter()
            .map(|left_out| StreamEvent::LeftOut {
                left_out: left_out.clone(),
                from: IpAddr::V4(session.address),
                via: via.clone(),
                key: key.clone(),
            });
        found.chain(left_out).collect()
    }

    /// The event a RAVENNA session no longer listed makes.
    pub fn ravenna_lost(name: &str, address: Ipv4Addr) -> StreamEvent {
        StreamEvent::Lost {
            name: name.to_string(),
            from: IpAddr::V4(address),
            via: Via::Ravenna {
                session: name.to_string(),
            },
            key: SessionKey::Ravenna {
                session: name.to_string(),
                address,
            },
        }
    }
}

/// The ways streams are being looked for.
pub struct Browser {
    /// The SAP socket, and its group kept joined through the interface
    /// going away and coming back (see [`crate::link`]).
    sap: Option<(UdpSocket, Membership)>,
    ravenna: Option<RavennaBrowser>,
    ravenna_unavailable: Option<String>,
    directory: Directory,
    /// The RAVENNA sessions on offer.
    sessions: Vec<RavennaSession>,
    /// Streams over a limit in the RAVENNA sessions listed.
    ravenna_left_out: u64,
}

impl Browser {
    /// Starts looking. A RAVENNA browser that cannot start is not an error
    /// on multicast, since SAP still works: see [`Browser::ravenna_unavailable`].
    pub fn start(interface: Ipv4Addr, lookup: &Lookup) -> io::Result<Browser> {
        let (sap, ravenna, ravenna_unavailable) = match lookup {
            Lookup::Multicast => {
                let sap = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)?;
                let membership = Membership::joined(sap::MULTICAST, interface).seldom();
                match RavennaBrowser::start(interface) {
                    Ok(browser) => (Some((sap, membership)), Some(browser), None),
                    Err(error) => (Some((sap, membership)), None, Some(error.to_string())),
                }
            }
            Lookup::Dns { server, domain } => (
                None,
                Some(RavennaBrowser::start_with_server(*server, domain)?),
                None,
            ),
        };
        Ok(Browser {
            sap,
            ravenna,
            ravenna_unavailable,
            directory: Directory::new(),
            sessions: Vec::new(),
            ravenna_left_out: 0,
        })
    }

    /// Holds at most `limits` of what is announced over SAP from now on
    /// ([`Directory::set_limits`], which says what is held beyond them): for a program with little memory, right
    /// after [`Browser::start`].
    pub fn limit_announcements(&mut self, limits: DirectoryLimits) {
        self.directory.set_limits(limits);
    }

    /// Why RAVENNA sessions are not being looked for now: the multicast DNS
    /// browser could not start (SAP still is looked for), or there is no way
    /// to the DNS server. The latter may change with each
    /// [`Browser::poll`]: it is asked again until it can be.
    pub fn ravenna_unavailable(&self) -> Option<&str> {
        self.ravenna_unavailable.as_deref()
    }

    /// Waits at most 50 ms for a SAP announcement, then appends everything
    /// new from both sources, including SAP sessions unheard for longer than
    /// they are held ([`Session::expiry_ns`](crate::discovery::Session::expiry_ns):
    /// ten of their intervals, at least 300 s and at most an hour).
    pub fn poll(&mut self, events: &mut Vec<StreamEvent>) -> io::Result<()> {
        match &mut self.sap {
            None => std::thread::sleep(Duration::from_millis(50)),
            Some((socket, membership)) => {
                membership.poll(socket, local_now_ns());
                let mut buf = [0u8; 4096];
                let packet = match socket.recv_from(&mut buf) {
                    Ok((length, from)) => {
                        membership.heard(local_now_ns());
                        Some((length, from.ip()))
                    }
                    // One datagram's error (Windows: an announcement
                    // longer than the buffer) is not the socket's.
                    Err(error)
                        if net::is_timeout(&error)
                            || net::is_interrupted(&error)
                            || net::is_datagram_error(&error) =>
                    {
                        None
                    }
                    Err(error) => {
                        // Do not let a caller that loops spin on a socket that keeps failing.
                        std::thread::sleep(Duration::from_millis(50));
                        return Err(error);
                    }
                };
                let packet = packet.map(|(length, from)| (&buf[..length], from));
                self.take_sap(packet, local_now_ns(), events);
            }
        }
        while let Some(event) = self.ravenna.as_ref().and_then(|r| r.next_event()) {
            self.take_ravenna(event, events);
        }
        Ok(())
    }

    /// Lets go of a SAP session, for a program that has decided it is gone
    /// ([`StreamEvent::WithdrawnByAnother`]) or is not to be believed: it is
    /// no longer chosen by name, and is found again when it is next
    /// announced. No event is made. False if it is not held, or not SAP's.
    pub fn forget(&mut self, key: &SessionKey) -> bool {
        let (origin, session_id, sender) = match key {
            SessionKey::Sap { origin, session_id } => (*origin, *session_id, None),
            SessionKey::SapBy {
                origin,
                session_id,
                sender,
            } => (*origin, *session_id, Some(*sender)),
            SessionKey::Ravenna { .. } => return false,
        };
        self.directory.forget(origin, session_id, sender).is_some()
    }

    /// Takes what SAP brought by `now_ns`, local time: a packet and the
    /// address it came from, if one arrived, and the sessions that have
    /// stopped announcing.
    fn take_sap(
        &mut self,
        packet: Option<(&[u8], IpAddr)>,
        now_ns: i64,
        events: &mut Vec<StreamEvent>,
    ) {
        if let Some(event) = packet
            .and_then(|(packet, from)| self.directory.handle_packet_from(packet, from, now_ns))
        {
            events.extend(StreamEvent::from_sap(event));
        }
        for session in self.directory.expire(now_ns) {
            events.push(StreamEvent::sap_lost(&session));
        }
    }

    fn take_ravenna(&mut self, event: RavennaEvent, events: &mut Vec<StreamEvent>) {
        match event {
            RavennaEvent::Added(session) => {
                self.ravenna_left_out += session.left_out.len() as u64;
                events.extend(StreamEvent::from_ravenna(&session));
                // One device lists a name once; two devices may list one name.
                self.sessions
                    .retain(|held| !(held.name == session.name && held.address == session.address));
                self.sessions.push(session);
            }
            RavennaEvent::Removed { name, address } => {
                // Only the session this device listed; another device may
                // list the same name.
                if let Some(index) = self
                    .sessions
                    .iter()
                    .position(|held| held.name == name && held.address == address)
                {
                    self.sessions.remove(index);
                    events.push(StreamEvent::ravenna_lost(&name, address));
                }
            }
            RavennaEvent::ServerUnreachable { server, error } => {
                self.ravenna_unavailable = Some(format!(
                    "the DNS server {server} cannot be reached ({error}); it is asked again"
                ));
            }
            RavennaEvent::ServerReachable { .. } => self.ravenna_unavailable = None,
        }
    }

    /// How many new SAP sessions were dropped because the directory held
    /// [`MAX_SESSIONS`](crate::discovery::MAX_SESSIONS) already.
    pub fn sap_dropped(&self) -> u64 {
        self.directory.dropped()
    }

    /// How many streams were left out for being over a limit
    /// ([`StreamEvent::LeftOut`]), SAP and RAVENNA, counted once per
    /// session or version heard.
    pub fn left_out(&self) -> u64 {
        self.directory.left_out() + self.ravenna_left_out
    }

    /// A stream left out for being over a limit whose session is named
    /// like `text` (as [`Browser::find`] matches), to say why it is not
    /// found.
    pub fn left_out_named(&self, text: &str) -> Option<&LeftOut> {
        let wanted = text.to_lowercase();
        let sap = self.directory.sessions().iter().flat_map(|s| &s.left_out);
        let ravenna = self.sessions.iter().flat_map(|s| &s.left_out);
        sap.chain(ravenna)
            .find(|left_out| named_like(&left_out.name, &wanted))
    }

    /// How many sessions are announced over SAP.
    pub fn sap_sessions(&self) -> usize {
        self.directory.sessions().len()
    }

    /// The names of the sessions heard so far, SAP then RAVENNA.
    pub fn heard(&self) -> Vec<String> {
        let sap = self.directory.sessions().iter().map(|s| s.name());
        let ravenna = self.sessions.iter().map(|s| s.name.as_str());
        sap.chain(ravenna).map(str::to_string).collect()
    }

    /// The streams on offer that `text` names, one a session (its first
    /// stream named so; for RAVENNA, its first stream if the session's own
    /// name matches), each with whether the name is exactly `text`; only
    /// those found from `from`, if given: sent from that address, or else
    /// (none so) offered in its name by another host. SAP's first, and of
    /// those what the origin announced itself.
    fn named(&self, text: &str, from: Option<IpAddr>) -> Vec<Named<'_>> {
        let wanted = text.to_lowercase();
        let mut found = Vec::new();
        for session in self.directory.sessions() {
            let named = session
                .streams
                .iter()
                .find(|s| named_like(&s.name, &wanted));
            if let Some(stream) = named {
                found.push(Named {
                    exact: named_exactly(&stream.name, &wanted),
                    from: session.origin,
                    by: session.announced_by_another(),
                    sdp: &session.sdp,
                    stream: stream.clone(),
                    source: DescriptionSource::Sap {
                        origin: session.origin,
                        session_id: stream.session_id,
                    },
                });
            }
        }
        found.sort_by_key(|n| n.by.is_some());
        for session in &self.sessions {
            let by_session = named_like(&session.name, &wanted);
            let named = session
                .streams
                .iter()
                .find(|s| by_session || named_like(&s.name, &wanted));
            if let Some(stream) = named {
                let url =
                    rtsp::session_url(&session.address.to_string(), session.port, &session.name);
                found.push(Named {
                    exact: named_exactly(&session.name, &wanted)
                        || named_exactly(&stream.name, &wanted),
                    from: IpAddr::V4(session.address),
                    by: None,
                    sdp: &session.sdp,
                    stream: stream.clone(),
                    source: DescriptionSource::Rtsp { url },
                });
            }
        }
        if let Some(from) = from {
            let sent = found.iter().any(|n| n.sender() == from);
            found.retain(|n| {
                if sent {
                    n.sender() == from
                } else {
                    n.from == from
                }
            });
        }
        found
    }

    /// The one stream `text` names, ignoring case: one whose name is
    /// exactly `text` (as it came, or as it is shown escaped) wins;
    /// otherwise one whose name contains it. A RAVENNA session is named by
    /// its own name too (a device may list a session under one name and
    /// describe its stream under another). When no name is exactly `text`
    /// and it reads as `NAME@ADDRESS`, only the sender at that address is
    /// taken (so a stream named `Desk@192.0.2.1` is still chosen by that
    /// name). One stream found more than once, from SAP and as a RAVENNA
    /// session (same sender, destination group, port and format), is one
    /// choice, its SAP description taken: the sender itself repeats and
    /// withdraws it, and reading it again needs no RTSP connection. Never
    /// the first of different streams: more than one, and it is
    /// [`Ambiguous`], listing them. With where the stream's
    /// description can be read again: its SAP session, or the RTSP URL of
    /// the RAVENNA session it was listed in (see [`crate::redescribe`]).
    ///
    /// What is chosen from is what has been heard so far: a second sender
    /// of the name not heard yet (SAP repeats about every 30 s) is not
    /// known.
    pub fn choose(&self, text: &str) -> Result<Option<(StreamInfo, DescriptionSource)>, Ambiguous> {
        Ok(self
            .choose_described(text)?
            .map(|(stream, described)| (stream, described.source)))
    }

    /// [`Browser::choose`], with what the description it was found in says
    /// beyond the stream: where it is read again, and its media clock
    /// ([`crate::media_clock::MediaClockKind::of`], from the description's
    /// text as heard). No sources are taken from its source filter: a
    /// stream found by name is received from any source, as by
    /// [`Browser::choose`].
    pub fn choose_described(
        &self,
        text: &str,
    ) -> Result<Option<(StreamInfo, StreamDescription)>, Ambiguous> {
        Ok(self
            .choose_with_description(text)?
            .map(|(stream, described, _)| (stream, described)))
    }

    /// [`Browser::choose_described`], with the text of the description the
    /// stream was found in, as heard: for what else it says, such as
    /// whether the stream is sent twice (`a=group:DUP`, read with
    /// [`anyway_stream_proto::sdp::Sdp::duplicates`]).
    pub fn choose_with_description(
        &self,
        text: &str,
    ) -> Result<Option<(StreamInfo, StreamDescription, String)>, Ambiguous> {
        let mut named = self.named(text, None);
        if named.iter().any(|n| n.exact) {
            named.retain(|n| n.exact);
        } else if let Some((name, address)) = text.rsplit_once('@') {
            if let Ok(address) = address.parse::<IpAddr>() {
                named = self.named(name, Some(address));
                if named.iter().any(|n| n.exact) {
                    named.retain(|n| n.exact);
                }
            }
        }
        // One stream found by SAP and as a RAVENNA session: the first, SAP.
        let mut kept: Vec<Named<'_>> = Vec::new();
        for one in named {
            if !kept.iter().any(|k| k.same_stream(&one)) {
                kept.push(one);
            }
        }
        let mut named = kept;
        match named.len() {
            0 => Ok(None),
            1 => {
                let one = named.remove(0);
                let media_clock = match Sdp::parse(one.sdp) {
                    Ok(sdp) => MediaClockKind::of(&sdp, &one.stream),
                    Err(_) => MediaClockKind::from_stream(&one.stream),
                };
                let described = StreamDescription::of(&one.stream)
                    .media_clock(media_clock)
                    .read_again_from(one.source);
                Ok(Some((one.stream, described, one.sdp.to_string())))
            }
            _ => Err(Ambiguous {
                candidates: named
                    .into_iter()
                    .map(|n| {
                        let sender = n.sender();
                        (n.stream.name, sender)
                    })
                    .collect(),
            }),
        }
    }

    /// The text of the description of the session `key` names, as heard,
    /// while it is on offer: a SAP announcement or a RAVENNA session.
    pub fn description_of(&self, key: &SessionKey) -> Option<&str> {
        match key {
            SessionKey::Sap { .. } | SessionKey::SapBy { .. } => self
                .directory
                .sessions()
                .iter()
                .find(|s| SessionKey::of_sap(s) == *key)
                .map(|s| s.sdp.as_str()),
            SessionKey::Ravenna { session, address } => self
                .sessions
                .iter()
                .find(|s| s.name == *session && s.address == *address)
                .map(|s| s.sdp.as_str()),
        }
    }

    /// [`Browser::choose`], `None` when it is ambiguous too.
    pub fn find_described(&self, text: &str) -> Option<(StreamInfo, DescriptionSource)> {
        self.choose(text).ok().flatten()
    }

    /// The stream of [`Browser::choose`], `None` when none or more than one
    /// is named so.
    pub fn find(&self, text: &str) -> Option<StreamInfo> {
        self.find_described(text).map(|(stream, _)| stream)
    }
}

/// A stream a text names, as [`Browser::choose`] weighs it.
struct Named<'a> {
    exact: bool,
    from: IpAddr,
    /// The host that announced it, when that was not `from`.
    by: Option<IpAddr>,
    /// The description it was found in, as heard.
    sdp: &'a str,
    stream: StreamInfo,
    source: DescriptionSource,
}

impl Named<'_> {
    /// The address it was announced from.
    fn sender(&self) -> IpAddr {
        self.by.unwrap_or(self.from)
    }

    /// Whether `other` is this stream found again: same host it is offered
    /// for, group, port and format.
    fn same_stream(&self, other: &Named) -> bool {
        let (a, b) = (&self.stream, &other.stream);
        self.from == other.from
            && a.destination == b.destination
            && a.port == b.port
            && a.encoding == b.encoding
            && a.sample_rate == b.sample_rate
            && a.channels == b.channels
    }
}

/// More than one stream is named so ([`Browser::choose`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ambiguous {
    candidates: Vec<(String, IpAddr)>,
}

impl Ambiguous {
    /// Each stream named so: its name (as it came; show it with
    /// [`anyway_stream_proto::text::shown`]) and the address it was
    /// announced from, which chooses it as `NAME@ADDRESS`.
    pub fn candidates(&self) -> impl Iterator<Item = (&str, IpAddr)> + '_ {
        self.candidates
            .iter()
            .map(|(name, from)| (name.as_str(), *from))
    }
}

impl fmt::Display for Ambiguous {
    /// Lists them, names shown escaped, and says how to choose one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("more than one stream is named like that: ")?;
        for (index, (name, from)) in self.candidates().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "\"{}\" from {from}", shown(name))?;
        }
        f.write_str("; give a name exactly (as printed), or NAME@ADDRESS")
    }
}

impl std::error::Error for Ambiguous {}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream_proto::pcm::Encoding;
    use anyway_stream_proto::sdp::{RefClock, Sdp};

    use crate::discovery::EXPIRY_NS;

    fn browser() -> Browser {
        Browser {
            sap: None,
            ravenna: None,
            ravenna_unavailable: Some("no multicast".to_string()),
            directory: Directory::new(),
            sessions: Vec::new(),
            ravenna_left_out: 0,
        }
    }

    fn stream(name: &str) -> StreamInfo {
        StreamInfo {
            name: name.to_string(),
            origin: Ipv4Addr::new(192, 0, 2, 5),
            session_id: 1,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, 1, 1),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: 48_000,
            channels: 2,
            frames_per_packet: 48,
            ref_clock: RefClock::Local,
            media_clock_offset: Some(0),
            source: None,
        }
    }

    fn session(name: &str, stream_name: &str) -> RavennaSession {
        RavennaSession {
            name: name.to_string(),
            address: Ipv4Addr::new(192, 0, 2, 9),
            port: 554,
            sdp: String::new(),
            streams: vec![stream(stream_name)],
            left_out: Vec::new(),
        }
    }

    fn sdp(name: &str, origin: Ipv4Addr) -> String {
        format!(
            "v=0\r\no=- 77 1 IN IP4 {origin}\r\ns={name}\r\nc=IN IP4 239.69.0.5/32\r\n\
             t=0 0\r\nm=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
        )
    }

    fn announce(name: &str, origin: Ipv4Addr) -> Vec<u8> {
        let text = sdp(name, origin);
        sap::write(false, sap::id_hash(&text), origin, &text)
    }

    /// A packet sent by the host it names.
    fn told(packet: &[u8]) -> Option<(&[u8], IpAddr)> {
        Some((packet, sap::SapPacket::parse(packet).unwrap().origin))
    }

    /// A stream sent twice (ST 2022-7), announced as one description of
    /// two sections in a DUP group: chosen once by name, with the text it
    /// came in, which names both legs; and the text found by its key.
    #[test]
    fn a_duplicated_stream_is_one_choice_with_its_description() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let text = format!(
            "v=0\r\no=- 78 1 IN IP4 {origin}\r\ns=Pair\r\nt=0 0\r\n\
             a=group:DUP primary secondary\r\n\
             m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.0.5/32\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mid:primary\r\n\
             m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.0.6/32\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mid:secondary\r\n"
        );
        let mut browser = browser();
        let mut events = Vec::new();
        let packet = sap::write(false, sap::id_hash(&text), origin, &text);
        browser.take_sap(told(&packet), 0, &mut events);
        // Two streams found, one session.
        let keys: Vec<&SessionKey> = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Found { .. }))
            .map(StreamEvent::key)
            .collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], keys[1]);
        assert_eq!(browser.description_of(keys[0]), Some(text.as_str()));
        let (stream, described, heard) = browser.choose_with_description("pair").unwrap().unwrap();
        assert_eq!(stream.destination, Ipv4Addr::new(239, 69, 0, 5));
        assert_eq!(heard, text);
        let sdp = Sdp::parse(&heard).unwrap();
        let pair = sdp.duplicates().remove(0).unwrap();
        assert_eq!(pair.streams().len(), 2);
        assert_eq!(
            described.source,
            DescriptionSource::Sap {
                origin: IpAddr::V4(origin),
                session_id: 78
            }
        );
        // Another session's key finds nothing.
        let gone = SessionKey::Sap {
            origin: IpAddr::V4(origin),
            session_id: 79,
        };
        assert_eq!(browser.description_of(&gone), None);
    }

    const DEVICE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 5);
    const STRANGER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66));

    fn own_key() -> SessionKey {
        SessionKey::Sap {
            origin: IpAddr::V4(DEVICE),
            session_id: 77,
        }
    }

    fn strangers_key() -> SessionKey {
        SessionKey::SapBy {
            origin: IpAddr::V4(DEVICE),
            session_id: 77,
            sender: STRANGER,
        }
    }

    /// One packet in a device's name from another computer: a key of its
    /// own, and the device's description, stream and choice by name stay.
    #[test]
    fn an_announcement_in_anothers_name_stands_beside_it_with_its_sender() {
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_sap(told(&announce("Stage", DEVICE)), 0, &mut events);
        assert_eq!(events.pop().unwrap().key(), &own_key());
        // The same session, sent elsewhere.
        let text = sdp("Stage", DEVICE)
            .replace("77 1 IN", "77 2 IN")
            .replace("239.69.0.5", "239.69.0.99");
        let forged = sap::write(false, sap::id_hash(&text), DEVICE, &text);
        browser.take_sap(Some((&forged, STRANGER)), 1, &mut events);
        match events.as_slice() {
            [StreamEvent::Found { from, key, .. }] => {
                assert_eq!(*from, IpAddr::V4(DEVICE), "as claimed");
                assert_eq!(*key, strangers_key());
                assert_eq!(key.announced_by_another(), Some(STRANGER));
                assert_eq!(key.to_string(), "sap 192.0.2.5 77 by 192.0.2.66");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(own_key().announced_by_another(), None);
        assert_eq!(
            browser.description_of(&own_key()),
            Some(sdp("Stage", DEVICE).as_str())
        );
        assert_eq!(
            browser.description_of(&strangers_key()),
            Some(text.as_str())
        );
        // By name they are two, each chosen by the address that sent it.
        let ambiguous = browser.choose("Stage").unwrap_err();
        let candidates: Vec<_> = ambiguous.candidates().collect();
        assert_eq!(
            candidates,
            [("Stage", IpAddr::V4(DEVICE)), ("Stage", STRANGER)]
        );
        let group = |text: &str| browser.choose(text).unwrap().unwrap().0.destination;
        assert_eq!(group("Stage@192.0.2.5"), Ipv4Addr::new(239, 69, 0, 5));
        assert_eq!(group("Stage@192.0.2.66"), Ipv4Addr::new(239, 69, 0, 99));
        // The device's repeat is no news: nothing was overwritten.
        events.clear();
        browser.take_sap(told(&announce("Stage", DEVICE)), 2, &mut events);
        assert!(events.is_empty(), "{events:?}");
        // Forgotten, only the device's is left, and the other is told
        // again when it comes again.
        assert!(browser.forget(&strangers_key()));
        assert!(!browser.forget(&strangers_key()));
        assert_eq!(
            browser.choose("Stage").unwrap().unwrap().0.destination,
            Ipv4Addr::new(239, 69, 0, 5)
        );
        browser.take_sap(Some((&forged, STRANGER)), 3, &mut events);
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn a_deletion_in_anothers_name_is_told_and_removes_nothing() {
        let mut browser = browser();
        let mut events = Vec::new();
        let text = sdp("Stage", DEVICE);
        let deletion = sap::write(true, sap::id_hash(&text), DEVICE, &text);
        // Of a session nobody announced: nothing to say.
        browser.take_sap(Some((&deletion, STRANGER)), 0, &mut events);
        assert!(events.is_empty(), "{events:?}");
        browser.take_sap(told(&announce("Stage", DEVICE)), 0, &mut events);
        events.clear();
        browser.take_sap(Some((&deletion, STRANGER)), 1, &mut events);
        match events.as_slice() {
            [StreamEvent::WithdrawnByAnother {
                name, key, sender, ..
            }] => {
                assert_eq!((name.as_str(), *sender), ("Stage", STRANGER));
                assert_eq!(*key, own_key());
            }
            other => panic!("{other:?}"),
        }
        assert!(browser.find("Stage").is_some());
        // A program that believes it forgets the session, and hears of it
        // again if it goes on.
        assert!(browser.forget(&own_key()));
        assert!(browser.find("Stage").is_none());
        events.clear();
        browser.take_sap(told(&announce("Stage", DEVICE)), 2, &mut events);
        assert!(matches!(events.as_slice(), [StreamEvent::Found { .. }]));
        // Its own deletion removes it.
        events.clear();
        browser.take_sap(told(&deletion), 3, &mut events);
        assert!(matches!(events.as_slice(), [StreamEvent::Lost { key, .. }] if *key == own_key()));
        assert!(browser.find("Stage").is_none());
    }

    /// A gateway that announces for a device: found, replaced, chosen by
    /// either address, and withdrawn by the gateway, under one key.
    #[test]
    fn a_gateway_announces_changes_and_withdraws_for_a_device() {
        let mut browser = browser();
        let mut events = Vec::new();
        let first = announce("Stage", DEVICE);
        browser.take_sap(Some((&first, STRANGER)), 0, &mut events);
        let text = sdp("Stage", DEVICE).replace("77 1 IN", "77 2 IN");
        let second = sap::write(false, sap::id_hash(&text), DEVICE, &text);
        browser.take_sap(Some((&second, STRANGER)), 1, &mut events);
        assert_eq!(browser.sap_sessions(), 1);
        for name in ["Stage", "Stage@192.0.2.5", "Stage@192.0.2.66"] {
            assert!(browser.choose(name).unwrap().is_some(), "{name}");
        }
        let deletion = sap::write(true, sap::id_hash(&text), DEVICE, &text);
        browser.take_sap(Some((&deletion, STRANGER)), 2, &mut events);
        assert!(matches!(
            events.as_slice(),
            [
                StreamEvent::Found { .. },
                StreamEvent::Found { .. },
                StreamEvent::Lost { .. }
            ]
        ));
        assert!(events.iter().all(|e| *e.key() == strangers_key()));
    }

    /// A device with two addresses announces one session from both, naming
    /// one: one choice by name, the origin's own.
    #[test]
    fn one_stream_announced_from_two_addresses_is_one_choice() {
        let mut browser = browser();
        let mut events = Vec::new();
        let packet = announce("Stage", DEVICE);
        browser.take_sap(Some((&packet, STRANGER)), 0, &mut events);
        browser.take_sap(told(&packet), 0, &mut events);
        assert_eq!(events.len(), 2);
        assert!(browser.choose("Stage").unwrap().is_some());
    }

    /// An origin in IPv6, which an IPv4 packet may carry, is never the
    /// sender's; one IPv4 address written both ways is one.
    #[test]
    fn origins_and_senders_of_ip_version_6() {
        let text = sdp("Six", DEVICE);
        let mut packet = vec![0x30, 0, 0x12, 0x34];
        let origin: IpAddr = "2001:db8::5".parse().unwrap();
        let IpAddr::V6(v6) = origin else { panic!() };
        packet.extend_from_slice(&v6.octets());
        packet.extend_from_slice(text.as_bytes());
        for (sender, by) in [(STRANGER, Some(STRANGER)), (origin, None)] {
            let mut directory = Directory::new();
            let event = directory.handle_packet_from(&packet, sender, 0).unwrap();
            let found = StreamEvent::from_sap(event).remove(0);
            assert_eq!(found.key().announced_by_another(), by);
        }
        let mut directory = Directory::new();
        let mapped = IpAddr::V6(DEVICE.to_ipv6_mapped());
        let packet = announce("Four", DEVICE);
        let event = directory.handle_packet_from(&packet, mapped, 0).unwrap();
        assert_eq!(StreamEvent::from_sap(event)[0].key(), &own_key());
        assert!(directory.handle_packet(&packet, 1).is_none(), "the same");
    }

    #[test]
    fn a_name_two_streams_match_is_refused_and_an_exact_one_wins() {
        let (first, second) = (Ipv4Addr::new(192, 0, 2, 5), Ipv4Addr::new(192, 0, 2, 6));
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_sap(told(&announce("Stage", first)), 0, &mut events);
        browser.take_sap(told(&announce("Stage Left", second)), 0, &mut events);
        // Exact (ignoring case) wins over a longer name containing it.
        let found = browser.choose("stage").unwrap().unwrap();
        assert_eq!((found.0.name.as_str(), found.0.origin), ("Stage", first));
        assert_eq!(browser.find("STAGE").map(|s| s.origin), Some(first));
        // Two that merely contain it: refused, both listed, escaped.
        let error = browser.choose("tag").unwrap_err();
        assert_eq!(error.candidates().count(), 2);
        let said = error.to_string();
        assert!(said.contains("\"Stage\" from 192.0.2.5"), "{said}");
        assert!(said.contains("\"Stage Left\" from 192.0.2.6"), "{said}");
        assert!(browser.find("tag").is_none());
        assert!(browser.find_described("tag").is_none());
        // Two of one name from two senders: refused, unless the sender is
        // given.
        browser.take_sap(told(&announce("Stage", second)), 0, &mut events);
        let error = browser.choose("Stage").unwrap_err();
        let mut candidates: Vec<_> = error.candidates().collect();
        candidates.sort();
        assert_eq!(
            candidates,
            [("Stage", IpAddr::V4(first)), ("Stage", IpAddr::V4(second))]
        );
        let found = browser.choose("Stage@192.0.2.6").unwrap().unwrap();
        assert_eq!((found.0.name.as_str(), found.0.origin), ("Stage", second));
        assert_eq!(browser.choose("Stage@198.51.100.1"), Ok(None));
        // Names that print alike are told apart, escaped.
        browser.take_sap(
            told(&announce("Mix\u{200b}", Ipv4Addr::new(192, 0, 2, 7))),
            0,
            &mut events,
        );
        browser.take_sap(
            told(&announce("Mix", Ipv4Addr::new(192, 0, 2, 8))),
            0,
            &mut events,
        );
        assert_eq!(browser.choose("mix").unwrap().unwrap().0.name, "Mix");
        assert_eq!(
            browser.choose("mix\\u{200b}").unwrap().unwrap().0.name,
            "Mix\u{200b}"
        );
    }

    #[test]
    fn a_stream_chosen_by_name_has_the_media_clock_its_description_gives() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let mut browser = browser();
        let mut events = Vec::new();
        let text = sdp("Own", origin) + "a=mediaclk:sender\r\n";
        let packet = sap::write(false, sap::id_hash(&text), origin, &text);
        browser.take_sap(told(&packet), 0, &mut events);
        // Another sender (one origin's session id names one session).
        browser.take_sap(
            told(&announce("Plain", Ipv4Addr::new(192, 0, 2, 6))),
            0,
            &mut events,
        );
        let (stream, described) = browser.choose_described("Own").unwrap().unwrap();
        assert_eq!(stream.media_clock_offset, None);
        assert_eq!(described.media_clock, MediaClockKind::Sender);
        assert!(described.sources.is_empty());
        assert!(matches!(described.source, DescriptionSource::Sap { .. }));
        let (_, described) = browser.choose_described("Plain").unwrap().unwrap();
        assert_eq!(described.media_clock, MediaClockKind::Unstated);
        // A RAVENNA session's description, as fetched.
        let mut listed = session("Listed", "Listed");
        listed.sdp = sdp("Listed", Ipv4Addr::new(192, 0, 2, 9)) + "a=mediaclk:sender\r\n";
        listed.streams = Sdp::parse(&listed.sdp).unwrap().streams();
        browser.take_ravenna(RavennaEvent::Added(listed), &mut events);
        let (_, described) = browser.choose_described("Listed").unwrap().unwrap();
        assert_eq!(described.media_clock, MediaClockKind::Sender);
        assert!(matches!(described.source, DescriptionSource::Rtsp { .. }));
    }

    #[test]
    fn a_stream_offered_by_sap_and_as_a_ravenna_session_is_one_choice() {
        // A device that announces a stream by SAP and lists the same one
        // as a RAVENNA session: one stream (same sender, group, port and
        // format), chosen by name and by NAME@ADDRESS, from SAP.
        let device = Ipv4Addr::new(192, 0, 2, 9);
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_sap(told(&announce("Stage", device)), 0, &mut events);
        let sap = browser.directory.sessions()[0].streams[0].clone();
        let mut listed = session("Stage", "Stage");
        listed.streams = vec![sap.clone()];
        browser.take_ravenna(RavennaEvent::Added(listed), &mut events);
        for text in ["Stage", "stage", "Stage@192.0.2.9", "tag"] {
            let (stream, source) = browser.choose(text).unwrap().unwrap();
            assert_eq!(stream, sap, "{text}");
            assert!(matches!(source, DescriptionSource::Sap { .. }), "{text}");
        }
        assert_eq!(browser.find("Stage"), Some(sap.clone()));
        // Another stream of that name from another sender is another
        // choice: refused, both listed.
        browser.take_sap(
            told(&announce("Stage", Ipv4Addr::new(192, 0, 2, 10))),
            0,
            &mut events,
        );
        assert_eq!(browser.choose("Stage").unwrap_err().candidates().count(), 2);
        assert_eq!(browser.choose("Stage@192.0.2.9").unwrap().unwrap().0, sap);
    }

    #[test]
    fn two_different_streams_of_one_name_from_one_device_are_refused() {
        // Same device, same name, other groups: two streams.
        let device = Ipv4Addr::new(192, 0, 2, 9);
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_sap(told(&announce("Stage", device)), 0, &mut events);
        let mut other = stream("Stage");
        other.origin = device;
        other.destination = Ipv4Addr::new(239, 69, 9, 9);
        let mut listed = session("Stage", "Stage");
        listed.streams = vec![other];
        browser.take_ravenna(RavennaEvent::Added(listed), &mut events);
        let error = browser.choose("Stage@192.0.2.9").unwrap_err();
        assert_eq!(error.candidates().count(), 2);
    }

    #[test]
    fn a_name_holding_an_at_and_an_address_is_chosen_by_that_name() {
        let mut browser = browser();
        let mut events = Vec::new();
        let sender = Ipv4Addr::new(192, 0, 2, 5);
        browser.take_sap(told(&announce("Desk@192.0.2.1", sender)), 0, &mut events);
        browser.take_sap(
            told(&announce("Desk", Ipv4Addr::new(192, 0, 2, 1))),
            0,
            &mut events,
        );
        // The whole text is an exact name: that one.
        let found = browser.choose("Desk@192.0.2.1").unwrap().unwrap().0;
        assert_eq!(
            (found.name.as_str(), found.origin),
            ("Desk@192.0.2.1", sender)
        );
        // Read as NAME@ADDRESS only when no name is exactly the text.
        browser.take_sap(
            told(&announce("Desk", Ipv4Addr::new(192, 0, 2, 2))),
            0,
            &mut events,
        );
        let found = browser.choose("Desk@192.0.2.2").unwrap().unwrap().0;
        assert_eq!(
            (found.name.as_str(), found.origin),
            ("Desk", Ipv4Addr::new(192, 0, 2, 2))
        );
    }

    #[test]
    fn a_protected_stream_is_said_not_offered_and_a_plain_one_of_its_name_is_chosen() {
        let (secret, plain) = (Ipv4Addr::new(192, 0, 2, 5), Ipv4Addr::new(192, 0, 2, 6));
        let mut browser = browser();
        let mut events = Vec::new();
        let protected = sdp("Stage", secret).replace("RTP/AVP", "RTP/SAVP");
        browser.take_sap(
            told(&sap::write(false, 1, secret, &protected)),
            0,
            &mut events,
        );
        let [StreamEvent::LeftOut { left_out, .. }] = events.as_slice() else {
            panic!("{events:?}")
        };
        assert_eq!(left_out.limit, anyway_stream_proto::sdp::Limit::Protected);
        // Alone, it is not found: said when asked for, not played.
        assert!(browser.find("stage").is_none());
        assert!(browser.choose("stage").unwrap().is_none());
        assert_eq!(browser.left_out_named("stage").map(|l| l.port), Some(5004));
        // The same name from an unprotected sender is the one chosen.
        browser.take_sap(told(&announce("Stage", plain)), 0, &mut events);
        let found = browser.choose("stage").unwrap().unwrap().0;
        assert_eq!(found.origin, plain);
        assert_eq!(browser.left_out(), 1);
    }

    #[test]
    fn streams_over_a_limit_are_said_and_counted_not_offered() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let mut browser = browser();
        let mut events = Vec::new();
        let big = sdp("Dxd", origin).replace("L24/48000/2", "L24/384000/64");
        browser.take_sap(told(&sap::write(false, 1, origin, &big)), 0, &mut events);
        let [StreamEvent::LeftOut {
            left_out,
            via: Via::Sap,
            ..
        }] = events.as_slice()
        else {
            panic!("{events:?}")
        };
        assert_eq!((left_out.sample_rate, left_out.channels), (384_000, 64));
        assert_eq!(left_out.limit, anyway_stream_proto::sdp::Limit::RingBytes);
        events.clear();
        let mut listed = session("Rack", "Out");
        listed.left_out = Sdp::parse(&big).unwrap().left_out();
        browser.take_ravenna(RavennaEvent::Added(listed), &mut events);
        assert!(matches!(
            events.as_slice(),
            [
                StreamEvent::Found { .. },
                StreamEvent::LeftOut {
                    via: Via::Ravenna { .. },
                    ..
                }
            ]
        ));
        assert_eq!(browser.left_out(), 2);
        assert!(browser.find("dxd").is_none());
        assert_eq!(browser.left_out_named("DXD").map(|l| l.channels), Some(64));
        assert!(browser.left_out_named("stage").is_none());
    }

    #[test]
    fn a_name_with_escapes_is_found_by_its_text_or_as_it_is_shown() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let mut browser = browser();
        let mut events = Vec::new();
        let raw = "Desk\u{1b}[2J\u{202e}A";
        browser.take_sap(told(&announce(raw, origin)), 0, &mut events);
        browser
            .sessions
            .push(session("Rack\u{1b}]52;c;eA==\u{7}", "Out\u{9b}1m"));
        // By the plain part of the name, by the raw name, and by the form
        // printed (which a user can copy from `discover`).
        for text in ["desk", raw, "desk\\u{1b}[2j\\u{202e}a", r"DESK\u{1B}"] {
            let found = browser.find_described(text).map(|(s, _)| s.name);
            assert_eq!(found.as_deref(), Some(raw), "{text:?}");
            assert_eq!(browser.find(text).map(|s| s.name).as_deref(), Some(raw));
        }
        for text in ["rack\\u{1b}]52", "out\\u{9b}1m"] {
            let found = browser.find(text).map(|s| s.name);
            assert_eq!(found.as_deref(), Some("Out\u{9b}1m"), "{text:?}");
        }
        // What `heard` gives is the raw names; the command shows them escaped.
        assert!(browser.heard().iter().any(|n| n == raw));
        let key = SessionKey::Ravenna {
            session: "Rack\u{1b}]52;c;eA==\u{7}".into(),
            address: Ipv4Addr::new(192, 0, 2, 9),
        };
        let shown = key.to_string();
        assert!(
            !shown.chars().any(anyway_stream_proto::text::is_hidden),
            "{shown:?}"
        );
    }

    #[test]
    fn a_sap_session_that_stops_announcing_is_lost() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_sap(told(&announce("Stage", origin)), 0, &mut events);
        assert!(matches!(events.as_slice(), [StreamEvent::Found { .. }]));
        events.clear();
        // Heard again a little later, then silent.
        browser.take_sap(told(&announce("Stage", origin)), 1_000, &mut events);
        browser.take_sap(None, EXPIRY_NS + 1_000, &mut events);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(browser.sap_sessions(), 1);
        browser.take_sap(None, EXPIRY_NS + 1_001, &mut events);
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Lost { name, from, via: Via::Sap, .. }]
                if name == "Stage" && *from == IpAddr::V4(origin)
        ));
        assert_eq!(browser.sap_sessions(), 0);
        assert!(browser.find("stage").is_none());
        assert!(browser.heard().is_empty());
    }

    #[test]
    fn a_session_announced_again_at_a_new_group_keeps_its_key_and_is_not_lost() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let text = |version: u32, group: &str| {
            format!(
                "v=0\r\no=- 77 {version} IN IP4 {origin}\r\ns=Stage\r\nc=IN IP4 {group}/32\r\n\
                 t=0 0\r\nm=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
            )
        };
        let packet = |t: &str| sap::write(false, sap::id_hash(t), origin, t);
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_sap(told(&packet(&text(1, "239.69.0.5"))), 0, &mut events);
        browser.take_sap(told(&packet(&text(2, "239.69.0.6"))), 1, &mut events);
        let key = SessionKey::Sap {
            origin: IpAddr::V4(origin),
            session_id: 77,
        };
        assert!(
            matches!(events.as_slice(), [
                StreamEvent::Found { key: first, .. },
                StreamEvent::Found { stream, key: second, .. },
            ] if *first == key && *second == key
                && stream.destination == Ipv4Addr::new(239, 69, 0, 6)),
            "{events:?}"
        );
        assert_eq!(browser.sap_sessions(), 1);
        // Its withdrawal names the same key.
        events.clear();
        let gone = text(2, "239.69.0.6");
        let withdrawal = sap::write(
            true,
            sap::id_hash(&gone),
            origin,
            &format!("o=- 77 2 IN IP4 {origin}\r\n"),
        );
        browser.take_sap(told(&withdrawal), 2, &mut events);
        assert!(
            matches!(events.as_slice(), [StreamEvent::Lost { key: lost, .. }] if *lost == key),
            "{events:?}"
        );
    }

    #[test]
    fn a_ravenna_session_is_found_and_lost_under_its_listed_name_and_device() {
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_ravenna(
            RavennaEvent::Added(session("Studio Mix", "Channel One")),
            &mut events,
        );
        browser.take_ravenna(
            RavennaEvent::Removed {
                name: "Studio Mix".to_string(),
                address: Ipv4Addr::new(192, 0, 2, 9),
            },
            &mut events,
        );
        let key = SessionKey::Ravenna {
            session: "Studio Mix".to_string(),
            address: Ipv4Addr::new(192, 0, 2, 9),
        };
        assert!(
            matches!(events.as_slice(), [
                StreamEvent::Found { stream, key: found, .. },
                StreamEvent::Lost { key: lost, .. },
            ] if stream.name == "Channel One" && *found == key && *lost == key),
            "{events:?}"
        );
        assert_eq!(events[0].key(), &key);
        assert_eq!(key.to_string(), "ravenna 192.0.2.9 Studio Mix");
    }

    #[test]
    fn events_made_from_a_directory_are_those_the_browser_makes() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let mut directory = Directory::new();
        let added = directory
            .handle_packet(&announce("Stage", origin), 0)
            .expect("added");
        let mut from_browser = Vec::new();
        browser().take_sap(told(&announce("Stage", origin)), 0, &mut from_browser);
        assert_eq!(
            format!("{:?}", StreamEvent::from_sap(added)),
            format!("{from_browser:?}")
        );
        assert_eq!(
            SessionKey::Sap {
                origin: IpAddr::V4(origin),
                session_id: 77
            }
            .to_string(),
            "sap 192.0.2.5 77"
        );
    }

    #[test]
    fn losing_one_of_two_sessions_with_one_name_says_which() {
        let (first, second) = (Ipv4Addr::new(192, 0, 2, 5), Ipv4Addr::new(192, 0, 2, 6));
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_sap(told(&announce("Stage", first)), 0, &mut events);
        browser.take_sap(told(&announce("Stage", second)), 0, &mut events);
        assert_eq!(browser.sap_sessions(), 2);
        events.clear();
        let text = sdp("Stage", second);
        let withdrawal = sap::write(
            true,
            sap::id_hash(&text),
            second,
            &format!("o=- 77 1 IN IP4 {second}\r\n"),
        );
        browser.take_sap(told(&withdrawal), 1, &mut events);
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Lost { name, from, via: Via::Sap, .. }]
                if name == "Stage" && *from == IpAddr::V4(second)
        ));
        assert_eq!(browser.find("stage").unwrap().origin, first);
    }

    #[test]
    fn a_ravenna_session_is_found_by_its_own_name_or_its_streams() {
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_ravenna(
            RavennaEvent::Added(session("Studio Mix", "Channel One")),
            &mut events,
        );
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Found { from, via: Via::Ravenna { session }, .. }]
                if *from == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)) && session == "Studio Mix"
        ));
        assert_eq!(browser.find("studio").unwrap().name, "Channel One");
        assert_eq!(browser.find("CHANNEL").unwrap().name, "Channel One");
        assert!(browser.find("absent").is_none());
        assert_eq!(browser.heard(), ["Studio Mix"]);
        assert_eq!(browser.ravenna_unavailable(), Some("no multicast"));
    }

    #[test]
    fn a_stream_found_says_where_its_description_can_be_read_again() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_sap(told(&announce("Stage", origin)), 0, &mut events);
        browser.take_ravenna(
            RavennaEvent::Added(session("Studio Mix", "Channel One")),
            &mut events,
        );
        let (stream, source) = browser.find_described("stage").unwrap();
        assert_eq!(stream.name, "Stage");
        assert_eq!(
            source,
            DescriptionSource::Sap {
                origin: IpAddr::V4(origin),
                session_id: 77
            }
        );
        let (stream, source) = browser.find_described("channel").unwrap();
        assert_eq!(stream.name, "Channel One");
        assert_eq!(
            source,
            DescriptionSource::Rtsp {
                url: "rtsp://192.0.2.9:554/by-name/Studio%20Mix".to_string()
            }
        );
        assert_eq!(browser.find("channel"), Some(stream));
        assert!(browser.find_described("absent").is_none());
    }

    #[test]
    fn two_devices_listing_one_name_are_both_held() {
        let mut browser = browser();
        let mut events = Vec::new();
        let mut other = session("Mix", "Mix");
        other.address = Ipv4Addr::new(192, 0, 2, 10);
        browser.take_ravenna(RavennaEvent::Added(session("Mix", "Mix")), &mut events);
        browser.take_ravenna(RavennaEvent::Added(other), &mut events);
        assert_eq!(browser.heard(), ["Mix", "Mix"]);
        // The same device listing the name again replaces its own.
        browser.take_ravenna(RavennaEvent::Added(session("Mix", "Mix")), &mut events);
        assert_eq!(browser.heard(), ["Mix", "Mix"]);
    }

    #[test]
    fn one_of_two_devices_withdrawing_a_name_leaves_the_other_held() {
        let mut browser = browser();
        let mut events = Vec::new();
        let (first, second) = (Ipv4Addr::new(192, 0, 2, 9), Ipv4Addr::new(192, 0, 2, 10));
        let mut other = session("Mix", "Mix");
        other.address = second;
        browser.take_ravenna(RavennaEvent::Added(session("Mix", "Mix")), &mut events);
        browser.take_ravenna(RavennaEvent::Added(other), &mut events);
        events.clear();
        browser.take_ravenna(
            RavennaEvent::Removed {
                name: "Mix".to_string(),
                address: second,
            },
            &mut events,
        );
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Lost { name, from, via: Via::Ravenna { .. }, .. }]
                if name == "Mix" && *from == IpAddr::V4(second)
        ));
        assert_eq!(browser.heard(), ["Mix"]);
        assert_eq!(browser.sessions[0].address, first);
    }

    #[test]
    fn a_ravenna_session_is_forgotten_when_removed() {
        let mut browser = browser();
        let mut events = Vec::new();
        browser.take_ravenna(RavennaEvent::Added(session("Mix", "Mix")), &mut events);
        browser.take_ravenna(RavennaEvent::Added(session("Mix", "Mix")), &mut events);
        assert_eq!(browser.heard(), ["Mix"]);
        events.clear();
        browser.take_ravenna(
            RavennaEvent::Removed {
                name: "Mix".to_string(),
                address: Ipv4Addr::new(192, 0, 2, 9),
            },
            &mut events,
        );
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Lost { name, from, via: Via::Ravenna { session }, .. }]
                if name == "Mix" && session == "Mix" && *from == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9))
        ));
        assert!(browser.heard().is_empty());
        assert!(browser.find("mix").is_none());
    }
}
