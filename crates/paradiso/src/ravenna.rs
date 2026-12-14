// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Finds the streams RAVENNA devices offer.
//!
//! RAVENNA devices do not have to announce streams over SAP. They list
//! each session with DNS-SD, as an RTSP service that carries the
//! "ravenna_session" sub-type, and hand out its description over RTSP at
//! `/by-name/<session name>` (RAVENNA Operating Principles, 3.5).
//!
//! [`Browser`] is the DNS-SD side as a state machine with no I/O: pass in
//! what arrives and send what it asks for. [`describe`] fetches one
//! description. [`RavennaBrowser`] runs both on a thread and reports the
//! streams found: over multicast DNS on `paradiso_dns`'s driver
//! ([`paradiso_dns::driver::Mdns`]) and its DNS-SD browser, through a DNS
//! server with [`Browser`].
//!
//! None of this needs multicast. On a small network the questions go to
//! the multicast DNS group and every device answers for itself. On a
//! network that keeps multicast down, the same records are held by an
//! ordinary DNS server (RFC 6763 calls this wide-area DNS-SD) and the
//! questions go to it alone: see [`Browser::in_domain`] and
//! [`RavennaBrowser::start_with_server`]. And a session whose address is
//! already known needs no browsing at all: see [`describe_url`].

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use paradiso_dns::browser::BrowseEvent as DnsSdEvent;
use paradiso_dns::driver::{self, InterfaceChoice, Mdns, MdnsConfig};
use paradiso_dns::sd::{IfIndex, ServiceType};
use paradiso_proto::dns::{self, Message, Name, RecordData};
use paradiso_proto::rtsp;
use paradiso_proto::sdp::{LeftOut, Sdp, StreamInfo};

use crate::net::{self, local_now_ns};

const SECOND_NS: i64 = 1_000_000_000;
/// The browse question is asked again at doubling intervals up to this,
/// which also keeps what has been found from expiring.
const BROWSE_MAX_NS: i64 = 60 * SECOND_NS;
/// Questions about one session start this far apart and double up to
/// [`RESOLVE_MAX_NS`].
const RESOLVE_FIRST_NS: i64 = SECOND_NS / 2;
const RESOLVE_MAX_NS: i64 = 60 * SECOND_NS;
/// A DNS server is asked for the list again at least this often, since
/// it does not say when a session goes.
const SERVER_BROWSE_MAX_NS: i64 = 30 * SECOND_NS;
/// The largest answer accepted from a DNS server over UDP.
const UDP_PAYLOAD: u16 = 4096;
/// The most sessions a [`Browser`] holds, as many as the SAP directory
/// ([`crate::discovery::MAX_SESSIONS`]). A new one beyond it is left out
/// and counted ([`Browser::dropped`]); those held still refresh.
pub const MAX_ENTRIES: usize = 1024;
/// The most host addresses a [`Browser`] holds. Only the address of a host
/// a session held is at is taken, and a host is forgotten with the last
/// session at it, so there are never more hosts than sessions; this is a
/// second fence.
pub const MAX_HOSTS: usize = 1024;

/// A session a device lists, and where its description can be fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundSession {
    pub name: String,
    /// The RTSP server's address and port.
    pub address: Ipv4Addr,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowseEvent {
    /// A session, once it is known where to reach it; again if that changes.
    Found(FoundSession),
    /// A session that was found has been withdrawn or has expired: the
    /// one of this name that was reported at this address (two devices
    /// may list one name).
    Lost { name: String, address: Ipv4Addr },
}

struct Entry {
    instance: Name,
    /// Who announced it. Two devices may list one name, and each is held
    /// apart; behind a DNS server every entry has the server's address.
    source: Ipv4Addr,
    expires_ns: i64,
    /// The host and port from the service record.
    target: Option<(Name, u16)>,
    /// What was last reported as found.
    reported: Option<(Ipv4Addr, u16)>,
    next_ask_ns: i64,
    ask_interval_ns: i64,
}

impl Entry {
    fn name(&self) -> String {
        self.instance.0[0].clone()
    }

    /// Whether its service record names `host`.
    fn is_at(&self, host: &Name) -> bool {
        self.target
            .as_ref()
            .is_some_and(|(target, _)| target == host)
    }
}

/// Browses for RAVENNA sessions, over multicast DNS or through a DNS
/// server.
pub struct Browser {
    /// Questions go to a DNS server rather than to the multicast group.
    server: bool,
    next_id: u16,
    /// The ids of the latest questions that asked a DNS server for the
    /// list of sessions.
    list_ids: Vec<u16>,
    sessions: Name,
    rtsp: Name,
    entries: Vec<Entry>,
    hosts: Vec<(Name, Ipv4Addr)>,
    next_browse_ns: i64,
    browse_interval_ns: i64,
    /// Sessions and addresses left out because [`MAX_ENTRIES`] or
    /// [`MAX_HOSTS`] were held.
    dropped: u64,
}

impl Default for Browser {
    fn default() -> Self {
        Self::new()
    }
}

impl Browser {
    /// Browses the local network: questions go to the multicast DNS group.
    pub fn new() -> Self {
        Self::for_service(
            Name::new("_ravenna_session._sub._rtsp._tcp.local"),
            Name::new("_rtsp._tcp.local"),
            false,
        )
    }

    /// Browses `domain` (such as "audio.example.com") by asking a DNS
    /// server that holds its records. Nothing is sent to a multicast
    /// group. The server does not announce changes, so the list is asked
    /// for again every so often, and a session missing from the answer is
    /// taken to have gone.
    pub fn in_domain(domain: &str) -> Self {
        let within = |service: &str| {
            let mut name = Name::new(service);
            name.0.extend(Name::new(domain).0);
            name
        };
        Self::for_service(
            within("_ravenna_session._sub._rtsp._tcp"),
            within("_rtsp._tcp"),
            true,
        )
    }

    fn for_service(sessions: Name, rtsp: Name, server: bool) -> Self {
        Browser {
            server,
            next_id: 0,
            list_ids: Vec::new(),
            sessions,
            rtsp,
            entries: Vec::new(),
            hosts: Vec::new(),
            next_browse_ns: i64::MIN,
            browse_interval_ns: SECOND_NS,
            dropped: 0,
        }
    }

    /// Sessions and host addresses left out because [`MAX_ENTRIES`] or
    /// [`MAX_HOSTS`] were held.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Sessions held.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no session is held.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The questions due now, each a message to send: to the multicast
    /// DNS group, or to the DNS server. Call a few times a second.
    pub fn poll(&mut self, now_ns: i64) -> Vec<Vec<u8>> {
        let mut questions: Vec<(&Name, u16)> = Vec::new();
        if now_ns >= self.next_browse_ns {
            self.next_browse_ns = now_ns + self.browse_interval_ns;
            let longest = if self.server {
                SERVER_BROWSE_MAX_NS
            } else {
                BROWSE_MAX_NS
            };
            self.browse_interval_ns = (self.browse_interval_ns * 2).min(longest);
            questions.push((&self.sessions, dns::TYPE_PTR));
        }
        // A responder usually sends everything with its first answer.
        // What it left out is asked for here.
        for entry in &mut self.entries {
            let known = entry
                .target
                .as_ref()
                .map(|(host, _)| self.hosts.iter().any(|(name, _)| name == host));
            if known == Some(true) || now_ns < entry.next_ask_ns {
                continue;
            }
            entry.next_ask_ns = now_ns + entry.ask_interval_ns;
            entry.ask_interval_ns = (entry.ask_interval_ns * 2).min(RESOLVE_MAX_NS);
            match &entry.target {
                None => questions.push((&entry.instance, dns::TYPE_SRV)),
                Some((host, _)) => questions.push((host, dns::TYPE_A)),
            }
        }
        if !self.server {
            return questions
                .chunks(8)
                .filter_map(|group| Message::query(group).write())
                .collect();
        }
        // A DNS server answers one question a message, will look the
        // answer up elsewhere if asked to, and keeps to 512 bytes unless
        // told more is welcome.
        let mut messages = Vec::new();
        for question in questions {
            self.next_id = self.next_id.wrapping_add(1);
            if *question.0 == self.sessions {
                self.list_ids.push(self.next_id);
                if self.list_ids.len() > 4 {
                    self.list_ids.remove(0);
                }
            }
            let message = Message {
                id: self.next_id,
                recursion_desired: true,
                udp_payload_size: Some(UDP_PAYLOAD),
                ..Message::query(&[question])
            };
            messages.extend(message.write());
        }
        messages
    }

