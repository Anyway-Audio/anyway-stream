// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Serves this host's own stream descriptions (SDP) over HTTP and RTSP,
//! and lists them the RAVENNA way.
//!
//! ST 2110-10 clause 8.1 asks that each stream's SDP be obtainable through
//! a management API. SAP sends it to whoever listens; this answers whoever
//! asks:
//!
//! * HTTP/1.1 (and 1.0) `GET` or `HEAD` of `/sdp/<session id>.sdp` and of
//!   `/by-name/<session name>` (the name with URL escapes), answered with
//!   `Content-Type: application/sdp` and `Cache-Control: no-cache`;
//! * RTSP/1.0 (RFC 2326) `DESCRIBE` of the same paths, as a path or an
//!   `rtsp://` URL, and `OPTIONS`: what RAVENNA devices and Anyway Stream's
//!   own client ([`crate::ravenna`]) ask (RAVENNA Operating Principles
//!   3.5). Any other method is answered 405.
//!
//! One TCP port serves both: the request line's last token says which.
//!
//! The parts:
//!
//! * [`Catalogue`]: one entry per stream sent, its description kept as it
//!   is announced. A sending thread hands each new version to its entry
//!   ([`Described::offer`]) with neither a wait nor an allocation. Every
//!   user of the description reads it here, so what HTTP, RTSP and, later,
//!   NMOS IS-05 serve is the same text SAP announces.
//! * [`protocol`]: the requests and answers, with no I/O.
//! * [`DescribeServer`]: a listener on one address, with a thread per
//!   connection and the limits below.
//! * [`advertise`]: lists a catalogue entry with a multicast DNS responder
//!   as an `_rtsp._tcp` service of subtype `_ravenna_session`, at the
//!   server's port, so that RAVENNA browsers find it without SAP.
//!
//! # Limits and access
//!
//! Made to run on small devices and to be reachable only by those meant
//! to reach it:
//!
//! * It listens on one given IPv4 address, never the unspecified one
//!   (`0.0.0.0` is refused).
//! * Peers are checked as a connection is accepted, before anything is
//!   read: loopback, the subnet of the listening address (a prefix of /8
//!   or longer, as the system lists it, read again at most once a second),
//!   and the prefixes in [`ServerConfig::allow`] (each /8 or longer).
//!   Others are dropped at once and counted.
//! * At most [`ServerLimits::max_connections`] connections at once (8 by
//!   default), and [`ServerLimits::max_per_peer`] from one address (4);
//!   one beyond is dropped at once and counted.
//! * A request head of at most [`protocol::MAX_HEAD`] bytes (4 KiB) and
//!   [`protocol::MAX_HEADERS`] header lines; no bodies.
//! * A whole connection lasts at most [`ServerLimits::connection_time`]
//!   (5 s by default), reading and writing together, and takes at most
//!   [`ServerLimits::max_requests`] requests. HTTP closes after each
//!   answer; RTSP may send several requests on one connection. A closing
//!   connection is read for at most 200 ms more, so that the peer gets
//!   its answer rather than a reset.
//! * HTTP requests pass a `Host` check against DNS rebinding: an IP
//!   literal, `localhost`, or a name in [`ServerConfig::host_names`].
//!   No CORS header is sent, so another site's page cannot read an answer.
//! * No TLS and no authentication: anyone allowed by the peer check can
//!   read the descriptions, which SAP announces to the same network
//!   anyway. Nothing can be changed through it.

pub use anyway_stream_proto::describe as protocol;

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyway_dns::driver::{Mdns, MdnsError, Registration};
use anyway_dns::responder::{ResponderEvent, ServiceSpec};
use anyway_dns::sd::ServiceType;

use protocol::{HostRule, Lookup};

/// The largest description a [`Catalogue`] holds, as the RAVENNA client
/// takes at most.
pub const MAX_DESCRIPTION: usize = 64 * 1024;
/// The least room an entry is made with for later versions of its
/// description.
const MIN_ROOM: usize = 4096;

/// Why [`Catalogue::add`] refused an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CatalogueError {
    /// It holds as many entries as it was made for.
    Full,
    /// An entry with this session id is held already.
    IdTaken,
    /// An entry with this session name is held already.
    NameTaken,
    /// The name is empty.
    EmptyName,
    /// The description is longer than [`MAX_DESCRIPTION`].
    TooLong,
}

impl fmt::Display for CatalogueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CatalogueError::Full => "the description catalogue is full",
            CatalogueError::IdTaken => "a description with this session id is served already",
            CatalogueError::NameTaken => "a description with this session name is served already",
            CatalogueError::EmptyName => "a served description needs a session name",
            CatalogueError::TooLong => "the description is too long to serve",
        })
    }
}

impl std::error::Error for CatalogueError {}

