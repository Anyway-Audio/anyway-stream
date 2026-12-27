// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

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
//! streams found: over multicast DNS on `anyway_dns`'s driver
//! ([`anyway_dns::driver::Mdns`]) and its DNS-SD browser, through a DNS
//! server with [`Browser`].
//!
//! None of this needs multicast. On a small network the questions go to
//! the multicast DNS group and every device answers for itself. On a
//! network that keeps multicast down, the same records are held by an
//! ordinary DNS server (RFC 6763 calls this wide-area DNS-SD) and the
//! questions go to it alone: see [`Browser::in_domain`] and
//! [`RavennaBrowser::start_with_server`]. And a session whose address is
//! already known needs no browsing at all: see [`describe_url`].

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasher;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use anyway_dns::browser::BrowseEvent as DnsSdEvent;
use anyway_dns::driver::{self, InterfaceChoice, Mdns, MdnsConfig};
use anyway_dns::sd::{IfIndex, ServiceType};
use anyway_stream_proto::dns::{self, Message, Name, RecordData};
use anyway_stream_proto::rtsp;
use anyway_stream_proto::sdp::{LeftOut, Sdp, StreamInfo};

use crate::foot::Foot;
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
#[non_exhaustive]
pub struct FoundSession {
    /// The session name the device lists.
    pub name: String,
    /// The RTSP server's address and port.
    pub address: Ipv4Addr,
    /// The RTSP server's TCP port.
    pub port: u16,
}

/// A change in the sessions one RAVENNA [`Browser`] sees.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BrowseEvent {
    /// A session, once it is known where to reach it; again if that changes.
    Found(FoundSession),
    /// A session that was found has been withdrawn or has expired: the
    /// one of this name that was reported at this address (two devices
    /// may list one name).
    Lost {
        /// The session name the device listed.
        name: String,
        /// The device's address.
        address: Ipv4Addr,
    },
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
    /// Withdrawn or expired: taken out once the message or expiry that
    /// ended it has been dealt with ([`Browser::compact`]).
    gone: bool,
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

/// A question a DNS server was asked. An answer is taken from it only by
/// the number and the question it has, and once: anybody can send a packet
/// in the server's name.
struct OpenQuestion {
    id: u16,
    name: Name,
    record_type: u16,
    until_ns: i64,
}

/// How long a DNS server's answer is waited for.
const ANSWER_WITHIN_NS: i64 = 2 * SECOND_NS;
/// How long one that was cut short is waited for over TCP: longer than
/// [`TCP_TIMEOUT`].
const TCP_WITHIN_NS: i64 = 3 * SECOND_NS;
/// The most questions open at once, each on a socket of its own.
const MAX_OPEN: usize = 16;

/// A number for a question to a DNS server that nobody else can tell.
fn random_id() -> u16 {
    // (With no random numbers from the system, the standard library's own
    // keys, which have the same source.)
    let random = getrandom::u64().unwrap_or_else(|_| RandomState::new().hash_one(0));
    random as u16
}

/// Browses for RAVENNA sessions, over multicast DNS or through a DNS
/// server.
pub struct Browser {
    /// Questions go to a DNS server rather than to the multicast group.
    server: bool,
    /// The questions a DNS server was asked and has not answered yet.
    open: Vec<OpenQuestion>,
    /// Whether the next question to a DNS server is about an address, or
    /// about a service: see [`poll`](Self::poll).
    address_next: bool,
    sessions: Name,
    rtsp: Name,
    entries: Vec<Entry>,
    hosts: Vec<(Name, Ipv4Addr)>,
    next_browse_ns: i64,
    browse_interval_ns: i64,
    /// Sessions and addresses left out because [`MAX_ENTRIES`] or
    /// [`MAX_HOSTS`] were held.
    dropped: u64,
    /// Keys the hashes names are looked up by, this browser's own.
    keys: RandomState,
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
            open: Vec::new(),
            address_next: true,
            sessions,
            rtsp,
            entries: Vec::new(),
            hosts: Vec::new(),
            next_browse_ns: i64::MIN,
            browse_interval_ns: SECOND_NS,
            dropped: 0,
            keys: RandomState::new(),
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
        // Of a DNS server no name is asked while a question about it is
        // open: each more would give somebody who guesses another chance.
        self.open.retain(|q| now_ns < q.until_ns);
        let open = &self.open;
        let mut room = MAX_OPEN.saturating_sub(open.len());
        let mut may_ask = |name: &Name| {
            if !self.server {
                return true;
            }
            let may = room > 0 && !open.iter().any(|q| q.name == *name);
            room -= usize::from(may);
            may
        };
        if now_ns >= self.next_browse_ns && may_ask(&self.sessions) {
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
        let mut by_host = Index::new(&self.keys);
        for (at, (name, _)) in self.hosts.iter().enumerate() {
            by_host.add(name, at);
        }
        let hosts = &self.hosts;
        // (A session that is whole has nothing to ask.)
        let whole = |e: &Entry| {
            e.target.as_ref().is_some_and(|(host, _)| {
                let mut at = by_host.get(host).iter();
                at.any(|&at| hosts[at].0 == *host)
            })
        };
        let mut due: Vec<&mut Entry> = (self.entries.iter_mut())
            .filter(|e| now_ns >= e.next_ask_ns && !whole(e))
            .collect();
        // Of a DNS server there is not room to ask about all. In each kind
        // (only the address is missing, or all is) those who have waited
        // longest come first, and the two kinds take turns, from one call to
        // the next too, since places come free one at a time. So each of N
        // names is asked about within N / 7 times 2 s, whatever the others
        // are: 16 places, one of them the list's, half of the rest for its
        // kind.
        if self.server {
            due.sort_by_key(|e| e.next_ask_ns);
        }
        let (addresses, services): (Vec<_>, Vec<_>) = due
            .into_iter()
            .partition(|e| !self.server || e.target.is_some());
        let (mut addresses, mut services) = (addresses.into_iter(), services.into_iter());
        loop {
            let next = if self.address_next {
                addresses.next().or_else(|| services.next())
            } else {
                services.next().or_else(|| addresses.next())
            };
            let Some(entry) = next else { break };
            let (name, record_type) = match &entry.target {
                None => (&entry.instance, dns::TYPE_SRV),
                Some((host, _)) => (host, dns::TYPE_A),
            };
            // (Two sessions at one host need its address once.)
            let twice = self.server && questions.iter().any(|(asked, _)| *asked == name);
            if twice || !may_ask(name) {
                continue;
            }
            self.address_next = record_type != dns::TYPE_A;
            entry.next_ask_ns = now_ns + entry.ask_interval_ns;
            entry.ask_interval_ns = (entry.ask_interval_ns * 2).min(RESOLVE_MAX_NS);
            questions.push((name, record_type));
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
            let mut id = random_id();
            while self.open.iter().any(|q| q.id == id) {
                id = id.wrapping_add(1);
            }
            self.open.push(OpenQuestion {
                id,
                name: question.0.clone(),
                record_type: question.1,
                until_ns: now_ns.saturating_add(ANSWER_WITHIN_NS),
            });
            let message = Message {
                id,
                recursion_desired: true,
                udp_payload_size: Some(UDP_PAYLOAD),
                ..Message::query(&[question])
            };
            messages.extend(message.write());
        }
        messages
    }

    /// The open question that this message of a DNS server answers.
    fn answered(&self, message: &Message, now_ns: i64) -> Option<usize> {
        let [question] = message.questions.as_slice() else {
            return None;
        };
        self.open.iter().position(|q| {
            q.id == message.id
                && q.name == question.name
                && q.record_type == question.record_type
                && now_ns < q.until_ns
        })
    }

    /// The answer to this question was cut short, and is asked for over TCP:
    /// it is waited for a little longer.
    fn asks_over_tcp(&mut self, id: u16, now_ns: i64) {
        for q in self.open.iter_mut().filter(|q| q.id == id) {
            q.until_ns = now_ns.saturating_add(TCP_WITHIN_NS);
        }
    }

    /// Feeds one message heard on the multicast DNS group, or received
    /// from the DNS server, sent from `source`. A DNS server's is taken
    /// only if it answers a question of [`poll`](Self::poll) that is still
    /// open, by its number and by the question it repeats, and only the
    /// records that were asked for. Send each question from a port of its
    /// own.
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
    ///
    /// Entries and hosts are looked up through indexes made for the
    /// message, so a message costs about as many steps as it has records
    /// plus the sessions held, not records times sessions.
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
        // A DNS server's answer to the browse question is the whole list.
        let mut is_list = false;
        let only;
        let mut message = message;
        if self.server {
            let Some(at) = self.answered(message, now_ns) else {
                return events;
            };
            let asked = &self.open[at];
            is_list = asked.record_type == dns::TYPE_PTR;
            // It is believed about what was asked, and about nothing else:
            // whatever more it carries is asked for by itself.
            let is_it = |r: &&dns::Record| {
                r.name == asked.name
                    && match r.data {
                        RecordData::Ptr(_) => asked.record_type == dns::TYPE_PTR,
                        RecordData::Srv { .. } => asked.record_type == dns::TYPE_SRV,
                        RecordData::A(_) => asked.record_type == dns::TYPE_A,
                        _ => false,
                    }
            };
            only = Message {
                records: message.records.iter().filter(is_it).cloned().collect(),
                ..message.clone()
            };
            message = &only;
            // (One cut short is asked for again, over TCP, by the same
            // number.)
            if !message.truncated {
                self.open.swap_remove(at);
            }
        }

        // By multicast a time to live of 0 is a goodbye (RFC 6762 §10.1). From
        // a DNS server it says "for this answer only" (RFC 1035 §3.2.1), and
        // dnsmasq gives it to all its own names: what has gone is not in the
        // answer.
        let by_multicast = !self.server;
        let goodbye = |record: &dns::Record| record.ttl == 0 && by_multicast;

        // A message may give a session's records in any order, so take
        // the list of sessions first, then where each is, then addresses.
        let mut by_instance = Index::new(&self.keys);
        for (at, entry) in self.entries.iter().enumerate() {
            by_instance.add(&entry.instance, at);
        }
        let mut live = self.entries.len();
        for record in &message.records {
            let RecordData::Ptr(instance) = &record.data else {
                continue;
            };
            if record.name != self.sessions || !instance.is_instance_of(&self.rtsp) {
                continue;
            }
            let held = by_instance.get(instance).iter().copied().find(|&at| {
                let entry = &self.entries[at];
                !entry.gone && entry.instance == *instance && entry.source == source
            });
            if goodbye(record) {
                if let Some(at) = held {
                    self.drop_entry(at, &mut events);
                    live -= 1;
                }
                continue;
            }
            let expires_ns = now_ns.saturating_add(record.ttl as i64 * SECOND_NS);
            match held {
                Some(at) => self.entries[at].expires_ns = expires_ns,
                None if live >= MAX_ENTRIES => self.dropped += 1,
                None => {
                    by_instance.add(instance, self.entries.len());
                    live += 1;
                    self.entries.push(Entry {
                        instance: instance.clone(),
                        source,
                        expires_ns,
                        target: None,
                        reported: None,
                        // A device answering for itself usually sends the
                        // rest unasked; a DNS server has to be asked.
                        next_ask_ns: now_ns + if self.server { 0 } else { RESOLVE_FIRST_NS },
                        ask_interval_ns: RESOLVE_FIRST_NS,
                        gone: false,
                    });
                }
            }
        }
        // The list of a DNS server says who has gone, too. Not if it was
        // cut short, or a record of it could not be read (which may be
        // one of the list's): then it only adds.
        if is_list && !message.truncated && whole {
            let listed: Vec<&Name> = (message.records.iter())
                .filter(|r| r.name == self.sessions)
                .filter_map(|r| match &r.data {
                    RecordData::Ptr(instance) => Some(instance),
                    _ => None,
                })
                .collect();
            let mut listed_index = Index::new(&self.keys);
            for (at, instance) in listed.iter().enumerate() {
                listed_index.add(instance, at);
            }
            for at in 0..self.entries.len() {
                let entry = &self.entries[at];
                let in_list = (listed_index.get(&entry.instance).iter())
                    .any(|&n| *listed[n] == entry.instance);
                if !entry.gone && !in_list {
                    self.drop_entry(at, &mut events);
                }
            }
        }
        for record in &message.records {
            let RecordData::Srv { port, target, .. } = &record.data else {
                continue;
            };
            let of_instance = |at: &usize| {
                let entry = &self.entries[*at];
                !entry.gone && entry.instance == record.name
            };
            let mine = (by_instance.get(&record.name).iter())
                .copied()
                .filter(of_instance)
                .find(|&at| self.entries[at].source == source);
            if goodbye(record) {
                if let Some(at) = mine {
                    self.drop_entry(at, &mut events);
                }
            } else {
                let first = || {
                    by_instance
                        .get(&record.name)
                        .iter()
                        .copied()
                        .find(of_instance)
                };
                if let Some(at) = mine.or_else(first) {
                    self.entries[at].target = Some((target.clone(), *port));
                }
            }
        }
        // What was withdrawn goes now, with the hosts nothing is at; the
        // indexes are made again for what is left.
        self.compact();
        let mut by_instance = Index::new(&self.keys);
        let mut by_target = Index::new(&self.keys);
        for (at, entry) in self.entries.iter().enumerate() {
            by_instance.add(&entry.instance, at);
            if let Some((host, _)) = &entry.target {
                by_target.add(host, at);
            }
        }
        let mut by_host = Index::new(&self.keys);
        for (at, (name, _)) in self.hosts.iter().enumerate() {
            by_host.add(name, at);
        }
        for record in &message.records {
            let RecordData::A(address) = record.data else {
                continue;
            };
            if goodbye(record) {
                continue;
            }
            let wanted = (by_target.get(&record.name).iter())
                .any(|&at| self.entries[at].is_at(&record.name));
            let full = self.hosts.len() >= MAX_HOSTS;
            let held = (by_host.get(&record.name).iter())
                .copied()
                .find(|&at| self.hosts[at].0 == record.name);
            match held {
                // A host with several addresses: the one it spoke from is
                // the one on this network.
                Some(at) => {
                    if address == source {
                        self.hosts[at].1 = address;
                    }
                }
                // Only the address of a host a session is at is kept, so
                // the hosts are never more than the sessions.
                None if !wanted => {}
                None if full => self.dropped += 1,
                None => {
                    by_host.add(&record.name, self.hosts.len());
                    self.hosts.push((record.name.clone(), address));
                }
            }
        }