    /// Feeds one message heard on the multicast DNS group, or received
    /// from the DNS server, sent from `source`.
    pub fn handle_packet(&mut self, buf: &[u8], source: Ipv4Addr, now_ns: i64) -> Vec<BrowseEvent> {
        match Message::parse_counting_skipped(buf) {
            Ok((message, skipped)) => self.handle(&message, skipped == 0, source, now_ns),
            Err(_) => Vec::new(),
        }
    }

    /// As [`Browser::handle_packet`], for a message already read. An answer
    /// a DNS server cut short ([`Message::truncated`]) is best left out and
    /// asked for again over TCP.
    ///
    /// The message is taken to be all its sender said. One read with
    /// records left out ([`Message::parse_counting_skipped`]) is better
    /// given to [`Browser::handle_packet`] as bytes, which knows.
    pub fn handle_message(
        &mut self,
        message: &Message,
        source: Ipv4Addr,
        now_ns: i64,
    ) -> Vec<BrowseEvent> {
        self.handle(message, true, source, now_ns)
    }

    /// `whole`: no record of the message was left out unread, so a list
    /// in it is the whole list.
    fn handle(
        &mut self,
        message: &Message,
        whole: bool,
        source: Ipv4Addr,
        now_ns: i64,
    ) -> Vec<BrowseEvent> {
        let mut events = Vec::new();
        if !message.response {
            return events;
        }

        // A message may give a session's records in any order, so take
        // the list of sessions first, then where each is, then addresses.
        for record in &message.records {
            let RecordData::Ptr(instance) = &record.data else {
                continue;
            };
            if record.name != self.sessions || !instance.is_instance_of(&self.rtsp) {
                continue;
            }
            if record.ttl == 0 {
                self.remove(instance, Some(source), &mut events);
                continue;
            }
            let expires_ns = now_ns.saturating_add(record.ttl as i64 * SECOND_NS);
            let full = self.entries.len() >= MAX_ENTRIES;
            match self
                .entries
                .iter_mut()
                .find(|e| e.instance == *instance && e.source == source)
            {
                Some(entry) => entry.expires_ns = expires_ns,
                None if full => self.dropped += 1,
                None => self.entries.push(Entry {
                    instance: instance.clone(),
                    source,
                    expires_ns,
                    target: None,
                    reported: None,
                    // A device answering for itself usually sends the
                    // rest unasked; a DNS server has to be asked.
                    next_ask_ns: now_ns + if self.server { 0 } else { RESOLVE_FIRST_NS },
                    ask_interval_ns: RESOLVE_FIRST_NS,
                }),
            }
        }
        // A DNS server's answer to the browse question is the whole list.
        // It is known by the id of the question it answers. Not if it was
        // cut short, or a record of it could not be read (which may be
        // one of the list's): then it only adds.
        let is_list = self.list_ids.contains(&message.id);
        if self.server && is_list && !message.truncated && whole {
            let listed = |instance: &Name| {
                message
                    .records
                    .iter()
                    .any(|r| r.name == self.sessions && r.data == RecordData::Ptr(instance.clone()))
            };
            let gone: Vec<Name> = self
                .entries
                .iter()
                .filter(|entry| !listed(&entry.instance))
                .map(|entry| entry.instance.clone())
                .collect();
            for instance in gone {
                self.remove(&instance, None, &mut events);
            }
        }
        for record in &message.records {
            let RecordData::Srv { port, target, .. } = &record.data else {
                continue;
            };
            if record.ttl == 0 {
                self.remove(&record.name, Some(source), &mut events);
            } else {
                let by = |e: &Entry| e.instance == record.name;
                let index = (self.entries.iter())
                    .position(|e| by(e) && e.source == source)
                    .or_else(|| self.entries.iter().position(by));
                if let Some(index) = index {
                    self.entries[index].target = Some((target.clone(), *port));
                }
            }
        }
        for record in &message.records {
            let RecordData::A(address) = record.data else {
                continue;
            };
            if record.ttl == 0 {
                continue;
            }
            let wanted = self.entries.iter().any(|e| e.is_at(&record.name));
            let full = self.hosts.len() >= MAX_HOSTS;
            match self.hosts.iter_mut().find(|(name, _)| *name == record.name) {
                // A host with several addresses: the one it spoke from is
                // the one on this network.
                Some((_, held)) => {
                    if address == source {
                        *held = address;
                    }
                }
                // Only the address of a host a session is at is kept, so
                // the hosts are never more than the sessions.
                None if !wanted => {}
                None if full => self.dropped += 1,
                None => self.hosts.push((record.name.clone(), address)),
            }
        }

        // Only a session whose host or service record came in this
        // message can have moved, so only those are looked at: with many
        // sessions held, each message costs as many looks as it has
        // records, not sessions times hosts.
        let moved = |entry: &Entry| {
            message.records.iter().any(|r| match &r.data {
                RecordData::Srv { .. } => r.name == entry.instance,
                RecordData::A(_) => entry.is_at(&r.name),
                _ => false,
            })
        };
        for entry in &mut self.entries {
            if !moved(entry) {
                continue;
            }
            let Some((host, port)) = &entry.target else {
                continue;
            };
            let Some((_, address)) = self.hosts.iter().find(|(name, _)| name == host) else {
                continue;
            };
            if entry.reported != Some((*address, *port)) {
                // Moved to another address: the old one is gone.
                if let Some((old, _)) = entry.reported.filter(|(old, _)| old != address) {
                    events.push(BrowseEvent::Lost {
                        name: entry.name(),
                        address: old,
                    });
                }
                entry.reported = Some((*address, *port));
                events.push(BrowseEvent::Found(FoundSession {
                    name: entry.name(),
                    address: *address,
                    port: *port,
                }));
            }
        }
        events
    }

    /// Drops sessions whose records have run out without being renewed.
    /// With a DNS server this does nothing: a record's lifetime there says
    /// how long to trust the answer, not how long the session lasts, and
    /// the list is asked for again anyway.
    pub fn expire(&mut self, now_ns: i64) -> Vec<BrowseEvent> {
        let mut events = Vec::new();
        if self.server {
            return events;
        }
        let gone: Vec<(Name, Ipv4Addr)> = self
            .entries
            .iter()
            .filter(|entry| entry.expires_ns <= now_ns)
            .map(|entry| (entry.instance.clone(), entry.source))
            .collect();
        for (instance, source) in gone {
            self.remove(&instance, Some(source), &mut events);
        }
        events
    }

    /// Forgets the entries of this instance announced by `source`, or by
    /// anyone if that is `None`.
    fn remove(&mut self, instance: &Name, source: Option<Ipv4Addr>, events: &mut Vec<BrowseEvent>) {
        let mut index = 0;
        while index < self.entries.len() {
            let entry = &self.entries[index];
            if entry.instance != *instance || source.is_some_and(|s| s != entry.source) {
                index += 1;
                continue;
            }
            let entry = self.entries.remove(index);
            if let Some((host, _)) = &entry.target {
                if !self.entries.iter().any(|e| e.is_at(host)) {
                    self.hosts.retain(|(name, _)| name != host);
                }
            }
            if let Some((address, _)) = entry.reported {
                events.push(BrowseEvent::Lost {
                    name: entry.name(),
                    address,
                });
            }
        }
    }
}