struct Entry {
    id: u64,
    name: String,
    /// The instance name it is listed under over DNS-SD, when a conflict
    /// made that differ from `name` (see [`Advertised::poll`]).
    listed_as: Mutex<Option<String>>,
    /// The description, with room made for later versions.
    text: Mutex<Vec<u8>>,
    /// Versions too long for the room, not taken.
    overflows: AtomicU64,
}

impl Entry {
    fn text(&self) -> Vec<u8> {
        self.text.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn named(&self, name: &str) -> bool {
        self.name == name
            || self
                .listed_as
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                == Some(name)
    }
}

struct CatalogueShared {
    max: usize,
    entries: Mutex<Vec<Arc<Entry>>>,
}

/// This host's stream descriptions, one entry per stream sent. Cloning
/// shares it.
#[derive(Clone)]
pub struct Catalogue {
    shared: Arc<CatalogueShared>,
}

impl fmt::Debug for Catalogue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Catalogue")
            .field("max", &self.shared.max)
            .field("len", &self.len())
            .finish()
    }
}

impl Catalogue {
    /// A catalogue for at most `max` entries.
    pub fn new(max: usize) -> Catalogue {
        Catalogue {
            shared: Arc::new(CatalogueShared {
                max,
                entries: Mutex::new(Vec::new()),
            }),
        }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Entry>>> {
        self.shared
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Adds the stream with this session id (the `o=` line's) and session
    /// name (its `s=` line), described by `description`. Served until the
    /// returned [`Described`] is dropped. Room is made for later versions
    /// of twice its length, at least 4 KiB, at most [`MAX_DESCRIPTION`].
    pub fn add(
        &self,
        session_id: u64,
        name: &str,
        description: &str,
    ) -> Result<Described, CatalogueError> {
        if name.is_empty() {
            return Err(CatalogueError::EmptyName);
        }
        if description.len() > MAX_DESCRIPTION {
            return Err(CatalogueError::TooLong);
        }
        let mut entries = self.entries();
        if entries.len() >= self.shared.max {
            return Err(CatalogueError::Full);
        }
        if entries.iter().any(|e| e.id == session_id) {
            return Err(CatalogueError::IdTaken);
        }
        if entries.iter().any(|e| e.named(name)) {
            return Err(CatalogueError::NameTaken);
        }
        let room = (description.len() * 2).clamp(MIN_ROOM, MAX_DESCRIPTION);
        let mut text = Vec::with_capacity(room);
        text.extend_from_slice(description.as_bytes());
        let entry = Arc::new(Entry {
            id: session_id,
            name: name.to_string(),
            listed_as: Mutex::new(None),
            text: Mutex::new(text),
            overflows: AtomicU64::new(0),
        });
        entries.push(entry.clone());
        Ok(Described {
            catalogue: self.clone(),
            entry,
            owed: false,
        })
    }

    /// Versions offered to any entry held that were too long for its room
    /// (see [`Described::offer`]): the version before is served meanwhile.
    pub fn overflows(&self) -> u64 {
        self.entries()
            .iter()
            .map(|e| e.overflows.load(Ordering::Relaxed))
            .sum()
    }

    /// How many entries it holds.
    pub fn len(&self) -> usize {
        self.entries().len()
    }

    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The description of the session with this id, as served now.
    pub fn by_id(&self, session_id: u64) -> Option<Vec<u8>> {
        let entry = self
            .entries()
            .iter()
            .find(|e| e.id == session_id)
            .cloned()?;
        Some(entry.text())
    }

    /// The description of the session with this name (or the instance
    /// name it is listed under), as served now.
    pub fn by_name(&self, name: &str) -> Option<Vec<u8>> {
        let entry = self.entries().iter().find(|e| e.named(name)).cloned()?;
        Some(entry.text())
    }
}

impl Lookup for Catalogue {
    fn by_id(&self, id: u64) -> Option<Vec<u8>> {
        Catalogue::by_id(self, id)
    }

    fn by_name(&self, escaped: &str) -> Option<Vec<u8>> {
        Catalogue::by_name(self, &protocol::unescape(escaped)?)
    }
}

/// One stream's entry in a [`Catalogue`], served until dropped.
pub struct Described {
    catalogue: Catalogue,
    entry: Arc<Entry>,
    owed: bool,
}

impl fmt::Debug for Described {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Described")
            .field("session_id", &self.entry.id)
            .field("name", &self.entry.name)
            .field("owed", &self.owed)
            .finish_non_exhaustive()
    }
}

impl Described {
    /// Serves `text` as the stream's description from now on, for a
    /// sending thread: no allocation and no wait. If a reader holds the
    /// entry this moment, the text is owed (see [`Described::owed`]). One
    /// longer than the room made at [`Catalogue::add`] is not taken
    /// (counted in [`Described::overflows`]): the version before stays.
    pub fn offer(&mut self, text: &str) {
        let mut slot = match self.entry.text.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.owed = true;
                return;
            }
        };
        self.owed = false;
        if text.len() > slot.capacity() {
            self.entry.overflows.fetch_add(1, Ordering::Relaxed);
            return;
        }
        slot.clear();
        slot.extend_from_slice(text.as_bytes());
    }