        // Only a session whose host or service record came in this
        // message can have moved, so only those are looked at, each found
        // through the indexes.
        let mut moved = vec![false; self.entries.len()];
        for record in &message.records {
            match &record.data {
                RecordData::Srv { .. } => {
                    for &at in by_instance.get(&record.name) {
                        moved[at] |= self.entries[at].instance == record.name;
                    }
                }
                RecordData::A(_) => {
                    for &at in by_target.get(&record.name) {
                        moved[at] |= self.entries[at].is_at(&record.name);
                    }
                }
                _ => {}
            }
        }
        for (at, entry) in self.entries.iter_mut().enumerate() {
            if !moved[at] {
                continue;
            }
            let Some((host, port)) = &entry.target else {
                continue;
            };
            let hosts = &self.hosts;
            let Some(&held) = by_host.get(host).iter().find(|&&h| hosts[h].0 == *host) else {
                continue;
            };
            let address = &hosts[held].1;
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
        for at in 0..self.entries.len() {
            if self.entries[at].expires_ns <= now_ns {
                self.drop_entry(at, &mut events);
            }
        }
        self.compact();
        events
    }

    /// Marks an entry gone, saying it is lost if it was reported found.
    /// It is taken out by [`Browser::compact`].
    fn drop_entry(&mut self, at: usize, events: &mut Vec<BrowseEvent>) {
        let entry = &mut self.entries[at];
        if entry.gone {
            return;
        }
        entry.gone = true;
        if let Some((address, _)) = entry.reported {
            events.push(BrowseEvent::Lost {
                name: entry.name(),
                address,
            });
        }
    }

    /// Takes out the entries marked gone, and forgets the hosts no
    /// session is at any more.
    fn compact(&mut self) {
        if !self.entries.iter().any(|e| e.gone) {
            return;
        }
        self.entries.retain(|e| !e.gone);
        let mut by_target = Index::new(&self.keys);
        for (at, entry) in self.entries.iter().enumerate() {
            if let Some((host, _)) = &entry.target {
                by_target.add(host, at);
            }
        }
        let entries = &self.entries;
        self.hosts
            .retain(|(name, _)| (by_target.get(name).iter()).any(|&at| entries[at].is_at(name)));
    }
}

/// A hash of a name that agrees with its equality, which ignores ASCII
/// case: to look names up without comparing each with every other.
/// `keys` is a [`Browser`]'s own, so names cannot be chosen to share a
/// hash.
fn name_key(keys: &RandomState, name: &Name) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = keys.build_hasher();
    hasher.write_usize(name.0.len());
    for label in &name.0 {
        hasher.write_usize(label.len());
        for byte in label.bytes() {
            hasher.write_u8(byte.to_ascii_lowercase());
        }
    }
    hasher.finish()
}

/// Positions in a list, by the [`name_key`] of a name there. A lookup
/// gives every position of that key: the names there still have to be
/// compared, as two names may share a key.
struct Index {
    keys: RandomState,
    at: HashMap<u64, Vec<usize>>,
}

impl Index {
    fn new(keys: &RandomState) -> Self {
        Index {
            keys: keys.clone(),
            at: HashMap::new(),
        }
    }

    fn add(&mut self, name: &Name, at: usize) {
        let key = name_key(&self.keys, name);
        self.at.entry(key).or_default().push(at);
    }

    fn get(&self, name: &Name) -> &[usize] {
        let key = name_key(&self.keys, name);
        self.at.get(&key).map_or(&[], Vec::as_slice)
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
    fetch(url, timeout, None)
}

/// As [`describe_url`], through one interface of this computer, whatever the
/// routing table says: of two devices with one address in two networks, the
/// one in that network answers. The URL is to give the device's address: a
/// name is refused, since the system would look it up in any network.
pub fn describe_url_through(foot: &Foot, url: &str, timeout: Duration) -> io::Result<String> {
    fetch(url, timeout, Some(foot))
}

fn fetch(url: &str, timeout: Duration, foot: Option<&Foot>) -> io::Result<String> {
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
    let addresses =
        match host.parse::<std::net::Ipv4Addr>() {
            Ok(ip) => vec![SocketAddr::from((ip, port))],
            Err(_) if foot.is_some() => return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a description is fetched in one network by the device's address, not by its name",
            )),
            Err(_) => {
                let host_port = (host.to_string(), port);
                resolve_within(left()?, move || host_port.to_socket_addrs())?
            }
        };
    for address in addresses.into_iter().filter(SocketAddr::is_ipv4) {
        let stream = match (foot, address) {
            (Some(foot), SocketAddr::V4(to)) => foot.connect(to, left()?),
            _ => TcpStream::connect_timeout(&address, left()?),
        };
        match stream {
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

    let response = read_response(|chunk| {
        stream.set_read_timeout(Some(left()?))?;
        stream.read(chunk)
    })?;
    if response.status != 200 {
        return Err(io::Error::other(format!(
            "the RTSP server answered {} {}",
            response.status,
            anyway_stream_proto::text::shown(&response.reason)
        )));
    }
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

/// Reads one RTSP response with `read`, which fills what it is given and
/// says how much (0 at the end), up to [`MAX_RESPONSE`] bytes.
///
/// Each byte is looked at a bounded number of times however the response
/// is cut up: the end of the head is searched for from where the last
/// search stopped, and the head is read once, for the length of the body.
fn read_response(
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<rtsp::Response> {
    let invalid = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    let mut received = Vec::new();
    let mut chunk = [0u8; 2048];
    // Where a head's end not yet looked for could start.
    let mut searched = 0;
    // The length of the whole response, once its head is in.
    let mut whole: Option<usize> = None;
    loop {
        if whole.is_none() {
            match received[searched..]
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
            {
                Some(at) => {
                    let head = searched + at + 4;
                    let length = content_length(&received[..head])
                        .ok_or_else(|| invalid("not an RTSP response"))?;
                    let total = head
                        .checked_add(length)
                        .filter(|&total| total <= MAX_RESPONSE)
                        .ok_or_else(|| invalid("the RTSP server's answer is too long"))?;
                    whole = Some(total);
                }
                None => {
                    searched = received.len().saturating_sub(3);
                    // A response always starts this way; say so early if
                    // it does not.
                    if !b"RTSP/".starts_with(&received[..received.len().min(5)]) {
                        return Err(invalid("not an RTSP response"));
                    }
                }
            }
        }
        if whole.is_some_and(|total| received.len() >= total) {
            return match rtsp::Response::parse(&received) {
                Ok(Some((response, _))) => Ok(response),
                Ok(None) => Err(invalid("not an RTSP response")),
                Err(error) => Err(io::Error::new(io::ErrorKind::InvalidData, error)),
            };
        }
        let count = match read(&mut chunk) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if count == 0 || received.len() + count > MAX_RESPONSE {
            return Err(invalid(
                "the RTSP server's answer was cut short or too long",
            ));
        }
        received.extend_from_slice(&chunk[..count]);
    }
}

/// The body length a response's head (through its blank line) gives, 0 if
/// it gives none, as [`rtsp::Response::parse`] reads it; `None` if the
/// head cannot be read.
fn content_length(head: &[u8]) -> Option<usize> {
    let head = std::str::from_utf8(head).ok()?;
    let value = head
        .split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("Content-Length"))
        .map(|(_, value)| value.trim());
    match value {
        Some(text) => text.parse().ok(),
        None => Some(0),
    }
}

/// Asks a DNS server a question over TCP, which carries answers too long
/// for UDP. `query` and the result are whole DNS messages.
///
/// `timeout` bounds the whole exchange: connecting, sending and reading
/// the answer together, not each read.
pub fn ask_over_tcp(server: SocketAddrV4, query: &[u8], timeout: Duration) -> io::Result<Vec<u8>> {
    let deadline = std::time::Instant::now() + timeout;
    let left = || {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the DNS server took too long"))
    };
    let mut stream = TcpStream::connect_timeout(&server.into(), left()?)?;
    stream.set_write_timeout(Some(left()?))?;
    // Over TCP each message follows its length.
    let mut framed = (query.len() as u16).to_be_bytes().to_vec();
    framed.extend_from_slice(query);
    stream.write_all(&framed)?;
    let mut read_exact = |buf: &mut [u8]| -> io::Result<()> {
        let mut filled = 0;
        while filled < buf.len() {
            stream.set_read_timeout(Some(left()?))?;
            match stream.read(&mut buf[filled..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => filled += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    };
    let mut length = [0u8; 2];
    read_exact(&mut length)?;
    let mut answer = vec![0u8; u16::from_be_bytes(length) as usize];
    read_exact(&mut answer)?;
    Ok(answer)
}

/// A session found on the network, with its description.
///
/// Its `Debug` output shows the description with the keys of any
/// `a=crypto` line (RFC 4568 `inline:` key and salt) left out.
#[derive(Clone)]
#[non_exhaustive]
pub struct RavennaSession {
    /// The name the device lists the session under.
    pub name: String,
    /// The device's RTSP server.
    pub address: Ipv4Addr,
    /// The RTSP server's TCP port.
    pub port: u16,
    /// The description fetched.
    pub sdp: String,
    /// The streams it offers.
    pub streams: Vec<StreamInfo>,
    /// Its streams over a limit ([`Sdp::left_out`]): not offered, but said.
    pub left_out: Vec<LeftOut>,
}

impl std::fmt::Debug for RavennaSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RavennaSession")
            .field("name", &self.name)
            .field("address", &self.address)
            .field("port", &self.port)
            .field("sdp", &crate::discovery::sdp_without_inline_keys(&self.sdp))
            .field("streams", &self.streams)
            .field("left_out", &self.left_out)
            .finish()
    }
}

/// A change in the sessions found, once their descriptions are fetched.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum RavennaEvent {
    /// A session, with its description fetched.
    Added(RavennaSession),
    /// The session of this name, listed by the device at this address, is
    /// no longer offered.
    Removed {
        /// The session name the device listed.
        name: String,
        /// The device's address.
        address: Ipv4Addr,
    },
    /// There is no way to the DNS server now: the network is not up yet, or
    /// has gone. Said once, until there is one again. The browser goes on
    /// asking, and finds what is there when it can. (A server that is
    /// reached and says nothing is not told apart here.)
    ServerUnreachable {
        /// The server.
        server: SocketAddrV4,
        /// What the system says.
        error: String,
    },
    /// After [`ServerUnreachable`](Self::ServerUnreachable): questions go
    /// out again.
    ServerReachable {
        /// The server.
        server: SocketAddrV4,
    },
}

/// How long one attempt to fetch a session's description may take. Its
/// addresses are tried at once, each for all of it.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Attempts before a session whose description cannot be fetched is left
/// until it is next announced (changed, or withdrawn and listed again).
const DESCRIBE_TRIES: u32 = 5;
/// Descriptions fetched at once, each on a short-lived thread of its own.
/// With [`DESCRIBE_TIMEOUT`] this bounds how long sessions that never
/// answer can keep one that does waiting: see [`Sessions`].
const FETCHES_AT_ONCE: usize = 16;
/// The most addresses one attempt at a session's description tries, at
/// once.
const MAX_CANDIDATES: usize = 2;
/// The most addresses of a session kept to try, in turn across attempts.
/// As many as the multicast DNS browser holds for a host.
const MAX_LISTED: usize = 8;
/// How long a session withdrawn while waiting for its description is
/// remembered: listed again within it, it comes back as it was.
const REMEMBER_NS: i64 = 60 * SECOND_NS;
/// The most sessions remembered so; the one withdrawn longest ago is
/// forgotten first.
const MAX_REMEMBERED: usize = 64;
/// The most sessions waiting for their description, as many as a
/// [`Browser`] holds (the multicast DNS browser holds fewer). A new one
/// beyond it is left out until it is next announced.
const MAX_PENDING: usize = MAX_ENTRIES;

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
    /// [`anyway_dns::driver::Mdns`] of its own on that interface only,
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
    /// made by [`anyway_dns::driver::Mdns::start_for_test`]: loopback
    /// only, on the group and port in `network`, nothing transmitted.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn start_for_test(network: anyway_dns::driver::TestNetwork) -> io::Result<Self> {
        let on = addresses_of(Ipv4Addr::LOCALHOST)?;
        Self::run_mdns(Mdns::start_for_test(MdnsConfig::default(), network)?, on)
    }

    /// Browses `domain` by asking the DNS `server` that holds its records.
    /// Nothing is sent to a multicast group: every question goes to the
    /// server, and every description is fetched from its device.
    ///
    /// It starts without a way to the server too, and asks until there is
    /// one: see [`RavennaEvent::ServerUnreachable`].
    pub fn start_with_server(server: SocketAddrV4, domain: &str) -> io::Result<Self> {
        // No way there yet is no error: a computer may start before its
        // network. One without sockets is.
        drop(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?);
        Self::run(server, Browser::in_domain(domain))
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
                sessions.loopback_browsed = on.iter().any(|(mine, _)| mine.is_loopback());
                let fetcher = Fetcher::new(Arc::new(describe_session));
                let mut reported = HashMap::new();
                let mut own_read_ns = i64::MIN;
                while !stopped.load(Ordering::Relaxed) {
                    if local_now_ns() >= own_read_ns {
                        sessions.refresh_own(own_addresses());
                        own_read_ns = local_now_ns().saturating_add(OWN_ADDRESSES_EVERY_NS);
                    }
                    if let Some(event) = browse.recv_timeout(EVENT_WAIT) {
                        let now = local_now_ns();
                        let own = &sessions.own;
                        for (event, candidates) in session_events(event, &on, own, &mut reported) {
                            sessions.take(event, candidates, now);
                        }
                    }
                    fetcher.run(&mut sessions, local_now_ns());
                }
                // The driver stops (and its thread is joined) here, with
                // the last handle.
                drop(browse);
                drop(mdns);
            })?;
        Ok(RavennaBrowser { events, stop })
    }

    /// Sends the browser's questions to `to` and feeds it what comes back:
    /// each question from a socket of its own, so that who would answer in
    /// the server's name has to guess the port of each anew.
    fn run(to: SocketAddrV4, mut browser: Browser) -> io::Result<Self> {
        let (sender, events) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();

        std::thread::Builder::new()
            .name("ravenna-browse".into())
            .spawn(move || {
                let told = sender.clone();
                let mut reachable = true;
                let mut sessions = Sessions::new(sender);
                let fetcher = Fetcher::new(Arc::new(describe_session));
                let mut own_read_ns = i64::MIN;
                let mut asked: Vec<Asked> = Vec::new();
                let mut buf = [0u8; 9000];
                // The answer asked for over TCP, if one is under way. One
                // at a time, on a thread of its own, so a slow server
                // stops neither browsing nor fetching; an answer cut short
                // meanwhile is left, and its question asked again later.
                let mut over_tcp: Option<mpsc::Receiver<Vec<u8>>> = None;

                while !stopped.load(Ordering::Relaxed) {
                    let now = local_now_ns();
                    if now >= own_read_ns {
                        sessions.refresh_own(own_addresses());
                        own_read_ns = now.saturating_add(OWN_ADDRESSES_EVERY_NS);
                    }
                    for query in browser.poll(now) {
                        // (One that cannot be sent is asked again, as one
                        // that is not answered.)
                        let sent = question_socket(to)
                            .and_then(|socket| socket.send(&query).map(|_| socket));
                        if sent.is_ok() != reachable {
                            reachable = sent.is_ok();
                            let _ = told.send(match &sent {
                                Ok(_) => RavennaEvent::ServerReachable { server: to },
                                Err(error) => RavennaEvent::ServerUnreachable {
                                    server: to,
                                    error: error.to_string(),
                                },
                            });
                        }
                        let Ok(socket) = sent else { continue };
                        asked.push(Asked {
                            socket,
                            query,
                            until_ns: now.saturating_add(ANSWER_WITHIN_NS),
                        });
                    }
                    let mut events = Vec::new();
                    let mut heard = false;
                    asked.retain(|one| {
                        // (What is no answer is passed over, but not for
                        // ever in one turn.)
                        for _ in 0..64 {
                            let Ok(length) = one.socket.recv(&mut buf) else {
                                break;
                            };
                            heard = true;
                            let Ok((message, skipped)) =
                                Message::parse_counting_skipped(&buf[..length])
                            else {
                                continue;
                            };
                            let own = one.query[..2] == message.id.to_be_bytes();
                            if !own || !message.response {
                                continue;
                            }
                            if message.truncated {
                                // Too long for UDP: the same question again,
                                // over TCP. A cut-short answer need not
                                // repeat the question.
                                if over_tcp.is_none() {
                                    over_tcp = ask_aside(to, one.query.clone());
                                    browser.asks_over_tcp(message.id, now);
                                }
                                return false;
                            }
                            if browser.answered(&message, now).is_some() {
                                let whole = skipped == 0;
                                events.extend(browser.handle(&message, whole, *to.ip(), now));
                                return false;
                            }
                        }
                        now < one.until_ns
                    });
                    if !heard {
                        std::thread::sleep(ANSWER_LOOK);
                    }
                    match over_tcp.as_ref().map(mpsc::Receiver::try_recv) {
                        Some(Ok(answer)) => {
                            events.extend(browser.handle_packet(&answer, *to.ip(), now));
                            over_tcp = None;
                        }
                        Some(Err(mpsc::TryRecvError::Disconnected)) => over_tcp = None,
                        Some(Err(mpsc::TryRecvError::Empty)) | None => {}
                    }
                    events.extend(browser.expire(now));
                    for event in events {
                        sessions.take(event, Vec::new(), now);
                    }
                    fetcher.run(&mut sessions, now);
                }
            })?;
        Ok(RavennaBrowser { events, stop })
    }

    /// The next thing that happened, if anything has. Never waits.
    pub fn next_event(&self) -> Option<RavennaEvent> {
        self.events.try_recv().ok()
    }
}