/// The largest description accepted.
const MAX_RESPONSE: usize = 64 * 1024;

/// Fetches the description (SDP) of the session called `name` from the
/// RTSP server at `address:port`.
pub fn describe(address: Ipv4Addr, port: u16, name: &str, timeout: Duration) -> io::Result<String> {
    describe_url(
        &rtsp::session_url(&address.to_string(), port, name),
        timeout,
    )
}

/// The addresses `lookup` gives, if it gives them within `timeout`. A name
/// is looked up on a thread of its own, since the system's lookup takes no
/// time limit: one that takes too long is left to finish there, and its
/// answer dropped. An address written as one is taken at once.
fn resolve_within<L>(
    timeout: Duration,
    lookup: impl FnOnce() -> io::Result<L> + Send + 'static,
) -> io::Result<Vec<SocketAddr>>
where
    L: Iterator<Item = SocketAddr>,
{
    let (answer, answered) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("rtsp-lookup".into())
        .spawn(move || {
            let _ = answer.send(lookup().map(Iterator::collect::<Vec<_>>));
        })?;
    match answered.recv_timeout(timeout) {
        Ok(addresses) => addresses,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "looking up the RTSP server's name took too long",
        )),
    }
}

/// The port an RTSP URL means when it names none.
const RTSP_PORT: u16 = 554;

/// Fetches the description (SDP) of the session at an RTSP URL, such as
/// `rtsp://192.0.2.20/by-name/Stage%20Left` or `rtsp://desk:8554/by-id/1`.
/// This is all it takes to receive from a device whose address is known:
/// one TCP connection to that device, and nothing sent to anyone else.
///
/// `timeout` bounds the whole exchange, looking up the host's name
/// included: connecting, sending and reading the answer together, not each
/// read.
pub fn describe_url(url: &str, timeout: Duration) -> io::Result<String> {
    let deadline = std::time::Instant::now() + timeout;
    let left = || {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the RTSP server took too long"))
    };
    let bad_url = || io::Error::new(io::ErrorKind::InvalidInput, "not an rtsp:// URL");
    let scheme = url.get(..7).filter(|s| s.eq_ignore_ascii_case("rtsp://"));
    let rest = &url[scheme.ok_or_else(bad_url)?.len()..];
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().map_err(|_| bad_url())?),
        None => (authority, RTSP_PORT),
    };
    if host.is_empty() {
        return Err(bad_url());
    }
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "the host has no IPv4 address");
    let mut connected = None;
    let addresses = match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => vec![SocketAddr::from((ip, port))],
        Err(_) => {
            let host_port = (host.to_string(), port);
            resolve_within(left()?, move || host_port.to_socket_addrs())?
        }
    };
    for address in addresses.into_iter().filter(SocketAddr::is_ipv4) {
        match TcpStream::connect_timeout(&address, left()?) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(error) => last_error = error,
        }
    }
    let Some(mut stream) = connected else {
        return Err(last_error);
    };
    stream.set_write_timeout(Some(left()?))?;
    stream.write_all(rtsp::describe_request(url, 1).as_bytes())?;

    let mut received = Vec::new();
    let mut chunk = [0u8; 2048];
    let response = loop {
        match rtsp::Response::parse(&received) {
            Ok(Some((response, _))) => break response,
            Ok(None) => {}
            Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
        }
        stream.set_read_timeout(Some(left()?))?;
        let count = match stream.read(&mut chunk) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if count == 0 || received.len() + count > MAX_RESPONSE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the RTSP server's answer was cut short or too long",
            ));
        }
        received.extend_from_slice(&chunk[..count]);
    };
    if response.status != 200 {
        return Err(io::Error::other(format!(
            "the RTSP server answered {} {}",
            response.status,
            paradiso_proto::text::shown(&response.reason)
        )));
    }
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

/// Asks a DNS server a question over TCP, which carries answers too long
/// for UDP. `query` and the result are whole DNS messages.
pub fn ask_over_tcp(server: SocketAddrV4, query: &[u8], timeout: Duration) -> io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(&server.into(), timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    // Over TCP each message follows its length.
    let mut framed = (query.len() as u16).to_be_bytes().to_vec();
    framed.extend_from_slice(query);
    stream.write_all(&framed)?;
    let mut length = [0u8; 2];
    stream.read_exact(&mut length)?;
    let mut answer = vec![0u8; u16::from_be_bytes(length) as usize];
    stream.read_exact(&mut answer)?;
    Ok(answer)
}

/// A session found on the network, with its description.
#[derive(Debug, Clone)]
pub struct RavennaSession {
    /// The name the device lists the session under.
    pub name: String,
    /// The device's RTSP server.
    pub address: Ipv4Addr,
    pub port: u16,
    pub sdp: String,
    pub streams: Vec<StreamInfo>,
    /// Its streams over a limit ([`Sdp::left_out`]): not offered, but said.
    pub left_out: Vec<LeftOut>,
}

#[derive(Debug, Clone)]
pub enum RavennaEvent {
    Added(RavennaSession),
    /// The session of this name, listed by the device at this address, is
    /// no longer offered.
    Removed {
        name: String,
        address: Ipv4Addr,
    },
}

/// How long one attempt to fetch a description may take.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Attempts before a session whose description cannot be fetched is left
/// until it is next announced.
const DESCRIBE_TRIES: u32 = 5;

/// Questions remembered in case their answers come back cut short.
const SENT_KEPT: usize = 64;
/// How long a DNS server is given to answer over TCP.
const TCP_TIMEOUT: Duration = Duration::from_secs(2);

/// Browses for RAVENNA sessions on a background thread and fetches the
/// description of each. Stops when dropped.
pub struct RavennaBrowser {
    events: mpsc::Receiver<RavennaEvent>,
    stop: Arc<AtomicBool>,
}

/// How long the multicast DNS thread waits for an event before it looks
/// at descriptions due and at whether it is to stop.
const EVENT_WAIT: Duration = Duration::from_millis(50);

impl RavennaBrowser {
    /// Browses the local network on `interface`, with multicast DNS: a
    /// [`paradiso_dns::driver::Mdns`] of its own on that interface only,
    /// sharing port 5353 with the system's own multicast DNS service.
    /// Fails if no interface holds the address, or if the port cannot be
    /// shared.
    pub fn start(interface: Ipv4Addr) -> io::Result<Self> {
        let on = addresses_of(interface)?;
        let mut config = MdnsConfig::default();
        config.interfaces = InterfaceChoice::Addresses(vec![interface]);
        Self::run_mdns(Mdns::start(config)?, on)
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: browses as [`RavennaBrowser::start`] does, on a driver
    /// made by [`paradiso_dns::driver::Mdns::start_for_test`]: loopback
    /// only, on the group and port in `network`, nothing transmitted.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn start_for_test(network: paradiso_dns::driver::TestNetwork) -> io::Result<Self> {
        let on = addresses_of(Ipv4Addr::LOCALHOST)?;
        Self::run_mdns(Mdns::start_for_test(MdnsConfig::default(), network)?, on)
    }