    /// Whether a text offered could not be taken yet: offer the newest
    /// again.
    pub fn owed(&self) -> bool {
        self.owed
    }

    /// Versions offered that were too long for the entry's room.
    pub fn overflows(&self) -> u64 {
        self.entry.overflows.load(Ordering::Relaxed)
    }

    /// The session id it is served under.
    pub fn session_id(&self) -> u64 {
        self.entry.id
    }

    /// The session name it is served under.
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    /// The path it is served at by id: `/sdp/<session id>.sdp`.
    pub fn id_path(&self) -> String {
        format!("/sdp/{}.sdp", self.entry.id)
    }

    /// The path it is served at by name: `/by-name/<name>`, the name
    /// escaped as in a URL.
    pub fn name_path(&self) -> String {
        let url = anyway_stream_proto::rtsp::session_url("h", 1, &self.entry.name);
        format!("/by-name/{}", url.trim_start_matches("rtsp://h:1/by-name/"))
    }
}

impl Drop for Described {
    fn drop(&mut self) {
        self.catalogue
            .entries()
            .retain(|e| !Arc::ptr_eq(e, &self.entry));
    }
}

/// An IPv4 prefix, such as `192.0.2.0/24`; a bare address is a /32.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefix {
    /// The address (host bits are ignored).
    pub address: Ipv4Addr,
    /// The prefix length, 0 to 32.
    pub len: u8,
}

impl Prefix {
    /// Whether `address` is in it.
    pub fn contains(&self, address: Ipv4Addr) -> bool {
        let mask = mask(self.len);
        u32::from(address) & mask == u32::from(self.address) & mask
    }
}

fn mask(len: u8) -> u32 {
    match len {
        0 => 0,
        len => u32::MAX << (32 - u32::from(len.min(32))),
    }
}

impl FromStr for Prefix {
    type Err = String;

    fn from_str(text: &str) -> Result<Prefix, String> {
        let bad = || format!("{text:?} is not an IPv4 address or prefix (such as 192.0.2.0/24)");
        let (address, len) = match text.split_once('/') {
            Some((address, len)) => (
                address,
                len.parse::<u8>()
                    .ok()
                    .filter(|len| *len <= 32)
                    .ok_or_else(bad)?,
            ),
            None => (text, 32),
        };
        Ok(Prefix {
            address: address.parse().map_err(|_| bad())?,
            len,
        })
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.len)
    }
}

/// The shortest subnet prefix taken as "local": a wider one (a /4 set on
/// an interface by mistake) would let in much of the Internet.
const MIN_LOCAL_PREFIX: u8 = 8;

/// Whether a peer may connect: loopback, the listening address's own
/// subnet (`local_len`, if the system lists it and it is /8 or longer),
/// or a prefix in `allow`.
pub fn peer_allowed(
    peer: Ipv4Addr,
    local: Ipv4Addr,
    local_len: Option<u8>,
    allow: &[Prefix],
) -> bool {
    peer.is_loopback()
        || local_len.is_some_and(|len| {
            len >= MIN_LOCAL_PREFIX
                && Prefix {
                    address: local,
                    len,
                }
                .contains(peer)
        })
        || allow.iter().any(|prefix| prefix.contains(peer))
}

/// The prefix length of the interface holding `address`, as the system
/// lists it.
fn local_prefix_len(address: Ipv4Addr) -> Option<u8> {
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if v4.ip == address => Some(v4.prefixlen),
            _ => None,
        })
}

/// What a [`DescribeServer`] takes at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerLimits {
    /// Connections open at once. Default 8.
    pub max_connections: usize,
    /// How long one connection may last, reading and writing together.
    /// Default 5 s.
    pub connection_time: Duration,
    /// Requests on one RTSP connection. Default 16.
    pub max_requests: usize,
    /// Connections open at once from one peer address. Default 4, so that
    /// one peer cannot take every place.
    pub max_per_peer: usize,
}

impl Default for ServerLimits {
    fn default() -> Self {
        ServerLimits {
            max_connections: 8,
            connection_time: Duration::from_secs(5),
            max_requests: 16,
            max_per_peer: 4,
        }
    }
}

/// How a [`DescribeServer`] is started.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerConfig {
    /// The address and port to listen on: an interface's address, never
    /// `0.0.0.0`. Port 0 takes any free port ([`DescribeServer::local_addr`]).
    pub bind: SocketAddrV4,
    /// Prefixes let in besides loopback and the listening address's subnet,
    /// each /8 or longer (a wider one is refused at start).
    pub allow: Vec<Prefix>,
    /// Host names HTTP requests may give besides IP literals and
    /// `localhost`, such as the multicast DNS host name.
    pub host_names: Vec<String>,
    /// The limits.
    pub limits: ServerLimits,
}