/// A question that was sent, and the socket its answer comes to.
struct Asked {
    socket: UdpSocket,
    query: Vec<u8>,
    until_ns: i64,
}

/// How often the sockets of open questions are looked at.
const ANSWER_LOOK: Duration = Duration::from_millis(10);

/// A socket for one question: on a port the system picks, and connected, so
/// that it hears that server alone.
fn question_socket(server: SocketAddrV4) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // A server not listening answers with an ICMP port-unreachable,
    // which Windows would report on the next read.
    net::ignore_port_unreachable(&socket2::SockRef::from(&socket));
    socket.connect(server)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Asks over TCP, on a thread of its own.
fn ask_aside(server: SocketAddrV4, query: Vec<u8>) -> Option<mpsc::Receiver<Vec<u8>>> {
    let (give, take) = mpsc::sync_channel(1);
    let asking = std::thread::Builder::new()
        .name("ravenna-dns-tcp".into())
        .spawn(move || {
            if let Ok(answer) = ask_over_tcp(server, &query, TCP_TIMEOUT) {
                let _ = give.send(answer);
            }
        });
    asking.is_ok().then_some(take)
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

/// Whether a fetch that discovery asks for may connect to `address` at
/// all: never to an unspecified ("this network", 0/8), loopback,
/// multicast, broadcast or reserved (240/4) address. A session found
/// through a DNS server is fetched only from an address that passes this
/// and is not one of this host's own.
fn may_fetch_from(address: Ipv4Addr) -> bool {
    let first = address.octets()[0];
    !(first == 0 || address.is_loopback() || address.is_multicast() || first >= 240)
}

/// This host's IPv4 addresses, on every interface: a fetch that
/// discovery asks for never goes to one (it would reach this host's own
/// services), unless loopback itself is browsed. `None` if they cannot
/// be listed: then the list read before is kept.
fn own_addresses() -> Option<Vec<Ipv4Addr>> {
    driver::list_interfaces()
        .ok()
        .map(|interfaces| interfaces.iter().flat_map(|i| i.ipv4()).collect())
}

/// Whether two lists hold the same addresses, in whatever order.
fn same_addresses(one: &[Ipv4Addr], other: &[Ipv4Addr]) -> bool {
    let (mut one, mut other) = (one.to_vec(), other.to_vec());
    one.sort_unstable();
    other.sort_unstable();
    one == other
}

/// How often the list of this host's own addresses is read again.
const OWN_ADDRESSES_EVERY_NS: i64 = 30 * SECOND_NS;

/// The addresses a host's description may be tried at, in order, at most
/// [`MAX_LISTED`]. A forged multicast DNS answer can name any address, so
/// only addresses on the link the answer was heard on are taken:
///
/// - those on a subnet of the interface browsed (`on`, addresses and
///   netmasks), but not the subnet's own (network or broadcast) address;
/// - then link-local ones (169.254/16 but its first and last 256, which
///   RFC 3927 reserves), which are on every link.
///
/// None that [`may_fetch_from`] refuses, and none of this host's own
/// addresses (`own`, on any interface), except when the interface
/// browsed is loopback itself: then loopback addresses on it are taken.
/// Within each kind, as listed. The browser lists a host's addresses in
/// ascending order, so without this a device with a link-local address
/// beside its routable one would be tried at the link-local one first.
/// (The browser's events do not carry the address an answer came from,
/// which the old browser used.)
fn candidates(
    addresses: &[IpAddr],
    on: &[(Ipv4Addr, Ipv4Addr)],
    own: &[Ipv4Addr],
) -> Vec<Ipv4Addr> {
    let on_subnet = |a: Ipv4Addr| {
        on.iter().any(|(mine, mask)| {
            let mask = u32::from(*mask);
            let (a, mine) = (u32::from(a), u32::from(*mine));
            // A /31 or /32 has no network or broadcast address.
            let ends = mask < 0xffff_fffe && (a & !mask == 0 || a & !mask == !mask);
            mask != 0 && mine & mask == a & mask && !ends
        })
    };
    let loopback_browsed = on.iter().any(|(mine, _)| mine.is_loopback());
    let link_local = |a: Ipv4Addr| a.is_link_local() && !matches!(a.octets()[2], 0 | 255);
    let mut found: Vec<Ipv4Addr> = addresses
        .iter()
        .filter_map(|a| match a {
            IpAddr::V4(v4) => Some(*v4),
            IpAddr::V6(_) => None,
        })
        .filter(|&a| {
            let here = on_subnet(a);
            if loopback_browsed {
                return here && a.is_loopback();
            }
            (here || link_local(a)) && may_fetch_from(a) && !own.contains(&a)
        })
        .collect();
    found.sort_by_key(|a| !on_subnet(*a));
    found.truncate(MAX_LISTED);
    found
}

/// What was last reported found of each instance, per interface: its
/// address and port.
type Reported = HashMap<(IfIndex, anyway_dns::Name), (Ipv4Addr, u16)>;

/// A DNS-SD browser's event as the sessions found and lost that
/// [`Browser`] reports, each found one with the addresses to try its
/// description at ([`candidates`]): a session is found at the first of
/// them, found again when its port changes, and lost at its old address
/// (and found at the new) when that changes.
fn session_events(
    event: DnsSdEvent,
    on: &[(Ipv4Addr, Ipv4Addr)],
    own: &[Ipv4Addr],
    reported: &mut Reported,
) -> Vec<(BrowseEvent, Vec<Ipv4Addr>)> {
    match event {
        DnsSdEvent::Found(info) | DnsSdEvent::Updated(info) => {
            let tries = candidates(&info.addresses, on, own);
            // Port 0 is no server's.
            let (Some(&address), false) = (tries.first(), info.port == 0) else {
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

/// Fetches a description from one address within a time: the SDP and its
/// streams, or `None`.
type Describe = Arc<dyn Fn(Ipv4Addr, u16, &str, Duration) -> Option<Described> + Send + Sync>;

/// A description fetched: the SDP and its streams.
type Described = (String, Vec<StreamInfo>);

/// What a fetch found: the address that answered, and its description.
type Fetched = Option<(Ipv4Addr, String, Vec<StreamInfo>)>;

/// The description of a session at `address:port` over RTSP, if it
/// offers a stream (or says why one is left out).
fn describe_session(
    address: Ipv4Addr,
    port: u16,
    name: &str,
    timeout: Duration,
) -> Option<Described> {
    let sdp = describe(address, port, name, timeout).ok()?;
    let parsed = Sdp::parse(&sdp).ok()?;
    let streams = parsed.streams();
    // One whose streams are all over a limit is still reported, so that
    // it is said.
    (!streams.is_empty() || !parsed.left_out().is_empty()).then_some((sdp, streams))
}

/// One attempt at a session's description, given out by
/// [`Sessions::start_due`].
struct Fetch {
    id: u64,
    session: FoundSession,
    /// Never empty, at most [`MAX_CANDIDATES`].
    candidates: Vec<Ipv4Addr>,
}

impl Fetch {
    /// Tries its addresses at once, each on a thread of its own and each
    /// for the whole of `budget`, so the attempt keeps to `budget` and no
    /// address has less than it. The first in order that answers is taken.
    fn run(
        &self,
        describe: &(dyn Fn(Ipv4Addr, u16, &str, Duration) -> Option<Described> + Sync),
        budget: Duration,
    ) -> Fetched {
        let (port, name) = (self.session.port, self.session.name.as_str());
        let at = |address: Ipv4Addr| {
            describe(address, port, name, budget).map(|(sdp, streams)| (address, sdp, streams))
        };
        if let [address] = self.candidates[..] {
            return at(address);
        }
        std::thread::scope(|scope| {
            let tries: Vec<_> = (self.candidates.iter())
                .map(|&address| {
                    std::thread::Builder::new()
                        .name("ravenna-describe".into())
                        .spawn_scoped(scope, move || at(address))
                })
                .collect();
            let mut found = None;
            for answer in tries {
                // A thread that could not start is an address not tried.
                let answer = answer.ok().and_then(|t| t.join().ok()).flatten();
                found = found.or(answer);
            }
            found
        })
    }
}

/// Runs [`Sessions`]'s fetches, each on a thread of its own, and hands
/// back what they found.
struct Fetcher {
    describe: Describe,
    done: mpsc::Sender<(u64, Fetched)>,
    finished: mpsc::Receiver<(u64, Fetched)>,
}

impl Fetcher {
    fn new(describe: Describe) -> Self {
        let (done, finished) = mpsc::channel();
        Fetcher {
            describe,
            done,
            finished,
        }
    }

    /// Hands `sessions` what the fetches that ended found, then starts
    /// those due.
    fn run(&self, sessions: &mut Sessions, now: i64) {
        while let Ok((id, fetched)) = self.finished.try_recv() {
            sessions.finished(id, fetched, now);
        }
        for fetch in sessions.start_due(now) {
            let id = fetch.id;
            let describe = self.describe.clone();
            let done = self.done.clone();
            let started = std::thread::Builder::new()
                .name("ravenna-describe".into())
                .spawn(move || {
                    let _ = done.send((fetch.id, fetch.run(&*describe, DESCRIBE_TIMEOUT)));
                });
            if started.is_err() {
                sessions.finished(id, None, now);
            }
        }
    }
}

/// A session waiting for its description.
struct Pending {
    /// As found: its address is the one it is known and lost by.
    session: FoundSession,
    /// The addresses it may be tried at, in order: never empty, at most
    /// [`MAX_LISTED`].
    candidates: Vec<Ipv4Addr>,
    /// Where in `candidates` the next attempt starts: each failed attempt
    /// moves on by [`MAX_CANDIDATES`], so every address is tried in turn.
    next_candidate: usize,
    due: i64,
    /// Breaks ties between sessions due at once: the one queued first goes
    /// first.
    order: u64,
    tries: u32,
    /// The fetch under way for it, if any, and the port it asked at.
    fetching: Option<(u64, u16)>,
}

/// A session withdrawn while waiting for its description, remembered so
/// that listing it again restores it as it was.
struct Remembered {
    pending: Pending,
    /// When it is forgotten.
    until: i64,
}

/// The sessions found, whose descriptions are fetched and reported.
///
/// Fetches run [`FETCHES_AT_ONCE`] at a time. Each attempt tries at most
/// [`MAX_CANDIDATES`] of a session's addresses at once, each for the
/// whole of [`DESCRIBE_TIMEOUT`]; the next attempt tries the next ones.
/// A session is fetched when it is due, the one due longest first; one
/// that fails waits 1, 2, 4 and 8 s before its next try, and is left
/// after [`DESCRIBE_TRIES`]. Found again, changed or not, it keeps its
/// place and its tries. Withdrawn and listed again within
/// [`REMEMBER_NS`] it comes back as it was (at most [`MAX_REMEMBERED`]
/// are remembered); otherwise it goes behind every session already due.
///
/// So a session due at some moment waits only for the sessions waiting
/// or remembered then that were due before it, at most
/// `held + MAX_REMEMBERED - 1`, and for the fetches under way: it is
/// described within `2 + ceil((held + MAX_REMEMBERED - 1) /
/// FETCHES_AT_ONCE)` rounds of [`DESCRIBE_TIMEOUT`] (plus [`EVENT_WAIT`]
/// each, the loop's step), however many of the others never answer. With
/// the multicast DNS browser's 256 sessions that is 22 rounds, about 45 s;
/// with a DNS server's [`MAX_PENDING`], 70 rounds, about 144 s. This
/// holds while the session's own records are not forged.
struct Sessions {
    sender: mpsc::Sender<RavennaEvent>,
    pending: Vec<Pending>,
    remembered: VecDeque<Remembered>,
    /// Reported added: name, the address found at, the address
    /// described at (the one reported).
    announced: Vec<(String, Ipv4Addr, Ipv4Addr)>,
    /// Fetches under way, including those whose session has since gone:
    /// each holds a thread until it ends.
    fetching: usize,
    next_order: u64,
    next_id: u64,
    /// Sessions left out because [`MAX_PENDING`] were waiting.
    dropped: u64,
    /// This host's own addresses ([`own_addresses`]): never fetched from,
    /// unless `loopback_browsed`.
    own: Vec<Ipv4Addr>,
    /// Loopback is the interface browsed: its addresses are the link's.
    loopback_browsed: bool,
}

impl Sessions {
    fn new(sender: mpsc::Sender<RavennaEvent>) -> Self {
        Sessions {
            sender,
            pending: Vec::new(),
            remembered: VecDeque::new(),
            announced: Vec::new(),
            fetching: 0,
            next_order: 0,
            next_id: 0,
            dropped: 0,
            own: Vec::new(),
            loopback_browsed: false,
        }
    }

    /// Takes this host's own addresses as read again; `None` (they could
    /// not be read) keeps those read before. Sessions already waiting are
    /// held to a new list by [`Sessions::start_due`].
    fn refresh_own(&mut self, own: Option<Vec<Ipv4Addr>>) {
        if let Some(own) = own {
            self.own = own;
        }
    }

    fn order(&mut self) -> u64 {
        self.next_order += 1;
        self.next_order
    }

    /// `candidates`: for a found session, the addresses to try its
    /// description at, in order; empty for its found address alone, if
    /// [`may_fetch_from`] allows it. This host's own addresses are left
    /// out either way.
    fn take(&mut self, event: BrowseEvent, mut candidates: Vec<Ipv4Addr>, now: i64) {
        self.remembered.retain(|r| r.until > now);
        match event {
            BrowseEvent::Found(session) => {
                if candidates.is_empty() && may_fetch_from(session.address) {
                    candidates.push(session.address);
                }
                if !self.loopback_browsed {
                    candidates.retain(|a| !self.own.contains(a));
                }
                candidates.truncate(MAX_LISTED);
                if candidates.is_empty() || session.port == 0 {
                    return;
                }
                let full = self.pending.len() >= MAX_PENDING;
                let held = (self.pending.iter_mut()).find(|p| {
                    p.session.name == session.name && p.session.address == session.address
                });
                if let Some(p) = held {
                    // Heard again, changed or not: it keeps its place, its
                    // tries and any fetch under way, which the next
                    // attempt follows.
                    if !same_addresses(&p.candidates, &candidates) {
                        p.next_candidate = 0;
                    }
                    p.session = session;
                    p.candidates = candidates;
                    return;
                }
                if full {
                    self.dropped += 1;
                    return;
                }
                // Listed again soon after it was withdrawn: as it was.
                let again = (self.remembered.iter()).position(|r| {
                    r.pending.session.name == session.name
                        && same_addresses(&r.pending.candidates, &candidates)
                });
                let pending = match again.and_then(|at| self.remembered.remove(at)) {
                    Some(Remembered { mut pending, .. }) => {
                        pending.session = session;
                        pending.candidates = candidates;
                        pending
                    }
                    None => Pending {
                        session,
                        candidates,
                        next_candidate: 0,
                        due: now,
                        order: self.order(),
                        tries: 0,
                        fetching: None,
                    },
                };
                self.pending.push(pending);
            }
            BrowseEvent::Lost { name, address } => {
                let mut at = 0;
                while at < self.pending.len() {
                    let p = &self.pending[at];
                    if p.session.name != name || p.session.address != address {
                        at += 1;
                        continue;
                    }
                    let pending = self.pending.remove(at);
                    if self.remembered.len() >= MAX_REMEMBERED {
                        self.remembered.pop_front();
                    }
                    self.remembered.push_back(Remembered {
                        pending,
                        until: now + REMEMBER_NS,
                    });
                }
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

    /// The fetches to start now: of the sessions due and not being
    /// fetched, those due longest, as many as there are free places.
    fn start_due(&mut self, now: i64) -> Vec<Fetch> {
        // This host's addresses may have changed since a session was
        // queued: none of them is tried, and a session with no other is
        // left (once no fetch for it is under way).
        if !self.loopback_browsed && !self.own.is_empty() {
            let own = &self.own;
            for pending in &mut self.pending {
                let before = pending.candidates.len();
                pending.candidates.retain(|a| !own.contains(a));
                if pending.candidates.len() != before {
                    pending.next_candidate = 0;
                }
            }
            (self.pending).retain(|p| !p.candidates.is_empty() || p.fetching.is_some());
        }
        let free = FETCHES_AT_ONCE.saturating_sub(self.fetching);
        if free == 0 {
            return Vec::new();
        }
        let mut due: Vec<usize> = (0..self.pending.len())
            .filter(|&at| {
                let p = &self.pending[at];
                p.fetching.is_none() && p.due <= now && !p.candidates.is_empty()
            })
            .collect();
        due.sort_unstable_by_key(|&at| (self.pending[at].due, self.pending[at].order));
        due.truncate(free);
        let mut fetches = Vec::with_capacity(due.len());
        for at in due {
            self.next_id += 1;
            self.fetching += 1;
            let pending = &mut self.pending[at];
            pending.fetching = Some((self.next_id, pending.session.port));
            let listed = pending.candidates.len();
            let candidates = (0..MAX_CANDIDATES.min(listed))
                .map(|n| pending.candidates[(pending.next_candidate + n) % listed])
                .collect();
            fetches.push(Fetch {
                id: self.next_id,
                session: pending.session.clone(),
                candidates,
            });
        }
        fetches
    }

    /// A fetch [`Sessions::start_due`] gave out has ended with `fetched`.
    fn finished(&mut self, id: u64, fetched: Fetched, now: i64) {
        self.fetching = self.fetching.saturating_sub(1);
        let mine = |p: &Pending| p.fetching.is_some_and(|(f, _)| f == id);
        // Withdrawn meanwhile: the attempt counts as failed, so that a
        // session withdrawn and listed again cannot be fetched again and
        // again from its old place.
        if let Some(at) = self.remembered.iter().position(|r| mine(&r.pending)) {
            let order = self.order();
            let pending = &mut self.remembered[at].pending;
            if pending.tries + 1 < DESCRIBE_TRIES {
                pending.due = now + (SECOND_NS << pending.tries);
                pending.tries += 1;
                pending.fetching = None;
                pending.order = order;
                pending.next_candidate += MAX_CANDIDATES;
            } else {
                self.remembered.remove(at);
            }
            return;
        }
        let Some(index) = self.pending.iter().position(mine) else {
            return;
        };
        match fetched {
            Some((described, sdp, streams)) => {
                let pending = self.pending.remove(index);
                let port = pending
                    .fetching
                    .map_or(pending.session.port, |(_, port)| port);
                let session = pending.session;
                self.announced
                    .retain(|(n, found, _)| !(*n == session.name && *found == session.address));
                self.announced
                    .push((session.name.clone(), session.address, described));
                let left_out = Sdp::parse(&sdp).map_or_else(|_| Vec::new(), |s| s.left_out());
                let _ = self.sender.send(RavennaEvent::Added(RavennaSession {
                    name: session.name,
                    address: described,
                    port,
                    sdp,
                    streams,
                    left_out,
                }));
            }
            None if self.pending[index].tries + 1 < DESCRIBE_TRIES => {
                let order = self.order();
                let pending = &mut self.pending[index];
                pending.due = now + (SECOND_NS << pending.tries);
                pending.tries += 1;
                pending.fetching = None;
                pending.order = order;
                pending.next_candidate += MAX_CANDIDATES;
            }
            None => {
                self.pending.remove(index);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream_proto::dns::Record;
    use std::net::TcpListener;

    #[test]
    fn debug_output_leaves_out_inline_keys() {
        let key = "d0RmdmcmVCspeEc3QGZiNWpVLFJhQX1cfHAwJSoj";
        let session = RavennaSession {
            name: "x".into(),
            address: Ipv4Addr::new(192, 0, 2, 1),
            port: 554,
            sdp: format!(
                "v=0\r\no=- 9 1 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\n\
                 m=audio 5004 RTP/SAVP 97\r\n\
                 a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key}\r\n"
            ),
            streams: Vec::new(),
            left_out: Vec::new(),
        };
        for shown in [format!("{session:?}"), format!("{session:#?}")] {
            assert!(!shown.contains(key), "{shown}");
            assert!(shown.contains("inline:<redacted>"), "{shown}");
        }
        let event = RavennaEvent::Added(session);
        assert!(!format!("{event:#?}").contains(key));
    }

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
        // A whole list without it, the answer to the next question, still
        // loses it.
        let empty = list(&browser.poll(62 * SECOND_NS), vec![]);
        assert_eq!(browser.handle_packet(&empty, DEVICE, 62 * SECOND_NS), []);
        assert!(browser.entries.is_empty());
    }

    #[test]
    fn only_the_answer_to_an_open_question_is_taken_from_a_dns_server() {
        // The questions were numbered 1, 2, 3, and of an answer about a
        // service or an address the number was not looked at: whoever sent a
        // packet in the server's name to the right port was believed.
        let sessions = Name::new("_ravenna_session._sub._rtsp._tcp.example.com");
        let instance = Name::instance("Mix", &Name::new("_rtsp._tcp.example.com"));
        let host = Name::new("desk.example.com");
        let answer = |query: &[u8], change: &dyn Fn(&mut Message)| {
            let mut m = Message::parse(query).unwrap();
            m.response = true;
            m.recursion_desired = false;
            m.udp_payload_size = None;
            let srv = RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 8554,
                target: host.clone(),
            };
            m.records = vec![
                record(&sessions, 60, RecordData::Ptr(instance.clone())),
                record(&instance, 60, srv),
                record(&host, 60, RecordData::A(DEVICE)),
            ];
            change(&mut m);
            m.write().unwrap()
        };
        let mut browser = Browser::in_domain("example.com");
        let asked = browser.poll(0);
        // Another number, another question, another type, no question at
        // all: nothing is taken.
        let other = Name::new("_other._tcp.example.com");
        for change in [
            &(|m: &mut Message| m.id = m.id.wrapping_add(1)) as &dyn Fn(&mut Message),
            &|m| m.questions[0].name = other.clone(),
            &|m| m.questions[0].record_type = dns::TYPE_SRV,
            &|m| m.questions.clear(),
            &|m| m.response = false,
        ] {
            let forged = answer(&asked[0], change);
            assert_eq!(browser.handle_packet(&forged, DEVICE, 1), []);
            assert!(browser.is_empty());
        }
        // The answer is, about what was asked and nothing else: the service
        // and the address that came with the list are asked for. Once: the
        // same again, saying otherwise, is not.
        let good = answer(&asked[0], &|_| ());
        assert_eq!(browser.handle_packet(&good, DEVICE, 1), []);
        assert_eq!(browser.len(), 1);
        let empty = answer(&asked[0], &|m| m.records.clear());
        assert_eq!(browser.handle_packet(&empty, DEVICE, 1), []);
        assert_eq!(browser.len(), 1);
        // Nor is one that comes long after its question.
        let asked = browser.poll(2 * SECOND_NS);
        let empty = answer(&asked[0], &|m| m.records.clear());
        assert_eq!(browser.handle_packet(&empty, DEVICE, 20 * SECOND_NS), []);
        assert_eq!(browser.len(), 1);
    }

    #[test]
    fn an_answer_is_believed_only_about_what_was_asked() {
        // The answer about "Other" said where "Mix" is, and listed a session
        // that the list does not have: both were taken.
        let rtsp = Name::new("_rtsp._tcp.example.com");
        let sessions = Name::new("_ravenna_session._sub._rtsp._tcp.example.com");
        let (mix, other) = (Name::instance("Mix", &rtsp), Name::instance("Other", &rtsp));
        let (desk, evil) = (Name::new("desk.example.com"), Name::new("evil.example.net"));
        let forger = Ipv4Addr::new(192, 0, 2, 66);
        let ptr = |to: &Name| record(&sessions, 60, RecordData::Ptr(to.clone()));
        let srv = |of: &Name, target: &Name| {
            let data = RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 8554,
                target: target.clone(),
            };
            record(of, 60, data)
        };
        let a = |host: &Name, to| record(host, 60, RecordData::A(to));
        // Answers the open question about `name`.
        fn give(
            b: &mut Browser,
            sent: &[Vec<u8>],
            name: &Name,
            records: Vec<Record>,
        ) -> Vec<BrowseEvent> {
            let sent = sent.iter().map(|m| Message::parse(m).unwrap());
            let mut m = { sent }
                .find(|m| m.questions[0].name == *name)
                .expect("asked");
            (m.response, m.udp_payload_size, m.records) = (true, None, records);
            b.handle_packet(&m.write().unwrap(), DEVICE, 1)
        }
        let mut b = Browser::in_domain("example.com");
        let first = b.poll(0);
        give(&mut b, &first, &sessions, vec![ptr(&mix), ptr(&other)]);
        let next = b.poll(1);
        assert_eq!(next.len(), 2);
        give(&mut b, &next, &mix, vec![srv(&mix, &desk)]);
        let hosts = b.poll(SECOND_NS);
        assert!(asked(&hosts).contains(&(desk.to_string(), dns::TYPE_A)));
        assert_eq!(
            give(&mut b, &hosts, &desk, vec![a(&desk, DEVICE)]),
            [found("Mix", 8554)]
        );
        let worse = Name::new("worse.example.net");
        let never = Name::instance("Never listed", &rtsp);
        let more = vec![
            srv(&other, &evil),
            ptr(&never),
            srv(&mix, &worse),
            srv(&never, &evil),
            a(&evil, forger),
            a(&worse, forger),
            a(&desk, forger),
        ];
        assert_eq!(give(&mut b, &next, &other, more), []);
        assert_eq!(b.len(), 2);
        // Where "Other" is, is asked for by itself, and "Mix" stays.
        let hosts = b.poll(3 * SECOND_NS);
        assert!(asked(&hosts).contains(&(evil.to_string(), dns::TYPE_A)));
        let others = [&mix, &worse, &never].map(|n| n.to_string());
        assert!(!asked(&hosts).iter().any(|(n, _)| others.contains(n)));
    }

    /// Asks a DNS server through `Browser` until `until_ns`, in steps of
    /// 10 ms, each answered at the next; `answer` gives the records.
    fn run_server(
        until_ns: i64,
        answer: &dyn Fn(&Name, u16) -> Option<Vec<Record>>,
    ) -> Vec<(i64, BrowseEvent)> {
        let mut b = Browser::in_domain("example.com");
        let mut events = Vec::new();
        let mut asked: Vec<Vec<u8>> = Vec::new();
        for now in (0..until_ns).step_by(10_000_000) {
            for query in std::mem::take(&mut asked) {
                let mut m = Message::parse(&query).unwrap();
                let (name, kind) = (m.questions[0].name.clone(), m.questions[0].record_type);
                let Some(records) = answer(&name, kind) else {
                    continue;
                };
                (m.response, m.udp_payload_size, m.records) = (true, None, records);
                let new = b.handle_packet(&m.write().unwrap(), DEVICE, now);
                events.extend(new.into_iter().map(|e| (now, e)));
            }
            asked = b.poll(now);
        }
        events
    }

    /// One session's records, as a DNS server gives them.
    fn zone(label: &str, ttl: u32) -> Vec<Record> {
        let instance = Name::instance(label, &Name::new("_rtsp._tcp.example.com"));
        let host = Name::new("desk.example.com");
        let sessions = Name::new("_ravenna_session._sub._rtsp._tcp.example.com");
        let srv = RecordData::Srv {
            priority: 0,
            weight: 0,
            port: 8554,
            target: host.clone(),
        };
        vec![
            record(&sessions, ttl, RecordData::Ptr(instance.clone())),
            record(&instance, ttl, srv),
            record(&host, ttl, RecordData::A(DEVICE)),
        ]
    }

    #[test]
    fn a_dns_servers_records_that_live_for_no_time_are_no_goodbye() {
        // dnsmasq as it comes: found, and not lost at the next questions.
        let zone = zone("Mix", 0);
        let events = run_server(200 * SECOND_NS, &|name, _| {
            Some(zone.iter().filter(|r| r.name == *name).cloned().collect())
        });
        let events: Vec<_> = events.into_iter().map(|(_, e)| e).collect();
        assert_eq!(events, [found("Mix", 8554)]);
        // It leaves the list: lost, as always.
        let asked = std::cell::Cell::new(0);
        let events = run_server(200 * SECOND_NS, &|name, kind| {
            asked.set(asked.get() + i32::from(kind == dns::TYPE_PTR));
            let there = kind != dns::TYPE_PTR || asked.get() < 3;
            let of = zone.iter().filter(|r| there && r.name == *name);
            Some(of.cloned().collect())
        });
        let events: Vec<_> = events.into_iter().map(|(_, e)| e).collect();
        assert_eq!(events, [found("Mix", 8554), lost("Mix")]);
    }

    /// The order in which a DNS server is asked, for any mix of sessions: each
    /// name that is listed is asked about within a time that follows from how
    /// many there are, and so is each host. (Three orders before this one kept
    /// a session out for ever, each in a mix that nobody had thought of.)
    #[test]
    fn every_name_is_asked_about_in_time_whatever_the_others_are() {
        const STEP: i64 = SECOND_NS / 5;
        let sessions = Name::new("_ravenna_session._sub._rtsp._tcp.example.com");
        let parent = Name::new("_rtsp._tcp.example.com");
        let mut worst = (0, 0);
        for seed in crate::seeds::seeds(1, 16) {
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut below = |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 20) % n
            };
            let most = match seed % 8 {
                0 => MAX_ENTRIES,
                1 | 2 => 40,
                _ => 300,
            };
            // How many in a hundred answer about all, and about the service
            // only; the others are silent. How many change at each list.
            let whole = below(101);
            let half = whole + below(101 - whole);
            let change = [0, 1, 30][below(3) as usize];
            let takes = below(10) as i64 * STEP;
            // Places for this kind: 16, less the list's, by two.
            let turns = (most as i64).div_euclid(7) + 1;
            let bound = turns * (ANSWER_WITHIN_NS + STEP) + SECOND_NS;

            let mut b = Browser::in_domain("example.com");
            let mut names: Vec<u64> = (0..most as u64).collect();
            let mut new = most as u64;
            // Since when each name, and each host, waits for its question.
            let mut waits: std::collections::BTreeMap<String, i64> = Default::default();
            let mut asked: Vec<(i64, Message)> = Vec::new();
            for step in 0..(2 * bound / STEP) {
                let now = step * STEP;
                let (ready, later) = asked.into_iter().partition(|(at, _)| now >= at + takes);
                asked = later;
                for (_, mut m) in ready {
                    let (name, kind) = (m.questions[0].name.clone(), m.questions[0].record_type);
                    let label = name.to_string();
                    let number = |text: &str| {
                        let digits = text.trim_start_matches(|c: char| !c.is_ascii_digit());
                        let end = digits.find('.').unwrap_or(digits.len());
                        digits[..end].parse::<u64>().unwrap()
                    };
                    m.records = match kind {
                        dns::TYPE_PTR => {
                            for _ in 0..change {
                                let at = below(names.len() as u64) as usize;
                                names[at] = new;
                                new += 1;
                            }
                            let is = |n: &u64| format!("s{n}._rtsp._tcp.example.com");
                            let listed: std::collections::BTreeSet<String> =
                                names.iter().map(is).collect();
                            waits.retain(|name, _| name.starts_with('h') || listed.contains(name));
                            let held: std::collections::BTreeSet<String> =
                                b.entries.iter().map(|e| e.instance.to_string()).collect();
                            for n in &names {
                                if !held.contains(&is(n)) {
                                    waits.insert(is(n), now);
                                }
                            }
                            let to = names
                                .iter()
                                .map(|n| Name::instance(&format!("s{n}"), &parent));
                            to.map(|to| record(&sessions, 0, RecordData::Ptr(to)))
                                .collect()
                        }
                        dns::TYPE_SRV if number(&label) * 37 % 100 < half => {
                            let host = format!("h{}.example.com", number(&label));
                            if b.entries.iter().any(|e| e.instance == name) {
                                waits.insert(host.clone(), now);
                            }
                            let data = RecordData::Srv {
                                priority: 0,
                                weight: 0,
                                port: 8554,
                                target: Name::new(&host),
                            };
                            vec![record(&name, 0, data)]
                        }
                        dns::TYPE_A if number(&label) * 37 % 100 < whole => {
                            vec![record(&name, 0, RecordData::A(DEVICE))]
                        }
                        _ => continue,
                    };
                    (m.response, m.udp_payload_size) = (true, None);
                    b.handle(&m, true, DEVICE, now);
                }
                // (A session that is gone has no host to wait for.)
                if step % 50 == 0 {
                    let hosts: std::collections::BTreeSet<String> = (b.entries.iter())
                        .filter_map(|e| Some(e.target.as_ref()?.0.to_string()))
                        .collect();
                    waits.retain(|name, _| name.starts_with('s') || hosts.contains(name));
                }
                for query in b.poll(now) {
                    let m = Message::parse(&query).unwrap();
                    if let Some(since) = waits.remove(&m.questions[0].name.to_string()) {
                        worst = worst.max((now - since, seed));
                    }
                    asked.push((now, m));
                }
                for (name, since) in &waits {
                    // (A host's question waits for its session's next turn: up
                    // to twice the pause that it was asked at.)
                    let bound = bound + i64::from(name.starts_with('h')) * RESOLVE_MAX_NS;
                    assert!(
                        now - since <= bound,
                        "seed {seed}: {name} of {most} waits for {} s, {whole} whole, {half} \
                         answer about the service, {change} change",
                        (now - since) / SECOND_NS
                    );
                }
            }
            // Whoever answers is found, but for those who came last.
            if change == 0 {
                let good = names.iter().filter(|n| *n * 37 % 100 < whole).count();
                let found = b.entries.iter().filter(|e| e.reported.is_some()).count();
                assert_eq!(found, good, "seed {seed}");
            }
        }
        println!(
            "the longest wait: {} s (seed {})",
            worst.0 / SECOND_NS,
            worst.1
        );
    }

    #[test]
    fn dead_names_keep_no_session_out() {
        // Names that nobody answers about at all; and names whose service is
        // answered and whose hosts are silent. The right one is listed after
        // them, 20 s later. (The reviews of 4d6ca675 and 50c465ab: with an
        // order of either kind first, minutes, or never.)
        let good = zone("Mix", 60);
        let list = good[0].name.clone();
        for half_dead in [false, true] {
            let dead: Vec<Record> = (0..400)
                .map(|n| zone(&format!("Dead {n}"), 60).swap_remove(0))
                .collect();
            let lists = std::cell::Cell::new(0);
            let events = run_server(300 * SECOND_NS, &|name, kind| {
                if *name == list {
                    lists.set(lists.get() + 1);
                    let mut all = dead.clone();
                    if lists.get() > 3 {
                        all.push(good[0].clone());
                    }
                    return Some(all);
                }
                let of: Vec<Record> = good.iter().filter(|r| r.name == *name).cloned().collect();
                if of.is_empty() && half_dead && kind == dns::TYPE_SRV {
                    let data = RecordData::Srv {
                        priority: 0,
                        weight: 0,
                        port: 8554,
                        target: Name::new(&format!("silent.{name}")),
                    };
                    return Some(vec![record(name, 60, data)]);
                }
                (!of.is_empty()).then_some(of)
            });
            assert_eq!(events.len(), 1, "{half_dead}: {events:?}");
            let at = events[0].0 / SECOND_NS;
            println!("half dead {half_dead}: after {at} s");
            assert!(at <= 130, "{half_dead}: after {at} s");
        }
    }

    #[test]
    fn one_question_about_a_name_is_open_at_a_time_and_few_in_all() {
        let mut b = Browser::in_domain("example.com");
        let sessions = Name::new("_ravenna_session._sub._rtsp._tcp.example.com");
        let rtsp = Name::new("_rtsp._tcp.example.com");
        let first = b.poll(0);
        let mut list = Message::parse(&first[0]).unwrap();
        (list.response, list.udp_payload_size) = (true, None);
        list.records = (0..40)
            .map(|n| Name::instance(&format!("Mix {n}"), &rtsp))
            .map(|to| record(&sessions, 60, RecordData::Ptr(to)))
            .collect();
        b.handle_packet(&list.write().unwrap(), DEVICE, 1);
        // Nothing is answered: each name again only when the question
        // before has ended, and every one gets its turn.
        let mut open: Vec<(i64, String)> = Vec::new();
        let mut all = std::collections::HashSet::new();
        for tenth in 0..200 {
            let now = tenth * SECOND_NS / 10 + 1;
            open.retain(|(until, _)| *until > now);
            for (name, _) in asked(&b.poll(now)) {
                assert!(!open.iter().any(|(_, n)| *n == name), "{name} twice");
                all.insert(name.clone());
                open.push((now + ANSWER_WITHIN_NS, name));
            }
            assert!(open.len() <= MAX_OPEN);
        }
        assert_eq!(all.len(), 41);
    }

    /// Through the thread that browses: each question comes from a port of
    /// its own, and what others send to it is not heard. Loopback only.
    #[test]
    fn each_question_is_asked_from_a_port_of_its_own() {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let wait = Some(Duration::from_secs(5));
        server.set_read_timeout(wait).unwrap();
        let SocketAddr::V4(at) = server.local_addr().unwrap() else {
            unreachable!()
        };
        let _browser = RavennaBrowser::start_with_server(at, "example.com").unwrap();
        let sessions = Name::new("_ravenna_session._sub._rtsp._tcp.example.com");
        let rtsp = Name::new("_rtsp._tcp.example.com");
        let mut buf = [0u8; 2048];
        let (length, from) = server.recv_from(&mut buf).unwrap();
        let mut list = Message::parse(&buf[..length]).unwrap();
        (list.response, list.udp_payload_size) = (true, None);
        let ptr = |name: &str| {
            let to = Name::instance(name, &rtsp);
            record(&sessions, 60, RecordData::Ptr(to))
        };
        // Right in all but where it comes from: another socket.
        list.records = vec![ptr("Forged")];
        let other = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        other.send_to(&list.write().unwrap(), from).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        list.records = (0..8).map(|n| ptr(&format!("Mix {n}"))).collect();
        server.send_to(&list.write().unwrap(), from).unwrap();
        let mut ports = std::collections::HashSet::from([from.port()]);
        for _ in 0..8 {
            let (length, from) = server.recv_from(&mut buf).unwrap();
            let question = Message::parse(&buf[..length]).unwrap();
            let name = question.questions[0].name.to_string();
            assert!(name.starts_with("Mix"), "{name}");
            ports.insert(from.port());
        }
        assert_eq!(ports.len(), 9);
    }

    #[test]
    fn the_numbers_of_questions_cannot_be_foretold() {
        // No two numbers in a row, nor the same in two browsers.
        let numbers = || {
            let mut browser = Browser::in_domain("example.com");
            let ids = (0..64).flat_map(|n| browser.poll(n * 60 * SECOND_NS));
            let ids = ids.map(|m| Message::parse(&m).unwrap().id);
            ids.collect::<Vec<u16>>()
        };
        let (one, two) = (numbers(), numbers());
        assert_eq!(one.len(), 64);
        assert_ne!(one, two);
        let next = |ids: &[u16]| {
            let pairs = ids.windows(2);
            pairs.filter(|p| p[1] == p[0].wrapping_add(1)).count()
        };
        assert!(next(&one) < 8, "{one:?}");
        let different: std::collections::HashSet<u16> = one.iter().copied().collect();
        assert!(different.len() > 48, "{one:?}");
    }

    #[test]
    fn the_list_is_asked_of_a_dns_server_at_least_every_half_minute() {
        let mut browser = Browser::in_domain("example.com");
        // (Never while the question before is open: two seconds.)
        let mut asked_at = Vec::new();
        for tenth in 0..1_000 {
            let now = tenth * SECOND_NS / 10;
            if !browser.poll(now).is_empty() {
                asked_at.push(now / SECOND_NS);
            }
        }
        assert_eq!(asked_at, [0, 2, 4, 8, 16, 32, 62, 92]);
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
    /// `cargo test -p anyway-stream --release -- --ignored real_dns`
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

    /// What `anyway_dns`'s browser reports, as the sessions found that
    /// RavennaBrowser has always reported.
    #[test]
    fn dns_sd_events_become_sessions_found() {
        let on = [(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(255, 255, 255, 0))];
        let kind = ravenna_sessions();
        let name = anyway_dns::Name::instance("Mix", kind.instance_parent()).unwrap();
        let host = anyway_dns::Name::new("desk.local").unwrap();
        let mut info = anyway_dns::browser::ServiceInfo::new(name, kind, IfIndex(2), host, 8554);
        info.addresses = vec![IpAddr::V4(DEVICE), IpAddr::V4(Ipv4Addr::new(192, 0, 2, 30))];
        let mut reported = HashMap::new();
        let events = |e, reported: &mut Reported| -> Vec<BrowseEvent> {
            session_events(e, &on, &[], reported)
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
    /// browser lists them in (it lists them ascending: 169.254 first). An
    /// address off the link is not tried at all.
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
        assert_eq!(candidates(&listed, &on, &[]), [DEVICE, link_local]);
        // On a link-local interface, link-local addresses are the link's.
        let on_link_local = [(Ipv4Addr::new(169, 254, 9, 9), Ipv4Addr::new(255, 255, 0, 0))];
        assert_eq!(candidates(&listed, &on_link_local, &[]), [link_local]);

        let kind = ravenna_sessions();
        let name = anyway_dns::Name::instance("Mix", kind.instance_parent()).unwrap();
        let host = anyway_dns::Name::new("desk.local").unwrap();
        let mut info = anyway_dns::browser::ServiceInfo::new(name, kind, IfIndex(2), host, 8554);
        info.addresses = vec![IpAddr::V4(link_local), IpAddr::V4(DEVICE)];
        let mut reported = HashMap::new();
        let found_at: Vec<_> = session_events(DnsSdEvent::Found(info), &on, &[], &mut reported);
        assert_eq!(found_at, [(found("Mix", 8554), vec![DEVICE, link_local])]);
    }

    /// Where a discovery-driven fetch may connect: on the link the answer
    /// was heard on, never to this host's loopback (unless loopback is
    /// what is browsed), nor to an unspecified, multicast or broadcast
    /// address, nor port 0; through a DNS server, anywhere but those.
    #[test]
    fn discovery_fetches_only_from_addresses_on_the_link() {
        let on = [(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(255, 255, 255, 0))];
        let refused = [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(127, 9, 9, 9),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(0, 1, 2, 3),
            Ipv4Addr::new(224, 0, 0, 251),
            Ipv4Addr::new(239, 69, 0, 5),
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(240, 0, 0, 1),
            // The subnet's own addresses.
            Ipv4Addr::new(192, 0, 2, 0),
            Ipv4Addr::new(192, 0, 2, 255),
            // Off the link.
            Ipv4Addr::new(198, 51, 100, 7),
            Ipv4Addr::new(203, 0, 113, 1),
            // RFC 3927's reserved ends of 169.254/16.
            Ipv4Addr::new(169, 254, 0, 9),
            Ipv4Addr::new(169, 254, 255, 255),
        ];
        let mut listed: Vec<IpAddr> = refused.into_iter().map(IpAddr::V4).collect();
        let other = Ipv4Addr::new(192, 0, 2, 21);
        listed.extend([IpAddr::V4(DEVICE), IpAddr::V4(other)]);
        assert_eq!(candidates(&listed, &on, &[]), [DEVICE, other]);
        // At most MAX_LISTED addresses, however many are listed.
        let many: Vec<IpAddr> = (2..200)
            .map(|n| IpAddr::V4(Ipv4Addr::new(192, 0, 2, n)))
            .collect();
        assert_eq!(candidates(&many, &on, &[]).len(), MAX_LISTED);
        // A /31 has no subnet broadcast; loopback is taken on loopback.
        let point = [(
            Ipv4Addr::new(192, 0, 2, 0),
            Ipv4Addr::new(255, 255, 255, 254),
        )];
        let both = [IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))];
        assert_eq!(candidates(&both, &point, &[]).len(), 1);
        let loopback = [(Ipv4Addr::LOCALHOST, Ipv4Addr::new(255, 0, 0, 0))];
        let here = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        assert_eq!(candidates(&here, &loopback, &[]), [Ipv4Addr::LOCALHOST]);

        // Port 0 is not a session found.
        let kind = ravenna_sessions();
        let name = anyway_dns::Name::instance("Mix", kind.instance_parent()).unwrap();
        let host = anyway_dns::Name::new("desk.local").unwrap();
        let mut info = anyway_dns::browser::ServiceInfo::new(name, kind, IfIndex(2), host, 0);
        info.addresses = vec![IpAddr::V4(DEVICE)];
        assert!(session_events(DnsSdEvent::Found(info), &on, &[], &mut HashMap::new()).is_empty());

        // Through a DNS server (no candidates): only what may_fetch_from
        // allows is fetched.
        let (sender, _events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        for (n, address) in [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::BROADCAST,
        ]
        .into_iter()
        .chain([Ipv4Addr::new(224, 0, 0, 251)])
        .enumerate()
        {
            let session = FoundSession {
                name: format!("S{n}"),
                address,
                port: 554,
            };
            sessions.take(BrowseEvent::Found(session), Vec::new(), 0);
        }
        sessions.take(found("Port zero", 0), Vec::new(), 0);
        assert!(sessions.start_due(0).is_empty());
        sessions.take(found("Routed", 554), Vec::new(), 0);
        let fetches = sessions.start_due(0);
        assert_eq!(fetches.len(), 1);
        assert_eq!(fetches[0].candidates, [DEVICE]);
    }

    /// The SDP of a stream, for tests.
    fn a_description() -> Described {
        let sdp = "v=0\r\no=- 77 1 IN IP4 192.0.2.21\r\ns=Mix\r\n\
                   c=IN IP4 239.69.0.5/32\r\nt=0 0\r\n\
                   m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n";
        let streams = Sdp::parse(sdp).unwrap().streams();
        (sdp.to_string(), streams)
    }

    /// The first address refuses: the next is tried before the session
    /// waits for another try, and it is reported, and later removed, at
    /// the address that answered. Each has the attempt's whole time.
    #[test]
    fn a_refused_address_is_followed_by_the_next() {
        let tried = std::sync::Mutex::new(Vec::new());
        let other = Ipv4Addr::new(192, 0, 2, 21);
        let (sender, events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        sessions.take(found("Mix", 8554), vec![DEVICE, other], 0);
        let fetches = sessions.start_due(0);
        assert_eq!(fetches.len(), 1);
        let fetched = fetches[0].run(
            &|address, _port, _name, timeout| {
                tried.lock().unwrap().push((address, timeout));
                (address == other).then(a_description)
            },
            DESCRIBE_TIMEOUT,
        );
        let mut tried = tried.into_inner().unwrap();
        tried.sort();
        assert_eq!(
            tried,
            [(DEVICE, DESCRIBE_TIMEOUT), (other, DESCRIBE_TIMEOUT)]
        );
        sessions.finished(fetches[0].id, fetched, 0);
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

    /// One attempt keeps to its time however many addresses are listed:
    /// at most [`MAX_CANDIDATES`] are tried, at once, each for all of it;
    /// the next attempt tries the next ones, until every one has been.
    #[test]
    fn one_attempt_keeps_to_its_time_and_the_next_tries_the_next_addresses() {
        let (sender, _events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        let four: Vec<Ipv4Addr> = (21..25).map(|n| Ipv4Addr::new(192, 0, 2, n)).collect();
        sessions.take(found("Mix", 8554), four.clone(), 0);
        let budget = Duration::from_millis(200);
        let tried = std::sync::Mutex::new(Vec::new());
        let mut now = 0;
        for _ in 0..2 {
            let fetches = sessions.start_due(now);
            assert_eq!(fetches[0].candidates.len(), MAX_CANDIDATES);
            // Each fetch waits until every one of the attempt has started:
            // they can only all have started if they run at once. A fetch
            // run after another would never see the rest begin, and gives
            // up at the bound, which is long enough for a loaded machine
            // and is no part of what is judged.
            let started = (std::sync::Mutex::new(0usize), std::sync::Condvar::new());
            let together = std::sync::atomic::AtomicUsize::new(0);
            let fetched = fetches[0].run(
                &|address, _port, _name, timeout| {
                    tried.lock().unwrap().push((address, timeout));
                    let (count, signal) = &started;
                    let mut count = count.lock().unwrap();
                    *count += 1;
                    signal.notify_all();
                    let (count, waited) = signal
                        .wait_timeout_while(count, Duration::from_secs(10), |n| *n < MAX_CANDIDATES)
                        .unwrap();
                    if !waited.timed_out() && *count == MAX_CANDIDATES {
                        together.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    // An address that never answers.
                    None
                },
                budget,
            );
            // At once, not one after the other.
            assert_eq!(
                together.load(std::sync::atomic::Ordering::SeqCst),
                MAX_CANDIDATES,
                "the fetches of one attempt did not run at once"
            );
            sessions.finished(fetches[0].id, fetched, now);
            now += 10 * SECOND_NS;
        }
        let mut tried = tried.into_inner().unwrap();
        assert!(tried.iter().all(|&(_, given)| given == budget));
        tried.sort();
        let addresses: Vec<Ipv4Addr> = tried.into_iter().map(|(a, _)| a).collect();
        assert_eq!(addresses, four);
    }

    /// This host's own addresses are never fetched from, found over
    /// multicast DNS or through a DNS server, unless loopback is browsed.
    #[test]
    fn this_hosts_own_addresses_are_never_fetched_from() {
        let on = [(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(255, 255, 255, 0))];
        // Its address on the interface browsed, and on another.
        let own = [Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 9)];
        let listed: Vec<IpAddr> = (own.iter().copied())
            .chain([DEVICE])
            .map(IpAddr::V4)
            .collect();
        assert_eq!(candidates(&listed, &on, &own), [DEVICE]);
        let loopback = [(Ipv4Addr::LOCALHOST, Ipv4Addr::new(255, 0, 0, 0))];
        let here = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        assert_eq!(
            candidates(&here, &loopback, &[Ipv4Addr::LOCALHOST]),
            [Ipv4Addr::LOCALHOST]
        );

        let (sender, _events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        sessions.own = own.to_vec();
        let at = |address| {
            BrowseEvent::Found(FoundSession {
                name: format!("At {address}"),
                address,
                port: 554,
            })
        };
        sessions.take(at(own[1]), Vec::new(), 0);
        sessions.take(found("Mix", 554), vec![own[0], DEVICE], 0);
        let fetches = sessions.start_due(0);
        assert_eq!(fetches.len(), 1);
        assert_eq!(fetches[0].candidates, [DEVICE]);
    }

    /// Withdrawn and listed again, a session keeps its tries, its wait
    /// and its place, also while a fetch for it is under way; one whose
    /// fetch ended while it was withdrawn counts that as a failed try.
    #[test]
    fn a_session_withdrawn_and_listed_again_keeps_its_tries_and_place() {
        let (sender, events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        sessions.take(found("Mix", 8554), vec![DEVICE], 0);
        let fetches = sessions.start_due(0);
        sessions.finished(fetches[0].id, None, 0);
        sessions.take(lost("Mix"), Vec::new(), 10);
        sessions.take(found("Mix", 8554), vec![DEVICE], 20);
        // Still waiting its second.
        assert!(sessions.start_due(SECOND_NS - 1).is_empty());
        let fetches = sessions.start_due(SECOND_NS);
        assert_eq!(fetches.len(), 1);
        // Withdrawn and listed again while it is fetched: the fetch counts.
        sessions.take(lost("Mix"), Vec::new(), SECOND_NS + 1);
        sessions.take(found("Mix", 8554), vec![DEVICE], SECOND_NS + 2);
        let (sdp, streams) = a_description();
        sessions.finished(fetches[0].id, Some((DEVICE, sdp, streams)), SECOND_NS + 3);
        assert!(matches!(events.try_recv(), Ok(RavennaEvent::Added(_))));

        // Withdrawn while fetched, the fetch ending meanwhile: a failed try.
        sessions.take(found("Two", 8554), vec![DEVICE], 0);
        let fetches = sessions.start_due(0);
        sessions.take(lost("Two"), Vec::new(), 1);
        sessions.finished(fetches[0].id, None, 2);
        sessions.take(found("Two", 8554), vec![DEVICE], 3);
        assert!(sessions.start_due(SECOND_NS).is_empty());
        assert_eq!(sessions.start_due(SECOND_NS + 2).len(), 1);
        // Forgotten after REMEMBER_NS: new again.
        let later = 2 * REMEMBER_NS;
        sessions.take(found("Three", 8554), vec![DEVICE], later);
        let fetches = sessions.start_due(later);
        sessions.finished(fetches[0].id, None, later);
        sessions.take(lost("Three"), Vec::new(), later);
        sessions.take(found("Three", 8554), vec![DEVICE], later + REMEMBER_NS);
        assert_eq!(sessions.start_due(later + REMEMBER_NS).len(), 1);
    }

    /// A session that cannot be described, heard again as it was, keeps
    /// its tries and its wait; it is left after the last try.
    #[test]
    fn a_session_heard_again_keeps_its_tries() {
        let (sender, _events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        let mut now = 0;
        sessions.take(found("Mix", 8554), vec![DEVICE], now);
        for tries in 0..DESCRIBE_TRIES {
            let fetches = sessions.start_due(now);
            assert_eq!(fetches.len(), 1, "try {tries}");
            // Heard again while it is fetched: the fetch goes on.
            sessions.take(found("Mix", 8554), vec![DEVICE], now);
            sessions.finished(fetches[0].id, None, now);
            if tries + 1 == DESCRIBE_TRIES {
                break;
            }
            // Heard again during its wait: not fetched before it ends.
            sessions.take(found("Mix", 8554), vec![DEVICE], now + 1);
            assert!(sessions
                .start_due(now + (SECOND_NS << tries) - 1)
                .is_empty());
            now += SECOND_NS << tries;
        }
        assert!(sessions.pending.is_empty());
    }

    /// The worst case: as many sessions as the multicast DNS browser
    /// holds, all but one forged, each pointing at addresses that never
    /// answer (each fetch takes all its time). The genuine one, found
    /// last, is still described within the bound [`Sessions`] states,
    /// whether the forger keeps quiet (the slowest case) or re-announces
    /// each fake at a new port every second and withdraws and lists some
    /// again. Simulated time, nothing on the network.
    #[test]
    fn forged_sessions_delay_a_genuine_one_only_so_long() {
        let held: usize = 256;
        let rounds = 2 + ((held + MAX_REMEMBERED - 1).div_ceil(FETCHES_AT_ONCE)) as i64;
        let step = EVENT_WAIT.as_nanos() as i64;
        let budget = DESCRIBE_TIMEOUT.as_nanos() as i64;
        let bound = rounds * (budget + step);
        assert_eq!(rounds, 22);
        assert!(bound <= 46 * SECOND_NS);

        let quiet = described_among_forgeries(held, bound, false);
        let busy = described_among_forgeries(held, bound, true);
        println!(
            "described after {} ms (forger quiet), {} ms (forger busy), bound {} ms",
            quiet / 1_000_000,
            busy / 1_000_000,
            bound / 1_000_000
        );
        // The quiet forger's case is the slowest: the genuine one waits
        // for every forged one found before it.
        assert!(
            quiet >= ((held - 1) / FETCHES_AT_ONCE) as i64 * budget,
            "{quiet}"
        );
    }

    /// When the genuine session among `held - 1` forged ones is described,
    /// in simulated time; fails past `bound`.
    fn described_among_forgeries(held: usize, bound: i64, busy: bool) -> i64 {
        let step = EVENT_WAIT.as_nanos() as i64;
        let budget = DESCRIBE_TIMEOUT.as_nanos() as i64;
        let (sender, events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        let at = |n: usize| Ipv4Addr::new(192, 0, 2, (n % 200) as u8 + 30);
        let fake = |n: usize, port: u16| {
            BrowseEvent::Found(FoundSession {
                name: format!("Fake {n}"),
                address: at(n),
                port,
            })
        };
        let blackholes = |n: usize| vec![at(n), Ipv4Addr::new(169, 254, 7, (n % 200) as u8 + 1)];
        for n in 0..held - 1 {
            sessions.take(fake(n, 9000), blackholes(n), 0);
        }
        sessions.take(found("Genuine", 8554), vec![DEVICE], 0);

        // (ends at, id, found)
        let mut running: Vec<(i64, u64, Fetched)> = Vec::new();
        let mut now = 0;
        loop {
            let (ended, still): (Vec<_>, Vec<_>) = running.into_iter().partition(|r| r.0 <= now);
            running = still;
            for (_, id, fetched) in ended {
                sessions.finished(id, fetched, now);
            }
            if let Ok(event) = events.try_recv() {
                let RavennaEvent::Added(session) = event else {
                    panic!("{event:?}");
                };
                assert_eq!(session.name, "Genuine");
                return now;
            }
            assert!(
                now <= bound,
                "not described within {} ms",
                bound / 1_000_000
            );
            if busy && now % SECOND_NS == 0 && now > 0 {
                let second = (now / SECOND_NS) as usize;
                for n in 0..held - 1 {
                    if n % 10 == second % 10 {
                        let lost = BrowseEvent::Lost {
                            name: format!("Fake {n}"),
                            address: at(n),
                        };
                        sessions.take(lost, Vec::new(), now);
                    }
                    sessions.take(fake(n, 9000 + (second % 7) as u16), blackholes(n), now);
                }
            }
            for fetch in sessions.start_due(now) {
                let (took, fetched) = if fetch.session.name == "Genuine" {
                    let (sdp, streams) = a_description();
                    (SECOND_NS / 100, Some((DEVICE, sdp, streams)))
                } else {
                    (budget, None)
                };
                running.push((now + took, fetch.id, fetched));
            }
            assert!(running.len() <= FETCHES_AT_ONCE);
            assert!(sessions.pending.len() <= held);
            now += step;
        }
    }

    /// A DNS server whose answer is cut short and that then holds its
    /// TCP connection open without answering does not stop the browse
    /// thread: its next question comes on time. Loopback only.
    #[test]
    fn a_stalled_answer_over_tcp_does_not_stop_browsing() {
        // A UDP socket and a TCP listener on one loopback port.
        let (udp, tcp) = loop {
            let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = udp.local_addr().unwrap().port();
            if let Ok(tcp) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
                break (udp, tcp);
            }
        };
        let port = udp.local_addr().unwrap().port();
        let stalling = std::thread::spawn(move || {
            // Holds the connection, unanswered, until the test ends.
            let held = tcp.accept();
            std::thread::sleep(Duration::from_secs(3));
            drop(held);
        });
        let browser = RavennaBrowser::start_with_server(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            "example.com",
        )
        .unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0u8; 2048];
        // The list: two sessions, whose services are asked for.
        let (length, from) = udp.recv_from(&mut buf).unwrap();
        let mut list = Message::parse(&buf[..length]).unwrap();
        (list.response, list.udp_payload_size) = (true, None);
        let rtsp = Name::new("_rtsp._tcp.example.com");
        list.records = ["One", "Two"]
            .map(|name| Name::instance(name, &rtsp))
            .map(|to| record(&list.questions[0].name, 60, RecordData::Ptr(to)))
            .to_vec();
        udp.send_to(&list.write().unwrap(), from).unwrap();
        let (length, from) = udp.recv_from(&mut buf).unwrap();
        // The first question back, as a response cut short.
        let mut cut = buf[..length].to_vec();
        cut[2] |= 0x82;
        udp.send_to(&cut, from).unwrap();
        // The second answered, a little later.
        let (length, from) = udp.recv_from(&mut buf).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let mut service = Message::parse(&buf[..length]).unwrap();
        (service.response, service.udp_payload_size) = (true, None);
        let host = Name::new("desk.example.com");
        let data = RecordData::Srv {
            priority: 0,
            weight: 0,
            port: 8554,
            target: host.clone(),
        };
        service.records = vec![record(&service.questions[0].name, 60, data)];
        udp.send_to(&service.write().unwrap(), from).unwrap();
        let answered = std::time::Instant::now();
        // Where its host is, is asked for within a second.
        let (length, _) = udp.recv_from(&mut buf).unwrap();
        let took = answered.elapsed();
        let next = Message::parse(&buf[..length]).unwrap();
        assert_eq!(next.questions[0].name, host);
        assert!(
            took < Duration::from_millis(1600),
            "next question after {took:?}"
        );
        drop(browser);
        stalling.join().unwrap();
    }

    /// Each browser hashes names with keys of its own, which agree with
    /// name equality (ASCII case ignored).
    #[test]
    fn each_browser_hashes_names_with_its_own_keys() {
        let (one, two) = (Browser::new(), Browser::new());
        let name = Name::new("Stage.Left.local");
        assert_eq!(
            name_key(&one.keys, &name),
            name_key(&one.keys, &Name::new("STAGE.left.LOCAL"))
        );
        assert_ne!(name_key(&one.keys, &name), name_key(&two.keys, &name));
    }

    /// The list of this host's own addresses is kept when it cannot be
    /// read again, and a change to it reaches sessions already waiting.
    #[test]
    fn own_addresses_kept_on_failure_and_applied_to_those_waiting() {
        let (sender, _events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        let mine = Ipv4Addr::new(192, 0, 2, 9);
        sessions.refresh_own(Some(vec![mine]));
        sessions.refresh_own(None);
        assert_eq!(sessions.own, [mine]);

        let other = Ipv4Addr::new(192, 0, 2, 21);
        let lone = Ipv4Addr::new(192, 0, 2, 22);
        sessions.take(found("Mix", 8554), vec![other, DEVICE], 0);
        sessions.take(found("Lone", 8554), vec![lone], 0);
        // This host now holds `other` and `lone`.
        sessions.refresh_own(Some(vec![other, lone]));
        let fetches = sessions.start_due(0);
        assert_eq!(fetches.len(), 1);
        assert_eq!(fetches[0].candidates, [DEVICE]);
        assert_eq!(sessions.pending.len(), 1);
    }

    /// The same addresses in another order do not start the rotation
    /// over; a withdrawn session comes back as it was only with the same
    /// name and addresses.
    #[test]
    fn rotation_and_memory_go_by_the_set_of_addresses() {
        let (sender, _events) = mpsc::channel();
        let mut sessions = Sessions::new(sender);
        let four: Vec<Ipv4Addr> = (21..25).map(|n| Ipv4Addr::new(192, 0, 2, n)).collect();
        sessions.take(found("Mix", 8554), four.clone(), 0);
        let fetches = sessions.start_due(0);
        sessions.finished(fetches[0].id, None, 0);
        let mut reordered = four.clone();
        reordered.reverse();
        sessions.take(found("Mix", 8554), reordered, 1);
        assert_eq!(sessions.pending[0].next_candidate, MAX_CANDIDATES);

        // Withdrawn, then listed again elsewhere: new, due at once.
        sessions.take(lost("Mix"), Vec::new(), 2);
        sessions.take(found("Mix", 8554), vec![DEVICE], 3);
        assert_eq!(sessions.start_due(3).len(), 1);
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
            !text.chars().any(anyway_stream_proto::text::is_hidden),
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

    /// A DNS server that dribbles its answer, a byte at a time, is cut
    /// off at the timeout, which bounds the whole exchange.
    #[test]
    fn a_dns_server_dribbling_its_answer_is_cut_off_at_the_timeout() {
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
            let _ = stream.write_all(&64u16.to_be_bytes());
            for _ in 0..64 {
                std::thread::sleep(Duration::from_millis(100));
                if stream.write_all(&[0]).is_err() {
                    return;
                }
            }
        });
        let began = std::time::Instant::now();
        let error = ask_over_tcp(server, b"question", Duration::from_millis(300)).unwrap_err();
        let took = began.elapsed();
        assert!(took < Duration::from_millis(900), "took {took:?}: {error}");
        assert!(net::is_timeout(&error), "{error}");
        serving.join().unwrap();
    }

    /// A response sent a byte a read, with a head as long as is accepted,
    /// is read in time proportional to its length: each read does not
    /// look through all that came before.
    #[test]
    fn a_long_head_read_a_byte_at_a_time_costs_little() {
        let mut whole = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nX-Pad: ".to_vec();
        whole.resize(MAX_RESPONSE - 64, b'a');
        whole.extend_from_slice(b"\r\nContent-Length: 3\r\n\r\nv=0");
        let mut at = 0;
        let began = std::time::Instant::now();
        let response = read_response(|chunk| {
            let Some(&byte) = whole.get(at) else {
                return Ok(0);
            };
            chunk[0] = byte;
            at += 1;
            Ok(1)
        })
        .unwrap();
        let took = began.elapsed();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"v=0");
        // Looking through all that came before at each read took tens of
        // seconds here; a single pass takes milliseconds.
        assert!(took < Duration::from_secs(1), "took {took:?}");

        // The body's length is checked against the limit once the head
        // is in, and cut-up heads are read as whole ones.
        let too_long = b"RTSP/1.0 200 OK\r\nContent-Length: 70000\r\n\r\n";
        let mut fed = &too_long[..];
        let error = read_response(|chunk| fed.read(chunk)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        for cut in 1..20 {
            let whole = b"RTSP/1.0 200 OK\r\ncontent-length:  2 \r\n\r\nv=";
            let mut pieces = whole.chunks(cut);
            let response = read_response(|chunk| {
                let piece = pieces.next().unwrap_or(&[]);
                chunk[..piece.len()].copy_from_slice(piece);
                Ok(piece.len())
            })
            .unwrap();
            assert_eq!(response.body, b"v=", "cut {cut}");
        }
        let mut fed = &b"HTTP/1.1 200 OK\r\n\r\n"[..];
        assert!(read_response(|chunk| fed.read(chunk)).is_err());
    }

    /// One message of about a thousand records costs about records plus
    /// sessions held, not records times sessions: with all of
    /// [`MAX_ENTRIES`] held it costs not much more than with 64.
    #[test]
    fn many_records_with_many_sessions_held_cost_little() {
        // A browser holding `held` sessions, each at a host of its own,
        // and a message moving 340 sessions, held or not, to another port
        // and address.
        let setup = |held: usize| {
            let mut browser = Browser::new();
            let devices: Vec<Device> = (0..MAX_ENTRIES)
                .map(|n| {
                    let mut device = Device::new(&format!("S{n}"));
                    device.host = Name::new(&format!("h{n}.local"));
                    device
                })
                .collect();
            for (n, device) in devices.iter().take(held).enumerate() {
                let address = Ipv4Addr::new(198, 51, 100 + (n / 250) as u8, (n % 250) as u8 + 1);
                let records = vec![
                    device.pointer(120),
                    device.service(9000),
                    device.address(address),
                ];
                browser.handle_packet(&response(records), DEVICE, 0);
            }
            assert_eq!(browser.len(), held);
            let mut records = Vec::new();
            for device in devices.iter().take(340) {
                records.push(device.service(9001));
                records.push(device.address(DEVICE));
            }
            let message = Message {
                response: true,
                records,
                ..Message::default()
            };
            (browser, message)
        };
        // The time this thread used, not the time that passed: a busy machine
        // (other jobs on the same processors) stretches the second and not
        // the first. Where there is no such clock (Windows), the time that
        // passed, as before.
        #[cfg(unix)]
        fn now() -> Duration {
            let mut t = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: fills in one timespec.
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
            Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
        }
        #[cfg(not(unix))]
        fn now() -> Duration {
            static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            START.get_or_init(std::time::Instant::now).elapsed()
        }
        let cost = |held: usize| {
            (0..10)
                .map(|_| {
                    let (mut browser, message) = setup(held);
                    let began = now();
                    let events = browser.handle_message(&message, DEVICE, 1);
                    let took = now() - began;
                    // Each held one moved: lost at the old address, found
                    // at the new.
                    assert_eq!(events.len(), 2 * held.min(340));
                    took
                })
                .min()
                .unwrap()
        };
        let (few, many) = (cost(64), cost(MAX_ENTRIES));
        // Comparing every record with every session made the second
        // about 16 times the first; with the indexes it is a few times.
        assert!(many < few * 8, "{many:?} with all held, {few:?} with 64");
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