    /// Browses `domain` by asking the DNS `server` that holds its records.
    /// Nothing is sent to a multicast group: every question goes to the
    /// server, and every description is fetched from its device.
    pub fn start_with_server(server: SocketAddrV4, domain: &str) -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
        Self::run(socket, server, Browser::in_domain(domain))
    }

    /// Reports what `mdns`'s DNS-SD browser finds of RAVENNA sessions,
    /// on the interface whose addresses and netmasks are `on`.
    fn run_mdns(mdns: Mdns, on: Vec<(Ipv4Addr, Ipv4Addr)>) -> io::Result<Self> {
        let browse = mdns.browse(vec![ravenna_sessions()])?;
        let (sender, events) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();

        std::thread::Builder::new()
            .name("ravenna-browse".into())
            .spawn(move || {
                let mut sessions = Sessions::new(sender);
                let mut reported = HashMap::new();
                while !stopped.load(Ordering::Relaxed) {
                    if let Some(event) = browse.recv_timeout(EVENT_WAIT) {
                        let now = local_now_ns();
                        for (event, candidates) in session_events(event, &on, &mut reported) {
                            sessions.take(event, candidates, now);
                        }
                    }
                    sessions.describe_due(local_now_ns());
                }
                // The driver stops (and its thread is joined) here, with
                // the last handle.
                drop(browse);
                drop(mdns);
            })?;
        Ok(RavennaBrowser { events, stop })
    }

    /// Sends the browser's questions to `to` and feeds it what comes back.
    fn run(socket: UdpSocket, to: SocketAddrV4, mut browser: Browser) -> io::Result<Self> {
        let (sender, events) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();

        std::thread::Builder::new()
            .name("ravenna-browse".into())
            .spawn(move || {
                let mut sessions = Sessions::new(sender);
                let mut sent: Vec<Vec<u8>> = Vec::new();
                let mut buf = [0u8; 9000];

                while !stopped.load(Ordering::Relaxed) {
                    let now = local_now_ns();
                    for question in browser.poll(now) {
                        let _ = socket.send_to(&question, to);
                        // Kept in case the answer has to be asked for again.
                        sent.push(question);
                        if sent.len() > SENT_KEPT {
                            sent.remove(0);
                        }
                    }
                    let mut events = match socket.recv_from(&mut buf) {
                        // A DNS server's answers come from the server.
                        Ok((_, SocketAddr::V4(from))) if browser.server && from != to => Vec::new(),
                        Ok((length, SocketAddr::V4(from))) => {
                            match Message::parse_counting_skipped(&buf[..length]) {
                                Ok((message, _)) if message.truncated && browser.server => {
                                    // Too long for UDP: the same question
                                    // again, over TCP. A cut-short answer
                                    // need not repeat the question, so the
                                    // one that was sent is found by its id.
                                    sent.iter()
                                        .find(|query| query[..2] == message.id.to_be_bytes())
                                        .and_then(|query| ask_over_tcp(to, query, TCP_TIMEOUT).ok())
                                        .map(|answer| {
                                            browser.handle_packet(&answer, *from.ip(), now)
                                        })
                                        .unwrap_or_default()
                                }
                                Ok((message, skipped)) => {
                                    browser.handle(&message, skipped == 0, *from.ip(), now)
                                }
                                Err(_) => Vec::new(),
                            }
                        }
                        Ok(_) => Vec::new(),
                        Err(error) if net::is_timeout(&error) || net::is_interrupted(&error) => {
                            Vec::new()
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                            Vec::new()
                        }
                    };
                    events.extend(browser.expire(now));
                    for event in events {
                        sessions.take(event, Vec::new(), now);
                    }
                    sessions.describe_due(now);
                }
            })?;
        Ok(RavennaBrowser { events, stop })
    }

    /// The next thing that happened, if anything has. Never waits.
    pub fn next_event(&self) -> Option<RavennaEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for RavennaBrowser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The DNS-SD type RAVENNA sessions are listed under: `_rtsp._tcp`
/// narrowed to the `_ravenna_session` subtype, in `local`.
fn ravenna_sessions() -> ServiceType {
    ServiceType::new("_rtsp._tcp", "local")
        .and_then(|t| t.with_subtype("_ravenna_session"))
        .expect("a valid service type")
}

/// The addresses and netmasks of the interface that holds `address`.
fn addresses_of(address: Ipv4Addr) -> io::Result<Vec<(Ipv4Addr, Ipv4Addr)>> {
    driver::list_interfaces()?
        .into_iter()
        .find(|i| i.ipv4().contains(&address))
        .map(|i| i.addresses)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("no interface has the address {address}"),
            )
        })
}

/// The addresses a host's description is tried at, in order: those on a
/// subnet of the interface browsed (`on`, addresses and netmasks) first,
/// then the others, link-local (169.254/16) ones last unless the
/// interface is itself link-local; within each, as listed. The browser
/// lists a host's addresses in ascending order, so without this a device
/// with a link-local address beside its routable one would be tried at
/// the link-local one first. (The browser's events do not carry the
/// address an answer came from, which the old browser used.)
fn candidates(addresses: &[IpAddr], on: &[(Ipv4Addr, Ipv4Addr)]) -> Vec<Ipv4Addr> {
    let on_subnet = |a: Ipv4Addr| {
        on.iter().any(|(mine, mask)| {
            let mask = u32::from(*mask);
            mask != 0 && u32::from(*mine) & mask == u32::from(a) & mask
        })
    };
    let link_local_here = on.iter().any(|(mine, _)| mine.is_link_local());
    let mut found: Vec<Ipv4Addr> = addresses
        .iter()
        .filter_map(|a| match a {
            IpAddr::V4(v4) => Some(*v4),
            IpAddr::V6(_) => None,
        })
        .collect();
    found.sort_by_key(|a| {
        if on_subnet(*a) {
            0
        } else if a.is_link_local() && !link_local_here {
            2
        } else {
            1
        }
    });
    found
}

/// What was last reported found of each instance, per interface: its
/// address and port.
type Reported = HashMap<(IfIndex, paradiso_dns::Name), (Ipv4Addr, u16)>;