impl ServerConfig {
    /// Listening on `bind`, with no extra prefixes or names and the
    /// default limits.
    pub fn new(bind: SocketAddrV4) -> ServerConfig {
        ServerConfig {
            bind,
            allow: Vec::new(),
            host_names: Vec::new(),
            limits: ServerLimits::default(),
        }
    }
}

/// What a [`DescribeServer`] has done, since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerStats {
    /// Requests answered, not counting [`ServerStats::bad_requests`] and
    /// [`ServerStats::refused_hosts`].
    pub answered: u64,
    /// Answers that served a description.
    pub served: u64,
    /// Requests that could not be read (malformed, too large, a body or
    /// an unknown version, an RTSP request with no `CSeq`), each answered
    /// with an error and its connection closed.
    pub bad_requests: u64,
    /// HTTP requests refused by the `Host` check (403).
    pub refused_hosts: u64,
    /// Connections dropped by the peer check.
    pub refused_peers: u64,
    /// The last peer the check refused.
    pub last_refused_peer: Option<Ipv4Addr>,
    /// Connections dropped because [`ServerLimits::max_connections`] were
    /// open, or [`ServerLimits::max_per_peer`] from that peer.
    pub refused_busy: u64,
    /// Connections closed at [`ServerLimits::connection_time`].
    pub timed_out: u64,
    /// Connections open now.
    pub open: usize,
}

#[derive(Default)]
struct Counters {
    answered: AtomicU64,
    served: AtomicU64,
    bad_requests: AtomicU64,
    refused_hosts: AtomicU64,
    refused_peers: AtomicU64,
    /// The last refused peer's address, plus one bit above it to say there
    /// is one (in a u64 so that 0.0.0.0 is told apart).
    last_refused: AtomicU64,
    refused_busy: AtomicU64,
    timed_out: AtomicU64,
    open: AtomicUsize,
}

struct ServerShared {
    catalogue: Catalogue,
    hosts: HostRule,
    allow: Vec<Prefix>,
    limits: ServerLimits,
    counters: Counters,
    /// Connections open per peer address (at most `max_connections`
    /// entries).
    per_peer: Mutex<Vec<(Ipv4Addr, usize)>>,
    stop: AtomicBool,
    /// The listening address's prefix length, and when it was last read
    /// (ms since `started`).
    local_len: AtomicU32,
    local_len_read_ms: AtomicU64,
    started: Instant,
}

/// "No prefix length known", in [`ServerShared::local_len`].
const NO_LEN: u32 = u32::MAX;

impl ServerShared {
    /// The listening address's prefix length, read again at most once a
    /// second.
    fn local_len(&self, local: Ipv4Addr) -> Option<u8> {
        let now_ms = self.started.elapsed().as_millis() as u64;
        let read_ms = self.local_len_read_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(read_ms) >= 1000 {
            let len = local_prefix_len(local).map_or(NO_LEN, u32::from);
            self.local_len.store(len, Ordering::Relaxed);
            self.local_len_read_ms.store(now_ms, Ordering::Relaxed);
        }
        match self.local_len.load(Ordering::Relaxed) {
            NO_LEN => None,
            len => u8::try_from(len).ok(),
        }
    }
}

/// Serves a [`Catalogue`] over HTTP and RTSP on one address: see the
/// [module documentation](self). Stops when dropped.
pub struct DescribeServer {
    shared: Arc<ServerShared>,
    local: SocketAddrV4,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for DescribeServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DescribeServer")
            .field("local", &self.local)
            .finish_non_exhaustive()
    }
}

impl DescribeServer {
    /// Listens on `config.bind` and serves `catalogue` from a thread of
    /// its own. Refuses (`InvalidInput`) to listen on `0.0.0.0`.
    pub fn start(catalogue: Catalogue, config: ServerConfig) -> io::Result<DescribeServer> {
        if config.bind.ip().is_unspecified() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the describe server listens on one interface's address, not 0.0.0.0",
            ));
        }
        if let Some(wide) = config.allow.iter().find(|p| p.len < MIN_LOCAL_PREFIX) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{wide} is wider than /{MIN_LOCAL_PREFIX}: the describe server lets in \
                     prefixes of /{MIN_LOCAL_PREFIX} or longer"
                ),
            ));
        }
        if config.limits.max_connections == 0
            || config.limits.max_requests == 0
            || config.limits.max_per_peer == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the describe server needs room for one connection and one request",
            ));
        }
        let listener = TcpListener::bind(config.bind)?;
        // Polled, so that stopping needs no connection to itself (which
        // fails once the interface's address is gone).
        listener.set_nonblocking(true)?;
        let local = match listener.local_addr()? {
            SocketAddr::V4(local) => local,
            SocketAddr::V6(_) => unreachable!("bound to an IPv4 address"),
        };
        let shared = Arc::new(ServerShared {
            catalogue,
            hosts: HostRule {
                names: config.host_names,
            },
            allow: config.allow,
            limits: config.limits,
            counters: Counters::default(),
            per_peer: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            local_len: AtomicU32::new(NO_LEN),
            local_len_read_ms: AtomicU64::new(0),
            started: Instant::now(),
        });
        // Read once now, so the first connection does not wait for it.
        let len = local_prefix_len(*local.ip()).map_or(NO_LEN, u32::from);
        shared.local_len.store(len, Ordering::Relaxed);
        let theirs = shared.clone();
        let thread = std::thread::Builder::new()
            .name("describe-server".into())
            .spawn(move || accept_loop(listener, local, theirs))?;
        Ok(DescribeServer {
            shared,
            local,
            thread: Some(thread),
        })
    }

    /// The address and port it listens on.
    pub fn local_addr(&self) -> SocketAddrV4 {
        self.local
    }

    /// What it has done so far.
    pub fn stats(&self) -> ServerStats {
        let c = &self.shared.counters;
        let last = c.last_refused.load(Ordering::Relaxed);
        ServerStats {
            answered: c.answered.load(Ordering::Relaxed),
            served: c.served.load(Ordering::Relaxed),
            bad_requests: c.bad_requests.load(Ordering::Relaxed),
            refused_hosts: c.refused_hosts.load(Ordering::Relaxed),
            refused_peers: c.refused_peers.load(Ordering::Relaxed),
            last_refused_peer: (last >> 32 != 0).then(|| Ipv4Addr::from(last as u32)),
            refused_busy: c.refused_busy.load(Ordering::Relaxed),
            timed_out: c.timed_out.load(Ordering::Relaxed),
            open: c.open.load(Ordering::Relaxed),
        }
    }

    /// Stops listening. Connections open finish within
    /// [`ServerLimits::connection_time`].
    pub fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.shared.stop.store(true, Ordering::Release);
            // The accept loop looks at least every ACCEPT_POLL.
            let _ = thread.join();
        }
    }
}

impl Drop for DescribeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Stack for each connection's thread: it holds a 1 KiB read buffer and
/// little else (the head and the answer are on the heap).
const CONNECTION_STACK: usize = 128 * 1024;
/// How often the listener is looked at when nothing comes.
const ACCEPT_POLL: Duration = Duration::from_millis(50);

/// A connection's place, given back when dropped (a panic included).
struct Place {
    shared: Arc<ServerShared>,
    peer: Ipv4Addr,
}