/// A DNS-SD browser's event as the sessions found and lost that
/// [`Browser`] reports, each found one with the addresses to try its
/// description at ([`candidates`]): a session is found at the first of
/// them, found again when its port changes, and lost at its old address
/// (and found at the new) when that changes.
fn session_events(
    event: DnsSdEvent,
    on: &[(Ipv4Addr, Ipv4Addr)],
    reported: &mut Reported,
) -> Vec<(BrowseEvent, Vec<Ipv4Addr>)> {
    match event {
        DnsSdEvent::Found(info) | DnsSdEvent::Updated(info) => {
            let tries = candidates(&info.addresses, on);
            let Some(&address) = tries.first() else {
                return Vec::new();
            };
            let now = (address, info.port);
            let found = BrowseEvent::Found(FoundSession {
                name: info.instance.clone(),
                address,
                port: info.port,
            });
            match reported.insert((info.interface, info.name), now) {
                Some(before) if before == now => Vec::new(),
                Some((old, _)) if old != address => vec![
                    (
                        BrowseEvent::Lost {
                            name: info.instance,
                            address: old,
                        },
                        Vec::new(),
                    ),
                    (found, tries),
                ],
                _ => vec![(found, tries)],
            }
        }
        DnsSdEvent::Lost {
            name,
            instance,
            interface,
            ..
        } => reported
            .remove(&(interface, name))
            .map(|(address, _)| {
                (
                    BrowseEvent::Lost {
                        name: instance,
                        address,
                    },
                    Vec::new(),
                )
            })
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// Fetches a description: the SDP and its streams, or `None`.
type Describe = Box<dyn FnMut(Ipv4Addr, u16, &str) -> Option<(String, Vec<StreamInfo>)> + Send>;

/// A session waiting for its description.
struct Pending {
    /// As found: its address is the one it is known and lost by.
    session: FoundSession,
    /// The addresses to try, in order (the found one alone if empty).
    candidates: Vec<Ipv4Addr>,
    due: i64,
    tries: u32,
}

/// The sessions found, whose descriptions are fetched and reported.
struct Sessions {
    sender: mpsc::Sender<RavennaEvent>,
    describe: Describe,
    pending: Vec<Pending>,
    /// Reported added: name, the address found at, the address
    /// described at (the one reported).
    announced: Vec<(String, Ipv4Addr, Ipv4Addr)>,
}

impl Sessions {
    fn new(sender: mpsc::Sender<RavennaEvent>) -> Self {
        Self::with_describe(
            sender,
            Box::new(|address, port, name| {
                let sdp = describe(address, port, name, DESCRIBE_TIMEOUT).ok()?;
                let parsed = Sdp::parse(&sdp).ok()?;
                let streams = parsed.streams();
                // One whose streams are all over a limit is still reported,
                // so that it is said.
                (!streams.is_empty() || !parsed.left_out().is_empty()).then_some((sdp, streams))
            }),
        )
    }

    fn with_describe(sender: mpsc::Sender<RavennaEvent>, describe: Describe) -> Self {
        Sessions {
            sender,
            describe,
            pending: Vec::new(),
            announced: Vec::new(),
        }
    }

    /// `candidates`: for a found session, the addresses to try its
    /// description at, in order; empty for its found address alone.
    fn take(&mut self, event: BrowseEvent, candidates: Vec<Ipv4Addr>, now: i64) {
        match event {
            BrowseEvent::Found(session) => {
                self.pending.retain(|p| {
                    !(p.session.name == session.name && p.session.address == session.address)
                });
                self.pending.push(Pending {
                    session,
                    candidates,
                    due: now,
                    tries: 0,
                });
            }
            BrowseEvent::Lost { name, address } => {
                self.pending
                    .retain(|p| !(p.session.name == name && p.session.address == address));
                if let Some(index) = self
                    .announced
                    .iter()
                    .position(|(n, found, _)| *n == name && *found == address)
                {
                    let (name, _, described) = self.announced.remove(index);
                    let _ = self.sender.send(RavennaEvent::Removed {
                        name,
                        address: described,
                    });
                }
            }
        }
    }

    /// Fetches one description that is due, if any, trying each of its
    /// addresses in turn before it waits for another try.
    fn describe_due(&mut self, now: i64) {
        let Some(index) = self.pending.iter().position(|p| p.due <= now) else {
            return;
        };
        let pending = self.pending.remove(index);
        let session = &pending.session;
        let tries = if pending.candidates.is_empty() {
            vec![session.address]
        } else {
            pending.candidates.clone()
        };
        let fetched = tries.iter().find_map(|&address| {
            (self.describe)(address, session.port, &session.name)
                .map(|(sdp, streams)| (address, sdp, streams))
        });
        match fetched {
            Some((described, sdp, streams)) => {
                let session = pending.session;
                self.announced
                    .retain(|(n, found, _)| !(*n == session.name && *found == session.address));
                self.announced
                    .push((session.name.clone(), session.address, described));
                let left_out = Sdp::parse(&sdp).map_or_else(|_| Vec::new(), |s| s.left_out());
                let _ = self.sender.send(RavennaEvent::Added(RavennaSession {
                    name: session.name,
                    address: described,
                    port: session.port,
                    sdp,
                    streams,
                    left_out,
                }));
            }
            None if pending.tries + 1 < DESCRIBE_TRIES => {
                let wait = SECOND_NS << pending.tries;
                self.pending.push(Pending {
                    due: local_now_ns() + wait,
                    tries: pending.tries + 1,
                    ..pending
                });
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paradiso_proto::dns::Record;
    use std::net::TcpListener;

    const DEVICE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 20);

    fn record(name: &Name, ttl: u32, data: RecordData) -> Record {
        Record {
            name: name.clone(),
            ttl,
            cache_flush: false,
            data,
        }
    }

    fn response(records: Vec<Record>) -> Vec<u8> {
        Message {
            response: true,
            records,
            ..Message::default()
        }
        .write()
        .unwrap()
    }

    struct Device {
        sessions: Name,
        instance: Name,
        host: Name,
    }

    impl Device {
        fn new(session: &str) -> Self {
            Device {
                sessions: Name::new("_ravenna_session._sub._rtsp._tcp.local"),
                instance: Name::instance(session, &Name::new("_rtsp._tcp.local")),
                host: Name::new("desk.local"),
            }
        }
        fn pointer(&self, ttl: u32) -> Record {
            record(&self.sessions, ttl, RecordData::Ptr(self.instance.clone()))
        }
        fn service(&self, port: u16) -> Record {
            let target = self.host.clone();
            record(
                &self.instance,
                120,
                RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port,
                    target,
                },
            )
        }
        fn address(&self, address: Ipv4Addr) -> Record {
            record(&self.host, 120, RecordData::A(address))
        }
    }

    fn asked(messages: &[Vec<u8>]) -> Vec<(String, u16)> {
        messages
            .iter()
            .flat_map(|bytes| Message::parse(bytes).unwrap().questions)
            .map(|q| (q.name.to_string(), q.record_type))
            .collect()
    }

    fn lost(name: &str) -> BrowseEvent {
        BrowseEvent::Lost {
            name: name.into(),
            address: DEVICE,
        }
    }

    fn found(name: &str, port: u16) -> BrowseEvent {
        BrowseEvent::Found(FoundSession {
            name: name.into(),
            address: DEVICE,
            port,
        })
    }

    #[test]
    fn finds_a_session_announced_in_one_message() {
        let device = Device::new("Stage Left. Mix 1");
        let mut browser = Browser::new();
        assert_eq!(
            asked(&browser.poll(0)),
            [(
                "_ravenna_session._sub._rtsp._tcp.local".to_string(),
                dns::TYPE_PTR
            )]
        );
        // The service record comes before the pointer that makes sense of it.
        let all = response(vec![
            device.service(8554),
            device.address(DEVICE),
            device.pointer(4500),
        ]);
        assert_eq!(
            browser.handle_packet(&all, DEVICE, 1_000),
            [found("Stage Left. Mix 1", 8554)]
        );
        // Heard again, it is not news; nor is there anything left to ask.
        assert_eq!(browser.handle_packet(&all, DEVICE, 2_000), []);
        assert_eq!(asked(&browser.poll(SECOND_NS / 2 + 2_000)), []);
        // A new port is.
        let moved = response(vec![device.service(554)]);
        assert_eq!(
            browser.handle_packet(&moved, DEVICE, 3_000),
            [found("Stage Left. Mix 1", 554)]
        );
    }

    #[test]
    fn asks_for_what_a_device_leaves_out() {
        let device = Device::new("Mix");
        let mut browser = Browser::new();
        browser.poll(0);
        let pointer = response(vec![device.pointer(4500)]);
        assert_eq!(browser.handle_packet(&pointer, DEVICE, 0), []);
        // Not at once: the rest may be right behind.
        assert_eq!(asked(&browser.poll(SECOND_NS / 4)), []);
        assert_eq!(
            asked(&browser.poll(SECOND_NS / 2)),
            [("Mix._rtsp._tcp.local".to_string(), dns::TYPE_SRV)]
        );
        let service = response(vec![device.service(8554)]);
        assert_eq!(browser.handle_packet(&service, DEVICE, SECOND_NS), []);
        let next = browser.poll(SECOND_NS * 3 / 2);
        assert!(asked(&next).contains(&("desk.local".to_string(), dns::TYPE_A)));
        // The host has two addresses; the one it speaks from is used.
        let addresses = response(vec![
            device.address(Ipv4Addr::new(198, 51, 100, 9)),
            device.address(DEVICE),
        ]);
        assert_eq!(
            browser.handle_packet(&addresses, DEVICE, 2 * SECOND_NS),
            [found("Mix", 8554)]
        );
    }

    #[test]
    fn the_browse_question_repeats_ever_more_slowly() {
        let mut browser = Browser::new();
        let mut asked_at = Vec::new();
        for tenth in 0..2_000 {
            let now = tenth * SECOND_NS / 10;
            if !browser.poll(now).is_empty() {
                asked_at.push(now / SECOND_NS);
            }
        }
        assert_eq!(asked_at, [0, 1, 3, 7, 15, 31, 63, 123, 183]);
    }

    #[test]
    fn two_devices_announcing_one_name_are_both_reported() {
        let first = Device::new("Mix");
        let mut second = Device::new("Mix");
        second.host = Name::new("rack.local");
        let other = Ipv4Addr::new(192, 0, 2, 21);
        let mut browser = Browser::new();
        let all = |device: &Device, address| {
            response(vec![
                device.pointer(120),
                device.service(8554),
                device.address(address),
            ])
        };
        assert_eq!(
            browser.handle_packet(&all(&first, DEVICE), DEVICE, 0),
            [found("Mix", 8554)]
        );
        assert_eq!(
            browser.handle_packet(&all(&second, other), other, 0),
            [BrowseEvent::Found(FoundSession {
                name: "Mix".into(),
                address: other,
                port: 8554,
            })]
        );
        // One says goodbye; the event names it, and the other stays.
        assert_eq!(
            browser.handle_packet(&response(vec![second.pointer(0)]), other, SECOND_NS),
            [BrowseEvent::Lost {
                name: "Mix".into(),
                address: other
            }]
        );
        assert_eq!(browser.expire(SECOND_NS), []);
    }

    #[test]
    fn a_session_goes_when_withdrawn_or_when_it_expires() {
        let (one, two) = (Device::new("One"), Device::new("Two"));
        let mut browser = Browser::new();
        for device in [&one, &two] {
            let all = response(vec![
                device.pointer(120),
                device.service(8554),
                device.address(DEVICE),
            ]);
            assert_eq!(browser.handle_packet(&all, DEVICE, 0).len(), 1);
        }
        // "One" says goodbye.
        let goodbye = response(vec![one.pointer(0)]);
        assert_eq!(
            browser.handle_packet(&goodbye, DEVICE, SECOND_NS),
            [lost("One")]
        );
        // "Two" is renewed once, then falls silent.
        let renewal = response(vec![two.pointer(120)]);
        assert_eq!(browser.handle_packet(&renewal, DEVICE, 60 * SECOND_NS), []);
        assert_eq!(browser.expire(179 * SECOND_NS), []);
        assert_eq!(browser.expire(180 * SECOND_NS), [lost("Two")]);
        assert_eq!(browser.expire(181 * SECOND_NS), []);
    }

    #[test]
    fn a_flood_of_sessions_and_hosts_is_held_to_its_bounds() {
        let mut browser = Browser::new();
        let device = Device::new("Held");
        let held = response(vec![
            device.pointer(120),
            device.service(9010),
            device.address(DEVICE),
        ]);
        assert_eq!(
            browser.handle_packet(&held, DEVICE, 0),
            vec![found("Held", 9010)]
        );
        // Far more sessions than are held, each with a host of its own.
        let flood = 3 * MAX_ENTRIES;
        for n in 0..flood {
            let mut other = Device::new(&format!("Flood {n}"));
            other.host = Name::new(&format!("flood-{n}.local"));
            let records = vec![
                other.pointer(4_294_967_295),
                other.service(9000),
                other.address(Ipv4Addr::new(198, 51, 100, (n % 250) as u8 + 1)),
            ];
            browser.handle_packet(&response(records), Ipv4Addr::new(198, 51, 100, 1), 1);
            assert!(browser.len() <= MAX_ENTRIES);
            assert!(browser.hosts.len() <= MAX_HOSTS);
        }
        assert_eq!(browser.len(), MAX_ENTRIES);
        // Each session left out; their addresses were not wanted.
        assert_eq!(browser.dropped(), (flood - (MAX_ENTRIES - 1)) as u64);
        // The session held first still refreshes, and is still found
        // where it was.
        assert!(browser.handle_packet(&held, DEVICE, 2).is_empty());
        assert!(browser.hosts.iter().any(|(name, _)| *name == device.host));
        // A time to live as long as the field holds does not overflow.
        assert!(browser.expire(i64::MAX).len() >= MAX_ENTRIES - 1);
    }

    #[test]
    fn ignores_questions_other_services_and_noise() {
        let device = Device::new("Mix");
        let mut browser = Browser::new();
        // Another browser's question.
        let question = Message::query(&[(&device.sessions, dns::TYPE_PTR)])
            .write()
            .unwrap();
        assert_eq!(browser.handle_packet(&question, DEVICE, 0), []);
        // An RTSP camera: listed under the service, not the sub-type.
        let camera = response(vec![
            record(
                &Name::new("_rtsp._tcp.local"),
                4500,
                RecordData::Ptr(device.instance.clone()),
            ),
            device.service(554),
            device.address(DEVICE),
        ]);
        assert_eq!(browser.handle_packet(&camera, DEVICE, 0), []);
        assert_eq!(browser.handle_packet(&[0xff; 40], DEVICE, 0), []);
        assert_eq!(browser.expire(i64::MAX), []);
    }

    #[test]
    fn a_dns_server_is_asked_one_question_at_a_time_and_at_once() {
        let mut browser = Browser::in_domain("audio.example.com.");
        let sessions = Name::new("_ravenna_session._sub._rtsp._tcp.audio.example.com");
        let instance = Name::instance("Mix", &Name::new("_rtsp._tcp.audio.example.com"));
        let host = Name::new("desk.example.com");
        // An answer to a question the browser sent, found by what it asks.
        let answer = |sent: &[Vec<u8>], name: &Name, records: Vec<Record>| {
            let query = sent
                .iter()
                .map(|bytes| Message::parse(bytes).unwrap())
                .find(|query| query.questions[0].name == *name)
                .expect("the browser asked");
            Message {
                response: true,
                recursion_desired: false,
                udp_payload_size: None,
                records,
                ..query
            }
            .write()
            .unwrap()
        };

        let first = browser.poll(0);
        assert_eq!(first.len(), 1);
        let query = Message::parse(&first[0]).unwrap();
        assert!(query.recursion_desired && query.id != 0);
        assert_eq!(query.udp_payload_size, Some(4096));
        assert_eq!(query.questions.len(), 1);
        assert_eq!(query.questions[0].name, sessions);

        // The server lists the session and nothing more.
        let list = answer(
            &first,
            &sessions,
            vec![record(&sessions, 60, RecordData::Ptr(instance.clone()))],
        );
        assert_eq!(browser.handle_packet(&list, DEVICE, 0), []);
        // So the rest is asked for straight away, one question a message.
        let next = browser.poll(1);
        assert_eq!(asked(&next), [(instance.to_string(), dns::TYPE_SRV)]);
        let service = answer(
            &next,
            &instance,
            vec![record(
                &instance,
                60,
                RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port: 8554,
                    target: host.clone(),
                },
            )],
        );
        assert_eq!(browser.handle_packet(&service, DEVICE, 2), []);
        let next = browser.poll(SECOND_NS);
        assert!(asked(&next).contains(&(host.to_string(), dns::TYPE_A)));
        assert!(next
            .iter()
            .all(|m| Message::parse(m).unwrap().questions.len() == 1));
        let address = answer(&next, &host, vec![record(&host, 60, RecordData::A(DEVICE))]);
        assert_eq!(
            browser.handle_packet(&address, Ipv4Addr::new(203, 0, 113, 53), SECOND_NS),
            [found("Mix", 8554)]
        );

        // Its records' lifetimes do not end the session...
        assert_eq!(browser.expire(3_600 * SECOND_NS), []);
        // ...a cut-short list does not either...
        // ...nor does a cut-short list, which may not even repeat the
        // question...
        let again = browser.poll(3 * SECOND_NS);
        let cut = Message {
            truncated: true,
            questions: Vec::new(),
            ..Message::parse(&answer(&again, &sessions, vec![])).unwrap()
        };
        assert_eq!(browser.handle_message(&cut, DEVICE, 3 * SECOND_NS), []);
        // ...nor an answer to some other question...
        let other = answer(&next, &host, vec![]);
        assert_eq!(browser.handle_packet(&other, DEVICE, 3 * SECOND_NS), []);
        // ...but a full list without it does.
        let empty = answer(&again, &sessions, vec![]);
        assert_eq!(
            browser.handle_packet(&empty, DEVICE, 3 * SECOND_NS),
            [lost("Mix")]
        );
    }

    /// A list from a DNS server with a record that could not be read is
    /// not the whole list: what it lists is taken, but nothing is lost
    /// for being left out of it.
    #[test]
    fn a_list_with_a_record_left_out_loses_nothing() {
        let mut browser = Browser::in_domain("audio.example.com.");
        let sessions = Name::new("_ravenna_session._sub._rtsp._tcp.audio.example.com");
        let instance = Name::instance("Mix", &Name::new("_rtsp._tcp.audio.example.com"));
        let list = |sent: &[Vec<u8>], records: Vec<Record>| {
            Message {
                response: true,
                recursion_desired: false,
                udp_payload_size: None,
                records,
                ..sent
                    .iter()
                    .map(|bytes| Message::parse(bytes).unwrap())
                    .find(|query| query.questions[0].name == sessions)
                    .expect("the browser asked for the list")
            }
            .write()
            .unwrap()
        };
        let first = browser.poll(0);
        let listed = list(
            &first,
            vec![record(&sessions, 60, RecordData::Ptr(instance.clone()))],
        );
        browser.handle_packet(&listed, DEVICE, 0);
        assert_eq!(browser.entries.len(), 1);

        // The same list again, its one PTR's data ending in a pointer past
        // the message's end: that record is left out.
        let again = browser.poll(31 * SECOND_NS);
        let mut bytes = list(
            &again,
            vec![record(&sessions, 60, RecordData::Ptr(instance.clone()))],
        );
        let length = bytes.len();
        bytes[length - 2..].copy_from_slice(&[0xff, 0xff]);
        let (read, skipped) = Message::parse_counting_skipped(&bytes).unwrap();
        assert_eq!((read.records.len(), skipped), (0, 1));
        assert_eq!(browser.handle_packet(&bytes, DEVICE, 31 * SECOND_NS), []);
        assert_eq!(browser.entries.len(), 1);
        // A whole list without it still loses it.
        let empty = list(&again, vec![]);
        assert_eq!(browser.handle_packet(&empty, DEVICE, 31 * SECOND_NS), []);
        assert!(browser.entries.is_empty());
    }

    #[test]
    fn the_list_is_asked_of_a_dns_server_at_least_every_half_minute() {
        let mut browser = Browser::in_domain("example.com");
        let mut asked_at = Vec::new();
        for tenth in 0..1_000 {
            let now = tenth * SECOND_NS / 10;
            if !browser.poll(now).is_empty() {
                asked_at.push(now / SECOND_NS);
            }
        }
        assert_eq!(asked_at, [0, 1, 3, 7, 15, 31, 61, 91]);
    }

    #[test]
    fn asks_a_dns_server_over_tcp() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(server) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let serving = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut length = [0u8; 2];
            stream.read_exact(&mut length).unwrap();
            let mut query = vec![0u8; u16::from_be_bytes(length) as usize];
            stream.read_exact(&mut query).unwrap();
            // Answers with the question, twice over, in two pieces.
            let answer = [&query[..], &query[..]].concat();
            stream
                .write_all(&(answer.len() as u16).to_be_bytes())
                .unwrap();
            stream.write_all(&answer[..3]).unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(20));
            stream.write_all(&answer[3..]).unwrap();
            query
        });
        let answer = ask_over_tcp(server, b"question", Duration::from_secs(2)).unwrap();
        assert_eq!(answer, b"questionquestion");
        assert_eq!(serving.join().unwrap(), b"question");
    }

    /// A real DNS server takes the questions as they are written here and
    /// its answer reads back, over UDP and over TCP. Needs the internet,
    /// so it is run by hand:
    /// `cargo test -p paradiso --release -- --ignored real_dns`
    #[test]
    #[ignore]
    fn a_real_dns_server_answers() {
        let server = SocketAddrV4::new(net::system_dns_server().expect("a DNS server"), 53);
        let name = Name::new("_imaps._tcp.gmail.com");
        let query = Message {
            id: 0x4d2,
            recursion_desired: true,
            udp_payload_size: Some(UDP_PAYLOAD),
            ..Message::query(&[(&name, dns::TYPE_SRV)])
        }
        .write()
        .unwrap();

        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket.send_to(&query, server).unwrap();
        let mut buf = [0u8; 9000];
        let (length, _) = socket.recv_from(&mut buf).unwrap();
        let over_tcp = ask_over_tcp(server, &query, Duration::from_secs(3)).unwrap();

        for bytes in [&buf[..length], &over_tcp[..]] {
            let answer = Message::parse(bytes).unwrap();
            println!("{:?}", answer.records);
            assert!(answer.response && answer.id == 0x4d2);
            assert_eq!(answer.questions[0].name, name);
            let service = answer.records.iter().find(|r| r.name == name).unwrap();
            let RecordData::Srv { port, target, .. } = &service.data else {
                panic!("not a service record: {service:?}");
            };
            assert_eq!(*port, 993);
            assert!(target.to_string().ends_with("gmail.com"), "{target}");
        }
    }

    /// What `paradiso_dns`'s browser reports, as the sessions found that
    /// RavennaBrowser has always reported.
    #[test]
    fn dns_sd_events_become_sessions_found() {
        let on = [(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(255, 255, 255, 0))];
        let kind = ravenna_sessions();
        let name = paradiso_dns::Name::instance("Mix", kind.instance_parent()).unwrap();
        let host = paradiso_dns::Name::new("desk.local").unwrap();
        let mut info = paradiso_dns::browser::ServiceInfo::new(name, kind, IfIndex(2), host, 8554);
        info.addresses = vec![IpAddr::V4(DEVICE), IpAddr::V4(Ipv4Addr::new(192, 0, 2, 30))];
        let mut reported = HashMap::new();
        let events = |e, reported: &mut Reported| -> Vec<BrowseEvent> {
            session_events(e, &on, reported)
                .into_iter()
                .map(|(event, _)| event)
                .collect()
        };
        assert_eq!(
            events(DnsSdEvent::Found(info.clone()), &mut reported),
            [found("Mix", 8554)]
        );
        // The TXT record changed: nothing a session shows.
        assert_eq!(events(DnsSdEvent::Updated(info.clone()), &mut reported), []);
        // A new port is found again.
        info.port = 554;
        assert_eq!(
            events(DnsSdEvent::Updated(info.clone()), &mut reported),
            [found("Mix", 554)]
        );
        // A new address: lost at the old one, found at the new.
        let moved = Ipv4Addr::new(192, 0, 2, 21);
        info.addresses = vec![IpAddr::V4(moved)];
        assert_eq!(
            events(DnsSdEvent::Updated(info), &mut reported),
            [
                lost("Mix"),
                BrowseEvent::Found(FoundSession {
                    name: "Mix".into(),
                    address: moved,
                    port: 554,
                })
            ]
        );
    }

    /// A device with a link-local address and one on the interface's
    /// subnet is described at the one on the subnet, whatever order the
    /// browser lists them in (it lists them ascending: 169.254 first).
    #[test]
    fn the_address_on_the_interfaces_subnet_is_tried_first() {
        let on = [(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(255, 255, 255, 0))];
        let link_local = Ipv4Addr::new(169, 254, 1, 5);
        let elsewhere = Ipv4Addr::new(198, 51, 100, 7);
        let listed = [
            IpAddr::V4(link_local),
            IpAddr::V4(DEVICE),
            IpAddr::V4(elsewhere),
        ];
        assert_eq!(candidates(&listed, &on), [DEVICE, elsewhere, link_local]);
        // On a link-local interface, link-local addresses are the link's.
        let on_link_local = [(Ipv4Addr::new(169, 254, 9, 9), Ipv4Addr::new(255, 255, 0, 0))];
        assert_eq!(
            candidates(&listed, &on_link_local),
            [link_local, DEVICE, elsewhere]
        );

        let kind = ravenna_sessions();
        let name = paradiso_dns::Name::instance("Mix", kind.instance_parent()).unwrap();
        let host = paradiso_dns::Name::new("desk.local").unwrap();
        let mut info = paradiso_dns::browser::ServiceInfo::new(name, kind, IfIndex(2), host, 8554);
        info.addresses = vec![IpAddr::V4(link_local), IpAddr::V4(DEVICE)];
        let mut reported = HashMap::new();
        let found_at: Vec<_> = session_events(DnsSdEvent::Found(info), &on, &mut reported);
        assert_eq!(found_at, [(found("Mix", 8554), vec![DEVICE, link_local])]);
    }

    /// The first address refuses: the next is tried before the session
    /// waits for another try, and it is reported, and later removed, at
    /// the address that answered.
    #[test]
    fn a_refused_address_is_followed_by_the_next() {
        let tried = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = tried.clone();
        let other = Ipv4Addr::new(192, 0, 2, 21);
        let (sender, events) = mpsc::channel();
        let mut sessions = Sessions::with_describe(
            sender,
            Box::new(move |address, _port, _name| {
                log.lock().unwrap().push(address);
                (address == other).then(|| {
                    let sdp = "v=0\r\no=- 77 1 IN IP4 192.0.2.21\r\ns=Mix\r\n\
                               c=IN IP4 239.69.0.5/32\r\nt=0 0\r\n\
                               m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n";
                    let streams = Sdp::parse(sdp).unwrap().streams();
                    (sdp.to_string(), streams)
                })
            }),
        );
        sessions.take(found("Mix", 8554), vec![DEVICE, other], 0);
        sessions.describe_due(0);
        assert_eq!(*tried.lock().unwrap(), [DEVICE, other]);
        match events.try_recv().unwrap() {
            RavennaEvent::Added(session) => assert_eq!(session.address, other),
            event => panic!("not added: {event:?}"),
        }
        // Lost as found (at the first address): removed as added.
        sessions.take(lost("Mix"), Vec::new(), 1);
        match events.try_recv().unwrap() {
            RavennaEvent::Removed { name, address } => {
                assert_eq!((name.as_str(), address), ("Mix", other));
            }
            event => panic!("not removed: {event:?}"),
        }
    }

    #[test]
    fn an_rtsp_url_says_where_to_connect() {
        let (port, server) =
            serve_once(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: 5\r\n\r\nv=0\r\n");
        let url = format!("RTSP://localhost:{port}/by-id/1");
        assert_eq!(
            describe_url(&url, Duration::from_secs(2)).unwrap(),
            "v=0\r\n"
        );
        // The URL is passed on as given.
        assert!(server
            .join()
            .unwrap()
            .starts_with(&format!("DESCRIBE {url} RTSP/1.0\r\n")));

        for bad in [
            "http://desk/by-id/1",
            "rtsp://",
            "rtsp://desk:port/x",
            "desk",
        ] {
            let error = describe_url(bad, Duration::from_millis(100)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }

    /// An RTSP server that answers one request with `answer` and reports
    /// what it was asked.
    fn serve_once(answer: &'static [u8]) -> (u16, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            // In two pieces, as a network may deliver it.
            let (first, rest) = answer.split_at(answer.len() / 2);
            stream.write_all(first).unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(20));
            stream.write_all(rest).unwrap();
            String::from_utf8(request).unwrap()
        });
        (port, server)
    }

    #[test]
    fn fetches_a_description_over_rtsp() {
        let (port, server) = serve_once(
            b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: application/sdp\r\n\
              Content-Length: 21\r\n\r\nv=0\r\ns=Stage Left\r\n\r\n",
        );
        let sdp = describe(
            Ipv4Addr::LOCALHOST,
            port,
            "Stage Left",
            Duration::from_secs(2),
        );
        assert_eq!(sdp.unwrap(), "v=0\r\ns=Stage Left\r\n\r\n");
        let request = server.join().unwrap();
        assert!(
            request.starts_with(&format!(
                "DESCRIBE rtsp://127.0.0.1:{port}/by-name/Stage%20Left RTSP/1.0\r\n"
            )),
            "{request}"
        );
    }

    #[test]
    fn a_refusal_quoting_escapes_is_shown_escaped() {
        let (port, server) =
            serve_once(b"RTSP/1.0 404 No\x1b]52;c;eA==\x07\xe2\x80\xae\r\nCSeq: 1\r\n\r\n");
        let error = describe(Ipv4Addr::LOCALHOST, port, "x", Duration::from_secs(2)).unwrap_err();
        let text = error.to_string();
        assert!(
            !text.chars().any(paradiso_proto::text::is_hidden),
            "{text:?}"
        );
        assert!(text.contains("404 No\\u{1b}]52"), "{text}");
        server.join().unwrap();
    }

    #[test]
    fn a_refusal_or_a_silent_server_is_an_error() {
        let (port, server) = serve_once(b"RTSP/1.0 404 Not Found\r\nCSeq: 1\r\n\r\n");
        let error = describe(Ipv4Addr::LOCALHOST, port, "x", Duration::from_secs(2)).unwrap_err();
        assert!(error.to_string().contains("404 Not Found"), "{error}");
        server.join().unwrap();

        // Accepts the connection and says nothing.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let error =
            describe(Ipv4Addr::LOCALHOST, port, "x", Duration::from_millis(100)).unwrap_err();
        assert!(net::is_timeout(&error), "{error}");
    }

    /// A name lookup that hangs is given up at the timeout; one that
    /// answers in time is taken.
    #[test]
    fn a_name_lookup_is_kept_to_the_timeout() {
        let started = std::time::Instant::now();
        let error = resolve_within(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_millis(600));
            Ok(std::iter::empty())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_millis(500));
        let here = SocketAddr::from(([127, 0, 0, 1], 554));
        let found = resolve_within(Duration::from_secs(1), move || Ok(std::iter::once(here)));
        assert_eq!(found.unwrap(), [here]);
        let failed = resolve_within(Duration::from_secs(1), || {
            Err::<std::iter::Empty<SocketAddr>, _>(io::Error::other("no such name"))
        });
        assert!(failed.unwrap_err().to_string().contains("no such name"));
    }

    /// A server that answers a byte at a time, slowly: the timeout bounds
    /// the whole answer, not each read.
    #[test]
    fn a_description_dribbled_out_is_cut_off_at_the_timeout() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            for byte in b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n" {
                std::thread::sleep(Duration::from_millis(100));
                if client.write_all(&[*byte]).is_err() {
                    return;
                }
            }
        });
        let began = std::time::Instant::now();
        let error =
            describe(Ipv4Addr::LOCALHOST, port, "x", Duration::from_millis(500)).unwrap_err();
        let took = began.elapsed();
        assert!(took < Duration::from_millis(800), "took {took:?}: {error}");
        assert!(net::is_timeout(&error), "{error}");
        server.join().unwrap();
    }
}