impl Place {
    /// Takes a place for `peer`, if there is one.
    fn take(shared: &Arc<ServerShared>, peer: Ipv4Addr) -> Option<Place> {
        let limits = &shared.limits;
        let mut per_peer = shared.per_peer.lock().unwrap_or_else(|e| e.into_inner());
        let open: usize = per_peer.iter().map(|(_, n)| n).sum();
        if open >= limits.max_connections {
            return None;
        }
        match per_peer.iter_mut().find(|(p, _)| *p == peer) {
            Some((_, n)) if *n >= limits.max_per_peer => return None,
            Some((_, n)) => *n += 1,
            None => per_peer.push((peer, 1)),
        }
        shared.counters.open.fetch_add(1, Ordering::Relaxed);
        Some(Place {
            shared: shared.clone(),
            peer,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut per_peer = self
            .shared
            .per_peer
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(at) = per_peer.iter().position(|(p, _)| *p == self.peer) {
            per_peer[at].1 -= 1;
            if per_peer[at].1 == 0 {
                per_peer.swap_remove(at);
            }
        }
        self.shared.counters.open.fetch_sub(1, Ordering::Relaxed);
    }
}

fn accept_loop(listener: TcpListener, local: SocketAddrV4, shared: Arc<ServerShared>) {
    let counters = &shared.counters;
    while !shared.stop.load(Ordering::Acquire) {
        let (stream, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            // Nothing waiting; or out of descriptors, or a connection reset
            // before it was taken: look again shortly.
            Err(_) => {
                std::thread::sleep(ACCEPT_POLL);
                continue;
            }
        };
        let SocketAddr::V4(peer) = peer else {
            continue;
        };
        if !peer_allowed(
            *peer.ip(),
            *local.ip(),
            shared.local_len(*local.ip()),
            &shared.allow,
        ) {
            counters.refused_peers.fetch_add(1, Ordering::Relaxed);
            counters.last_refused.store(
                1 << 32 | u64::from(u32::from(*peer.ip())),
                Ordering::Relaxed,
            );
            drop(stream);
            continue;
        }
        let Some(place) = Place::take(&shared, *peer.ip()) else {
            counters.refused_busy.fetch_add(1, Ordering::Relaxed);
            drop(stream);
            continue;
        };
        // An accepted socket may inherit the listener's non-blocking mode
        // (macOS, Windows).
        if stream.set_nonblocking(false).is_err() {
            continue;
        }
        let spawned = std::thread::Builder::new()
            .name("describe-conn".into())
            .stack_size(CONNECTION_STACK)
            .spawn(move || {
                serve_connection(stream, &place.shared);
                drop(place);
            });
        if spawned.is_err() {
            // The place went with the closure.
            counters.refused_busy.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// How a connection ended, for the counters.
enum Ended {
    Done,
    TimedOut,
}

/// The longest a closing connection is read from after its last answer,
/// so that the peer sees that answer rather than a reset (RFC 9112 9.6),
/// and the most it is read.
const LINGER: Duration = Duration::from_millis(200);
const LINGER_BYTES: usize = 64 * 1024;

fn serve_connection(mut stream: TcpStream, shared: &ServerShared) {
    let deadline = Instant::now() + shared.limits.connection_time;
    let ended = converse(&mut stream, shared, deadline).unwrap_or(Ended::Done);
    if let Ended::TimedOut = ended {
        shared.counters.timed_out.fetch_add(1, Ordering::Relaxed);
    }
    // Lingering close: no more is written; what the peer still sends is
    // read and dropped, for a short bounded time, before the socket goes.
    if stream.shutdown(Shutdown::Write).is_ok() {
        let until = Instant::now() + LINGER;
        let mut chunk = [0u8; 1024];
        let mut read = 0;
        while read < LINGER_BYTES {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
                break;
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => read += n,
            }
        }
    }
}

fn converse(stream: &mut TcpStream, shared: &ServerShared, deadline: Instant) -> io::Result<Ended> {
    let left = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    };
    let counters = &shared.counters;
    let mut buf: Vec<u8> = Vec::with_capacity(protocol::MAX_HEAD);
    let mut chunk = [0u8; 1024];
    let mut requests = 0;
    loop {
        let (answer, used) = match protocol::parse_head(&buf) {
            Ok(Some((request, used))) => {
                let answer = protocol::answer(&request, &shared.hosts, &shared.catalogue);
                match answer.status {
                    403 => &counters.refused_hosts,
                    400 => &counters.bad_requests,
                    _ => &counters.answered,
                }
                .fetch_add(1, Ordering::Relaxed);
                (answer, used)
            }
            Ok(None) => {
                let Some(left) = left() else {
                    return Ok(Ended::TimedOut);
                };
                stream.set_read_timeout(Some(left))?;
                match stream.read(&mut chunk) {
                    Ok(0) => return Ok(Ended::Done),
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        return Ok(Ended::TimedOut)
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
                continue;
            }
            Err(bad) => {
                counters.bad_requests.fetch_add(1, Ordering::Relaxed);
                (protocol::refusal(bad), buf.len())
            }
        };
        if answer.served {
            counters.served.fetch_add(1, Ordering::Relaxed);
        }
        // Each write is held to what is left of the connection's time, so a
        // peer that reads slowly cannot stretch it.
        let mut written = 0;
        while written < answer.bytes.len() {
            let Some(left) = left() else {
                return Ok(Ended::TimedOut);
            };
            stream.set_write_timeout(Some(left))?;
            match stream.write(&answer.bytes[written..]) {
                Ok(0) => return Ok(Ended::Done),
                Ok(n) => written += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(Ended::TimedOut)
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        requests += 1;
        if answer.close || requests >= shared.limits.max_requests {
            return Ok(Ended::Done);
        }
        buf.drain(..used);
    }
}

/// The DNS-SD service a stream is listed under the RAVENNA way: an
/// `_rtsp._tcp` service in `local`, of subtype `_ravenna_session`, named
/// as the session, at the describe server's port (RAVENNA Operating
/// Principles 3.5). `None` for a name that cannot be an instance name
/// (more than 63 bytes).
pub fn ravenna_service(session_name: &str, port: u16) -> Option<ServiceSpec> {
    if session_name.is_empty() || session_name.len() > 63 {
        return None;
    }
    let kind = ServiceType::new("_rtsp._tcp", "local")
        .ok()?
        .with_subtype("_ravenna_session")
        .ok()?;
    Some(ServiceSpec::new(session_name, kind, port))
}

/// Why [`advertise`] did not list a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdvertiseError {
    /// The session name is longer than a DNS-SD instance name may be (63
    /// bytes).
    NameTooLong,
    /// The responder refused it, or has stopped.
    Mdns(MdnsError),
}

impl fmt::Display for AdvertiseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdvertiseError::NameTooLong => f.write_str(
                "the session name is longer than 63 bytes, too long to list over DNS-SD",
            ),
            AdvertiseError::Mdns(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for AdvertiseError {}

/// A stream listed the RAVENNA way, withdrawn (goodbye) when dropped.
pub struct Advertised {
    registration: Registration,
    entry: Arc<Entry>,
}

impl fmt::Debug for Advertised {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Advertised")
            .field("registration", &self.registration)
            .finish_non_exhaustive()
    }
}

/// Lists `described` with `mdns`'s responder as [`ravenna_service`]
/// says, at `port` (the [`DescribeServer`]'s). Call [`Advertised::poll`]
/// now and then (once a second is plenty) so that a name a conflict
/// changed is served too.
pub fn advertise(
    mdns: &Mdns,
    described: &Described,
    port: u16,
) -> Result<Advertised, AdvertiseError> {
    let spec = ravenna_service(described.name(), port).ok_or(AdvertiseError::NameTooLong)?;
    let registration = mdns.register(spec).map_err(AdvertiseError::Mdns)?;
    Ok(Advertised {
        registration,
        entry: described.entry.clone(),
    })
}

impl Advertised {
    /// The instance name it is listed under now.
    pub fn instance(&self) -> String {
        self.registration.instance()
    }

    /// Whether the listing has finished probing and is announced.
    pub fn is_live(&self) -> bool {
        self.registration.is_live()
    }

    /// Takes the responder's news. When a conflict renamed the listing,
    /// the new instance name is served too (RAVENNA browsers ask for the
    /// description by the instance name), and the rename is returned
    /// (`(from, to)`) for the user to be told.
    pub fn poll(&self) -> Option<(String, String)> {
        let mut renamed = None;
        while let Some(event) = self.registration.next_event() {
            if let ResponderEvent::Renamed { from, to, .. } = event {
                renamed = Some((from, to));
            }
        }
        let instance = self.registration.instance();
        let mut listed = self
            .entry
            .listed_as
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wanted = (instance != self.entry.name && !instance.is_empty()).then_some(instance);
        if *listed != wanted {
            *listed = wanted;
        }
        renamed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\no=- 9 1 IN IP4 192.0.2.1\r\ns=A\r\nt=0 0\r\n";

    #[test]
    fn a_catalogue_holds_what_is_added_until_it_is_dropped() {
        let catalogue = Catalogue::new(2);
        let a = catalogue.add(9, "A", SDP).unwrap();
        assert_eq!(catalogue.by_id(9).as_deref(), Some(SDP.as_bytes()));
        assert_eq!(catalogue.by_name("A").as_deref(), Some(SDP.as_bytes()));
        assert_eq!(catalogue.by_name("a"), None);
        assert_eq!(catalogue.by_id(10), None);
        assert_eq!(
            catalogue.add(9, "B", SDP).unwrap_err(),
            CatalogueError::IdTaken
        );
        assert_eq!(
            catalogue.add(10, "A", SDP).unwrap_err(),
            CatalogueError::NameTaken
        );
        assert_eq!(
            catalogue.add(10, "", SDP).unwrap_err(),
            CatalogueError::EmptyName
        );
        let long = "x".repeat(MAX_DESCRIPTION + 1);
        assert_eq!(
            catalogue.add(10, "B", &long).unwrap_err(),
            CatalogueError::TooLong
        );
        let b = catalogue.add(10, "B", SDP).unwrap();
        assert_eq!(
            catalogue.add(11, "C", SDP).unwrap_err(),
            CatalogueError::Full
        );
        drop(a);
        assert_eq!(catalogue.len(), 1);
        assert_eq!(catalogue.by_id(9), None);
        assert_eq!(b.session_id(), 10);
        assert_eq!(b.name(), "B");
        assert_eq!(b.id_path(), "/sdp/10.sdp");
        let spaced = catalogue.add(11, "Stage Left/Mix", SDP).unwrap();
        assert_eq!(spaced.name_path(), "/by-name/Stage%20Left%2FMix");
    }

    #[test]
    fn an_offer_replaces_the_text_without_allocating_and_refuses_what_does_not_fit() {
        let catalogue = Catalogue::new(1);
        let mut entry = catalogue.add(9, "A", SDP).unwrap();
        let room = entry.entry.text.lock().unwrap().capacity();
        assert_eq!(room, MIN_ROOM);
        let newer = SDP.replace("9 1 IN", "9 2 IN");
        entry.offer(&newer);
        assert_eq!(catalogue.by_id(9).as_deref(), Some(newer.as_bytes()));
        // The room is the same buffer.
        assert_eq!(entry.entry.text.lock().unwrap().capacity(), room);

        let too_long = "y".repeat(room + 1);
        entry.offer(&too_long);
        assert_eq!(entry.overflows(), 1);
        assert_eq!(catalogue.overflows(), 1);
        assert_eq!(catalogue.by_id(9).as_deref(), Some(newer.as_bytes()));
    }

    #[test]
    fn an_offer_while_a_reader_holds_the_entry_is_owed() {
        let catalogue = Catalogue::new(1);
        let mut entry = catalogue.add(9, "A", SDP).unwrap();
        let held = entry.entry.clone();
        let guard = held.text.lock().unwrap();
        entry.offer("v=0\r\n");
        assert!(entry.owed());
        drop(guard);
        entry.offer("v=0\r\n");
        assert!(!entry.owed());
        assert_eq!(catalogue.by_id(9).as_deref(), Some(&b"v=0\r\n"[..]));
    }

    #[test]
    fn a_listed_name_is_served_too() {
        let catalogue = Catalogue::new(1);
        let entry = catalogue.add(9, "A", SDP).unwrap();
        *entry.entry.listed_as.lock().unwrap() = Some("A (2)".to_string());
        assert!(catalogue.by_name("A (2)").is_some());
        assert!(catalogue.by_name("A").is_some());
        // Through the protocol's lookup, escaped.
        assert!(Lookup::by_name(&catalogue, "A%20%282%29").is_some());
    }

    #[test]
    fn the_peer_check_lets_in_loopback_the_subnet_and_the_prefixes_given() {
        let local = Ipv4Addr::new(198, 51, 100, 20);
        let peer = |text: &str| text.parse::<Ipv4Addr>().unwrap();
        let none: &[Prefix] = &[];
        assert!(peer_allowed(peer("127.0.0.1"), local, Some(24), none));
        assert!(peer_allowed(peer("127.9.9.9"), local, None, none));
        assert!(peer_allowed(peer("198.51.100.99"), local, Some(24), none));
        assert!(!peer_allowed(peer("198.51.101.99"), local, Some(24), none));
        // No subnet known: loopback only.
        assert!(!peer_allowed(peer("198.51.100.99"), local, None, none));
        // A prefix shorter than /8 is not taken as local.
        assert!(!peer_allowed(peer("203.0.113.1"), local, Some(4), none));
        assert!(peer_allowed(peer("198.1.2.3"), local, Some(8), none));
        let allow: Vec<Prefix> = vec![
            "203.0.0.0/16".parse().unwrap(),
            "192.0.2.7".parse().unwrap(),
        ];
        assert!(peer_allowed(peer("203.0.113.40"), local, Some(24), &allow));
        assert!(peer_allowed(peer("192.0.2.7"), local, Some(24), &allow));
        assert!(!peer_allowed(peer("192.0.2.8"), local, Some(24), &allow));
    }

    #[test]
    fn prefixes_parse_and_print() {
        let p: Prefix = "192.0.2.77/24".parse().unwrap();
        assert!(p.contains(Ipv4Addr::new(192, 0, 2, 1)));
        assert_eq!(p.to_string(), "192.0.2.77/24");
        assert_eq!("192.0.2.1".parse::<Prefix>().unwrap().len, 32);
        let all: Prefix = "0.0.0.0/0".parse().unwrap();
        assert!(all.contains(Ipv4Addr::new(8, 8, 8, 8)));
        for bad in ["192.0.2.1/33", "192.0.2/24", "x", "192.0.2.1/", "/24"] {
            assert!(bad.parse::<Prefix>().is_err(), "{bad}");
        }
    }

    #[test]
    fn an_allowed_prefix_wider_than_8_is_refused() {
        let mut config = ServerConfig::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        config.allow = vec!["0.0.0.0/0".parse().unwrap()];
        let error = DescribeServer::start(Catalogue::new(1), config.clone()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        config.allow = vec!["198.0.0.0/7".parse().unwrap()];
        assert!(DescribeServer::start(Catalogue::new(1), config.clone()).is_err());
        config.allow = vec!["198.0.0.0/8".parse().unwrap()];
        assert!(DescribeServer::start(Catalogue::new(1), config).is_ok());
    }

    #[test]
    fn the_unspecified_address_is_refused() {
        let error = DescribeServer::start(
            Catalogue::new(1),
            ServerConfig::new(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn the_ravenna_listing_is_an_rtsp_service_of_the_session_subtype() {
        let spec = ravenna_service("Stage Left", 8554).unwrap();
        assert_eq!(spec.instance, "Stage Left");
        assert_eq!(spec.port, 8554);
        assert_eq!(spec.service.subtype(), Some("_ravenna_session"));
        assert_eq!(
            spec.service.browse_name().to_string(),
            "_ravenna_session._sub._rtsp._tcp.local"
        );
        assert!(ravenna_service(&"x".repeat(64), 1).is_none());
        assert!(ravenna_service("", 1).is_none());
    }
}
