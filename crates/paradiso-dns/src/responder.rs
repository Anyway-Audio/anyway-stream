// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A multicast DNS responder for DNS-SD services (RFC 6762, RFC 6763),
//! with no I/O: a state machine that is given packets and the time, and
//! says what to send and when to call again.
//!
//! * Packets in: [`Responder::handle`], with the interface they came in
//!   on and their source; packets out: [`Responder::poll_transmit`];
//!   time: a `u64` of monotonic milliseconds passed to each call;
//!   [`Responder::next_deadline`] says when to call again.
//! * It claims the host name given at construction and each service's
//!   instance name: three probes 250 ms apart after a random 0 to 250 ms
//!   (RFC 6762 §8.1), simultaneous probes settled by [`crate::tiebreak`]
//!   (§8.2), then two announcements a second apart (§8.3). A conflict
//!   while probing renames: an instance "Name" becomes "Name (2)", then
//!   "Name (3)"; the host name `amp-1.local` becomes `amp-1-2.local`,
//!   then `amp-1-3.local` (§9). Each rename is reported as an event
//!   ([`ResponderEvent::Renamed`], [`ResponderEvent::HostRenamed`]). A
//!   conflict after announcing sends the name back to probing (§9).
//! * It answers questions for its records: PTR answers carry SRV, TXT
//!   and the host's addresses as additional records (RFC 6763 §12);
//!   shared answers wait 20 to 120 ms and are aggregated, unique ones go
//!   at once (§6); a record is multicast at most once a second on an
//!   interface (§6); known answers are honoured (§7.1); legacy queries
//!   (source port not 5353) are answered by unicast (§6.7); the
//!   unicast-response bit is honoured (§5.4); NSEC says which types a
//!   name of ours lacks (§6.1); `_services._dns-sd._udp` lists the types
//!   (RFC 6763 §9).
//! * IPv4 only: A records, no AAAA.
//!
//! What the driver must judge, because only it can see it:
//!
//! * Pass only packets received on the multicast DNS socket of the
//!   interface named, with the source address and port as received.
//! * The source address check of RFC 6762 §11 (a query or response
//!   from off the link is to be ignored, judged by the packet's TTL or
//!   the source's subnet) and whether a query came to the group or by
//!   direct unicast (§5.5). This state machine takes every packet given
//!   as from the link.
//! * Send each [`Transmit`] from port 5353 on its interface, to its
//!   address, with an IP TTL of 255 (§11).
//!
//! Everything that grows with input is bounded by [`ResponderLimits`];
//! no packet can make it panic.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;
use core::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use crate::message::{
    tiebreak, Message, Question, Record, RecordData, Txt, CLASS_ANY, CLASS_IN, TYPE_A, TYPE_ANY,
    TYPE_NSEC, TYPE_SRV, TYPE_TXT,
};
use crate::name::Name;

// ---------------------------------------------------------------------
// Shared with the browser. The project manager's ruling: the browser's
// shape wins and moves to a module `paradiso_dns::sd`; these are made to
// that description, so that switching to it is deleting this block.
// ---------------------------------------------------------------------

/// An interface, by the index the operating system gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IfIndex(pub u32);

/// The multicast DNS port (RFC 6762 §3).
pub const MDNS_PORT: u16 = 5353;
/// The IPv4 multicast DNS group (RFC 6762 §3).
pub const MDNS_GROUP_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

/// Why a [`ServiceType`] could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServiceTypeError {
    /// Not `_name._tcp` or `_name._udp` (RFC 6763 §7).
    BadService,
    /// An empty domain, or one so long that an instance of 63 bytes
    /// would not make a name of at most 255.
    BadDomain,
    /// A subtype of no bytes or more than 63, or too long for its name.
    BadSubtype,
}

impl fmt::Display for ServiceTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ServiceTypeError::BadService => "service type is not _name._tcp or _name._udp",
            ServiceTypeError::BadDomain => "domain empty or too long",
            ServiceTypeError::BadSubtype => "subtype empty or too long",
        })
    }
}

impl core::error::Error for ServiceTypeError {}

/// A DNS-SD service type: `_oca._tcp` in `local`, perhaps narrowed to a
/// subtype (RFC 6763 §4.1, §7.1). Always valid: made only by
/// [`ServiceType::new`] and [`ServiceType::with_subtype`], which check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceType {
    service: Name,
    subtype: Option<String>,
    domain: Name,
    /// `<service>.<domain>`.
    name: Name,
    /// `<subtype>._sub.<service>.<domain>`.
    subtype_name: Option<Name>,
}

impl ServiceType {
    /// `service`, such as `_oca._tcp`, in `domain`, such as `local`:
    /// two labels, the first `_` and at least one more byte, the second
    /// `_tcp` or `_udp` (RFC 6763 §7); a domain such that an instance
    /// name of 63 bytes still makes a name of at most 255 bytes.
    pub fn new(service: &str, domain: &str) -> Result<Self, ServiceTypeError> {
        let service = Name::new(service).map_err(|_| ServiceTypeError::BadService)?;
        let labels: Vec<&[u8]> = service.labels().collect();
        let [first, second] = labels.as_slice() else {
            return Err(ServiceTypeError::BadService);
        };
        if first.len() < 2
            || first.first() != Some(&b'_')
            || !(second.eq_ignore_ascii_case(b"_tcp") || second.eq_ignore_ascii_case(b"_udp"))
        {
            return Err(ServiceTypeError::BadService);
        }
        let domain = Name::new(domain).map_err(|_| ServiceTypeError::BadDomain)?;
        if domain.is_root() {
            return Err(ServiceTypeError::BadDomain);
        }
        let name = Name::from_labels(service.labels().chain(domain.labels()))
            .map_err(|_| ServiceTypeError::BadDomain)?;
        // The longest instance must fit in front of it.
        let longest = [b'x'; MAX_LABEL];
        Name::from_labels(core::iter::once(&longest[..]).chain(name.labels()))
            .map_err(|_| ServiceTypeError::BadDomain)?;
        Ok(ServiceType {
            service,
            subtype: None,
            domain,
            name,
            subtype_name: None,
        })
    }

    /// The same type narrowed to a subtype of 1 to 63 bytes (RFC 6763
    /// §7.1): instances are also listed under
    /// `<subtype>._sub.<service>.<domain>`.
    pub fn with_subtype(mut self, subtype: &str) -> Result<Self, ServiceTypeError> {
        if subtype.is_empty() || subtype.len() > MAX_LABEL {
            return Err(ServiceTypeError::BadSubtype);
        }
        let head: [&[u8]; 2] = [subtype.as_bytes(), b"_sub"];
        let name = Name::from_labels(head.into_iter().chain(self.name.labels()))
            .map_err(|_| ServiceTypeError::BadSubtype)?;
        self.subtype = Some(String::from(subtype));
        self.subtype_name = Some(name);
        Ok(self)
    }

    /// The two labels, `_oca._tcp`.
    pub fn service(&self) -> &Name {
        &self.service
    }

    /// The subtype label, if any.
    pub fn subtype(&self) -> Option<&str> {
        self.subtype.as_deref()
    }

    /// The domain, `local`.
    pub fn domain(&self) -> &Name {
        &self.domain
    }

    /// The name instances are listed under: `<service>.<domain>`.
    pub fn name(&self) -> &Name {
        &self.name
    }

    /// The subtype's name, `<subtype>._sub.<service>.<domain>`, if any.
    pub fn subtype_name(&self) -> Option<&Name> {
        self.subtype_name.as_ref()
    }
}

/// A packet to send.
///
/// Non-exhaustive: made by [`Transmit::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Transmit {
    /// The interface to send it on.
    pub interface: IfIndex,
    /// Where to: the group, `224.0.0.251:5353`, or one asker.
    pub to: SocketAddr,
    /// The message.
    pub bytes: Vec<u8>,
}

impl Transmit {
    /// A packet for `to` on `interface`.
    pub fn new(interface: IfIndex, to: SocketAddr, bytes: Vec<u8>) -> Self {
        Transmit {
            interface,
            to,
            bytes,
        }
    }
}

// ---------------------------------------------------------------------
// The responder's own.
// ---------------------------------------------------------------------

/// The TTL, in seconds, of records named for the host or holding its
/// name: A, SRV and the NSEC records here (RFC 6762 §10).
pub const HOST_TTL: u32 = 120;
/// The TTL, in seconds, of every other record: PTR and TXT, 75 minutes
/// (RFC 6762 §10).
pub const SERVICE_TTL: u32 = 4500;
/// The most a legacy unicast answer may give (RFC 6762 §6.7).
const LEGACY_TTL: u32 = 10;
/// What a legacy resolver takes without EDNS (RFC 1035 §4.2.1).
const LEGACY_MESSAGE: usize = 512;

const PROBES: u8 = 3;
/// Between probes, and from the last probe to the first announcement
/// (RFC 6762 §8.1).
const PROBE_INTERVAL: u64 = 250;
/// The random delay before the first probe: 0 to this (§8.1).
const PROBE_DELAY: u64 = 250;
const ANNOUNCEMENTS: u8 = 2;
/// Between announcements (§8.3).
const ANNOUNCE_INTERVAL: u64 = 1000;
/// After losing a simultaneous probe (§8.2).
const DEFER: u64 = 1000;
/// Fifteen conflicts in ten seconds make each later probe attempt wait
/// five seconds (§8.1).
const CONFLICTS: usize = 15;
const CONFLICT_WINDOW: u64 = 10_000;
const SLOW_PROBE: u64 = 5000;
/// A record is multicast at most once a second on an interface (§6)...
const MULTICAST_INTERVAL: u64 = 1000;
/// ...or every 250 ms when defending a name against a probe (§6).
const DEFENSE_INTERVAL: u64 = 250;
/// The delay of a shared answer (§6).
const SHARED_DELAY: (u64, u64) = (20, 120);
/// The delay of an answer to a query whose known answers continue in
/// further packets (§6, §7.2).
const TRUNCATED_DELAY: (u64, u64) = (400, 500);
/// The longest label (RFC 1035 §2.3.4).
const MAX_LABEL: usize = 63;

/// A service to publish.
///
/// Non-exhaustive: make one with [`ServiceSpec::new`] and set fields
/// after.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServiceSpec {
    /// The instance name, free text of 1 to 63 bytes (RFC 6763 §4.1.1).
    pub instance: String,
    /// The service type.
    pub service: ServiceType,
    /// The port the service listens on.
    pub port: u16,
    /// The `key=value` pairs, at most [`ResponderLimits::max_txt_len`]
    /// bytes as written.
    pub txt: Txt,
    /// The interfaces to publish on; `None` for every interface up.
    pub interfaces: Option<Vec<IfIndex>>,
}

impl ServiceSpec {
    /// A service with no TXT pairs, published on every interface.
    pub fn new(instance: impl Into<String>, service: ServiceType, port: u16) -> Self {
        ServiceSpec {
            instance: instance.into(),
            service,
            port,
            txt: Txt::default(),
            interfaces: None,
        }
    }
}

/// A service registered with a [`Responder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ServiceId(u64);

/// What the responder has to tell its user.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResponderEvent {
    /// The service has finished probing under this instance name and is
    /// announced. Reported once per name.
    Live {
        /// The service.
        id: ServiceId,
        /// Its instance name.
        instance: String,
    },
    /// Another host holds the instance name, so the service now probes
    /// under a new one (RFC 6762 §9). A user may wish to be told, and to
    /// keep the new name for next time.
    Renamed {
        /// The service.
        id: ServiceId,
        /// The name it gave up.
        from: String,
        /// The name it now probes.
        to: String,
    },
    /// Another host holds the host name, so the responder now probes a
    /// new one, `<label>-2`, `<label>-3` and so on (RFC 6762 §9), and
    /// every service's SRV record points at it.
    HostRenamed {
        /// The name given up.
        from: Name,
        /// The name now probed.
        to: Name,
    },
}

/// Why a call was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResponderError {
    /// The host name has no labels, or its first label cannot take the
    /// `-N` a rename adds.
    BadHostName,
    /// An instance name that is empty, longer than 63 bytes, or already
    /// registered here for the same type.
    BadInstance,
    /// TXT data longer than [`ResponderLimits::max_txt_len`].
    TxtTooLong,
    /// [`ResponderLimits::max_services`] are registered already.
    TooManyServices,
    /// No service has this id (it was withdrawn, or never registered).
    UnknownService,
}

impl fmt::Display for ResponderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ResponderError::BadHostName => "host name cannot be claimed",
            ResponderError::BadInstance => "instance name empty, too long or already registered",
            ResponderError::TxtTooLong => "TXT record longer than the limit",
            ResponderError::TooManyServices => "too many services registered",
            ResponderError::UnknownService => "no such service",
        })
    }
}

impl core::error::Error for ResponderError {}

/// The bounds on what a [`Responder`] holds, and what it drops at each.
///
/// Non-exhaustive: start from `ResponderLimits::default()` and set
/// fields.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResponderLimits {
    /// Services registered at once. Default 32. Past it,
    /// [`Responder::register`] fails with
    /// [`ResponderError::TooManyServices`].
    pub max_services: usize,
    /// Interfaces up at once. Default 16. Past it,
    /// [`Responder::interface_up`] returns `false` and the interface is
    /// not served.
    pub max_interfaces: usize,
    /// Addresses kept per interface. Default 8. Past it, the addresses
    /// after the first eight given are not published.
    pub max_addresses: usize,
    /// Answers waiting for their delay. Answers for the same interface
    /// and destination are merged into one entry (§6.4), at most three
    /// (delayed, at once, defending a name), so this bounds the unicast
    /// askers waiting at once. Default 64. Past it, a new answer is not queued:
    /// the asker will ask again (RFC 6762 §5.2).
    pub max_pending: usize,
    /// Packets waiting for [`Responder::poll_transmit`]. Default 64.
    /// Past it, a new packet is dropped.
    pub max_transmits: usize,
    /// Events waiting for [`Responder::poll_event`]. Default 64. Past it,
    /// the oldest is dropped.
    pub max_events: usize,
    /// TXT data, in bytes as written. Default 1300, above which RFC 6763
    /// §6.2 advises against.
    pub max_txt_len: usize,
    /// The longest message sent. Default 1472: an Ethernet MTU of 1500
    /// less the IPv4 and UDP headers (RFC 6762 §17). Answers that do not
    /// fit go in further messages; an additional record that does not
    /// fit is left out.
    pub max_message_len: usize,
}

impl Default for ResponderLimits {
    fn default() -> Self {
        ResponderLimits {
            max_services: 32,
            max_interfaces: 16,
            max_addresses: 8,
            max_pending: 64,
            max_transmits: 64,
            max_events: 64,
            max_txt_len: 1300,
            max_message_len: 1472,
        }
    }
}

/// Where a name stands on one interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `sent` probes have gone; the next step is at `at`.
    Probing { sent: u8, at: u64 },
    /// `sent` announcements have gone; the next is at `at`.
    Announcing { sent: u8, at: u64 },
    /// Announced; answered and defended.
    Live,
}

impl Phase {
    /// Whether the name's records are published: probing is over.
    fn published(self) -> bool {
        !matches!(self, Phase::Probing { .. })
    }

    fn due(self) -> Option<u64> {
        match self {
            Phase::Probing { at, .. } | Phase::Announcing { at, .. } => Some(at),
            Phase::Live => None,
        }
    }
}

/// A unique name being claimed: the host's, or an instance's.
#[derive(Debug, Clone)]
struct Claim {
    name: Name,
    /// 1 for the name as given; a rename adds one.
    attempt: u32,
    phases: Vec<(IfIndex, Phase)>,
    /// Whether `Live` has been reported for the current name.
    reported: bool,
}

impl Claim {
    fn phase(&self, interface: IfIndex) -> Option<Phase> {
        self.phases
            .iter()
            .find(|(i, _)| *i == interface)
            .map(|(_, p)| *p)
    }

    fn published(&self, interface: IfIndex) -> bool {
        self.phase(interface).is_some_and(Phase::published)
    }

    fn set(&mut self, interface: IfIndex, phase: Phase) {
        match self.phases.iter_mut().find(|(i, _)| *i == interface) {
            Some(entry) => entry.1 = phase,
            None => self.phases.push((interface, phase)),
        }
    }
}

#[derive(Debug, Clone)]
struct Service {
    id: ServiceId,
    spec: ServiceSpec,
    /// The instance name as given, less a " (N)" it ended in.
    base: String,
    claim: Claim,
    type_name: Name,
    subtype_name: Option<Name>,
}

impl Service {
    fn serves(&self, interface: IfIndex) -> bool {
        self.spec
            .interfaces
            .as_ref()
            .is_none_or(|list| list.contains(&interface))
    }
}

#[derive(Debug, Clone)]
struct Interface {
    index: IfIndex,
    addresses: Vec<Ipv4Addr>,
    /// When each of our records was last multicast here.
    multicast: Vec<(Record, u64)>,
}

/// An answer waiting for its delay.
#[derive(Debug, Clone)]
struct Pending {
    interface: IfIndex,
    due: u64,
    /// `None` for the group.
    to: Option<SocketAddr>,
    answers: Vec<Record>,
    kind: Kind,
    /// Who asked, while only one asker's answers are held: their further
    /// known answers (RFC 6762 §7.2) remove answers here.
    asker: Option<SocketAddr>,
}

/// How an answer waits. Answers of one kind for the same interface and
/// destination are merged; of different kinds, never, so that an answer
/// due at once does not pull a delayed one forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A random delay (§6).
    Delayed,
    /// Unique answers to a single question: at once (§6).
    AtOnce,
    /// Defending a name against a probe: at once, multicast at most
    /// every 250 ms rather than every second (§6).
    Defense,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    Host,
    Service(usize),
}

/// The responder. See the [module documentation](self).
#[derive(Debug, Clone)]
pub struct Responder {
    limits: ResponderLimits,
    rng: u64,
    host: Claim,
    /// The host's first label as given.
    host_base: Vec<u8>,
    services: Vec<Service>,
    next_id: u64,
    interfaces: Vec<Interface>,
    pending: Vec<Pending>,
    /// Each with the time it was queued.
    transmits: VecDeque<(u64, Transmit)>,
    events: VecDeque<ResponderEvent>,
    /// The times of the last fifteen conflicts.
    conflicts: VecDeque<u64>,
    /// Probe attempts wait five seconds until then (§8.1).
    slow_until: u64,
}

/// Whether two records are the same record: name, type, class and data;
/// TTL and cache-flush bit aside.
fn same(a: &Record, b: &Record) -> bool {
    a.class == b.class && a.record_type() == b.record_type() && a.name == b.name && a.data == b.data
}

fn push_new(list: &mut Vec<Record>, record: Record) {
    if !list.iter().any(|held| same(held, &record)) {
        list.push(record);
    }
}

fn unique(mut record: Record) -> Record {
    record.cache_flush = true;
    record
}

/// `text` cut to at most `max` bytes, on a character boundary if it is
/// UTF-8.
fn cut(text: &[u8], max: usize) -> &[u8] {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    if let Ok(s) = core::str::from_utf8(text) {
        while !s.is_char_boundary(end) {
            end -= 1;
        }
    }
    text.get(..end).unwrap_or(text)
}

/// "Name (N)" as `("Name", N)` for N of 2 or more; otherwise the whole
/// text, as attempt 1.
fn numbered(text: &str) -> (&str, u32) {
    let parsed = text
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .filter(|(_, digits)| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|(base, digits)| Some((base, digits.parse::<u32>().ok()?)))
        .filter(|(base, n)| *n >= 2 && !base.is_empty());
    parsed.unwrap_or((text, 1))
}

/// The instance name for an attempt: "Name", "Name (2)", ..., cut so
/// the label stays within 63 bytes (RFC 6762 §9).
fn instance_text(base: &str, attempt: u32) -> String {
    if attempt <= 1 {
        return String::from(base);
    }
    let suffix = format!(" ({attempt})");
    let head = cut(base.as_bytes(), MAX_LABEL - suffix.len());
    // Cut on a character boundary of valid UTF-8, so still UTF-8.
    let head = core::str::from_utf8(head).unwrap_or_default();
    format!("{head}{suffix}")
}

fn host_label(base: &[u8], attempt: u32) -> Vec<u8> {
    if attempt <= 1 {
        return base.to_vec();
    }
    let suffix = format!("-{attempt}");
    let mut label = cut(base, MAX_LABEL - suffix.len()).to_vec();
    label.extend_from_slice(suffix.as_bytes());
    label
}

fn group() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(MDNS_GROUP_V4, MDNS_PORT))
}

/// A known answer suppresses ours if it is the same record with at least
/// half our TTL (RFC 6762 §7.1).
fn suppressed(ours: &Record, known: &[Record]) -> bool {
    known
        .iter()
        .any(|k| same(k, ours) && k.ttl as u64 * 2 >= ours.ttl as u64)
}

impl Responder {
    /// A responder for the host `host` (such as `amp-1.local`), with no
    /// interfaces and no services yet.
    ///
    /// `seed` drives the random delays RFC 6762 asks for (§6, §8.1): give
    /// each host a different one, from the system's random source or
    /// something unique to the host, so that hosts started together do
    /// not probe in step. The host name is probed and defended like an
    /// instance name; on a conflict it becomes `<label>-2.local`, and so
    /// on, reported as [`ResponderEvent::HostRenamed`].
    pub fn new(host: Name, seed: u64, limits: ResponderLimits) -> Result<Self, ResponderError> {
        let base = host
            .first_label()
            .ok_or(ResponderError::BadHostName)?
            .to_vec();
        // The longest rename must still make a name.
        let longest = [b'x'; MAX_LABEL];
        Name::from_labels(core::iter::once(&longest[..]).chain(host.labels().skip(1)))
            .map_err(|_| ResponderError::BadHostName)?;
        // splitmix64, so that close seeds start far apart; never zero,
        // which xorshift cannot leave.
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        Ok(Responder {
            limits,
            rng: if z == 0 { 0x2545_f491_4f6c_dd1d } else { z },
            host: Claim {
                name: host,
                attempt: 1,
                phases: Vec::new(),
                reported: false,
            },
            host_base: base,
            services: Vec::new(),
            next_id: 1,
            interfaces: Vec::new(),
            pending: Vec::new(),
            transmits: VecDeque::new(),
            events: VecDeque::new(),
            conflicts: VecDeque::new(),
            slow_until: 0,
        })
    }

    /// The host name now claimed (it changes on a conflict).
    pub fn host(&self) -> &Name {
        &self.host.name
    }

    /// The services registered, in the order they were.
    pub fn services(&self) -> impl Iterator<Item = ServiceId> + '_ {
        self.services.iter().map(|s| s.id)
    }

    /// The instance name a service now claims, or `None` if there is no
    /// such service.
    pub fn instance(&self, id: ServiceId) -> Option<String> {
        self.services
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.spec.instance.clone())
    }

    /// An interface is up with these IPv4 addresses (the first
    /// [`ResponderLimits::max_addresses`] are kept), or its addresses
    /// changed. A new interface starts probing the host name and every
    /// service published there (RFC 6762 §8); new addresses on an
    /// interface already announced are announced again (§8.4). Returns
    /// `false`, and serves nothing there, past
    /// [`ResponderLimits::max_interfaces`].
    pub fn interface_up(&mut self, interface: IfIndex, addresses: &[Ipv4Addr], now: u64) -> bool {
        let mut kept: Vec<Ipv4Addr> = Vec::new();
        for address in addresses {
            if kept.len() < self.limits.max_addresses && !kept.contains(address) {
                kept.push(*address);
            }
        }
        if let Some(known) = self.interfaces.iter_mut().find(|i| i.index == interface) {
            if known.addresses != kept {
                known.addresses = kept;
                if self.host.published(interface) {
                    self.host
                        .set(interface, Phase::Announcing { sent: 0, at: now });
                }
            }
            return true;
        }
        if self.interfaces.len() >= self.limits.max_interfaces {
            return false;
        }
        self.interfaces.push(Interface {
            index: interface,
            addresses: kept,
            multicast: Vec::new(),
        });
        let start = self.probe_start(now);
        self.host
            .set(interface, Phase::Probing { sent: 0, at: start });
        for index in 0..self.services.len() {
            if self.services[index].serves(interface) {
                let start = self.probe_start(now);
                self.services[index]
                    .claim
                    .set(interface, Phase::Probing { sent: 0, at: start });
            }
        }
        true
    }

    /// An interface is gone: nothing more is sent or answered there, and
    /// what was waiting to go there is dropped. It cannot carry goodbyes.
    pub fn interface_down(&mut self, interface: IfIndex) {
        self.interfaces.retain(|i| i.index != interface);
        self.host.phases.retain(|(i, _)| *i != interface);
        for service in &mut self.services {
            service.claim.phases.retain(|(i, _)| *i != interface);
        }
        self.pending.retain(|p| p.interface != interface);
        self.transmits.retain(|(_, t)| t.interface != interface);
    }

    /// Registers a service: it is probed on each of its interfaces that
    /// is up, then announced; [`ResponderEvent::Live`] follows.
    pub fn register(&mut self, spec: ServiceSpec, now: u64) -> Result<ServiceId, ResponderError> {
        if self.services.len() >= self.limits.max_services {
            return Err(ResponderError::TooManyServices);
        }
        let type_name = spec.service.name().clone();
        if spec.instance.is_empty() || spec.instance.len() > MAX_LABEL {
            return Err(ResponderError::BadInstance);
        }
        let name =
            Name::instance(&spec.instance, &type_name).map_err(|_| ResponderError::BadInstance)?;
        if self.services.iter().any(|s| s.claim.name == name) {
            return Err(ResponderError::BadInstance);
        }
        if Record::new(name.clone(), 0, RecordData::Txt(spec.txt.clone()))
            .rdata()
            .len()
            > self.limits.max_txt_len
        {
            return Err(ResponderError::TxtTooLong);
        }
        let (base, attempt) = numbered(&spec.instance);
        let base = String::from(base);
        let id = ServiceId(self.next_id);
        self.next_id += 1;
        let subtype_name = spec.service.subtype_name().cloned();
        let mut service = Service {
            id,
            spec,
            base,
            claim: Claim {
                name,
                attempt,
                phases: Vec::new(),
                reported: false,
            },
            type_name,
            subtype_name,
        };
        let indexes: Vec<IfIndex> = self.interfaces.iter().map(|i| i.index).collect();
        for interface in indexes {
            if service.serves(interface) {
                let start = self.probe_start(now);
                service
                    .claim
                    .set(interface, Phase::Probing { sent: 0, at: start });
            }
        }
        self.services.push(service);
        Ok(id)
    }

    /// Changes a service's TXT pairs, its port, or both, and announces
    /// the new records twice where they were announced (RFC 6762 §8.4:
    /// no new probe, and no goodbye, since TXT and SRV are unique and
    /// their cache-flush bit replaces the old data). RFC 6762 §8.4 asks
    /// for no more than ten updates a minute; that is the caller's to
    /// keep.
    pub fn update(
        &mut self,
        id: ServiceId,
        txt: Option<Txt>,
        port: Option<u16>,
        now: u64,
    ) -> Result<(), ResponderError> {
        let max_txt = self.limits.max_txt_len;
        let service = self
            .services
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or(ResponderError::UnknownService)?;
        if let Some(txt) = &txt {
            let length = Record::new(Name::root(), 0, RecordData::Txt(txt.clone()))
                .rdata()
                .len();
            if length > max_txt {
                return Err(ResponderError::TxtTooLong);
            }
        }
        if let Some(txt) = txt {
            service.spec.txt = txt;
        }
        if let Some(port) = port {
            service.spec.port = port;
        }
        for (_, phase) in &mut service.claim.phases {
            if phase.published() {
                *phase = Phase::Announcing { sent: 0, at: now };
            }
        }
        Ok(())
    }

    /// Withdraws a service: its records are sent once more with TTL 0
    /// on every interface where they were announced (RFC 6762 §10.1), at
    /// once, and nothing more is answered for them. The type's entry
    /// under `_services._dns-sd._udp` goes too when no other service of
    /// the type remains there. Returns `false` if there is no such
    /// service.
    pub fn withdraw(&mut self, id: ServiceId, now: u64) -> bool {
        let Some(index) = self.services.iter().position(|s| s.id == id) else {
            return false;
        };
        let indexes: Vec<IfIndex> = self.interfaces.iter().map(|i| i.index).collect();
        for interface in indexes {
            if !self.services[index].claim.published(interface) {
                continue;
            }
            let service = &self.services[index];
            let type_stays = self.services.iter().enumerate().any(|(other, s)| {
                other != index && s.type_name == service.type_name && s.claim.published(interface)
            });
            let goodbyes: Vec<Record> = self
                .service_records(service)
                .into_iter()
                .filter(|r| !(type_stays && r.name == services_name(&service.type_name)))
                .filter(|r| r.record_type() != TYPE_NSEC)
                .map(|mut r| {
                    r.ttl = 0;
                    r
                })
                .collect();
            for message in self.pack(&Message::response(), goodbyes, Vec::new(), None) {
                self.queue(interface, group(), &message, now);
            }
        }
        self.services.remove(index);
        true
    }

    /// Takes a packet received on `interface` from `from`. What it asks
    /// is answered, after the delay the rules give; what it says may be
    /// a conflict with one of our names. A packet that cannot be read,
    /// or whose opcode or response code is not 0 (RFC 6762 §18.3,
    /// §18.11), is ignored, as is any packet on an interface not up.
    pub fn handle(&mut self, interface: IfIndex, from: SocketAddr, bytes: &[u8], now: u64) {
        if !self.interfaces.iter().any(|i| i.index == interface) {
            return;
        }
        let Ok(message) = Message::parse(bytes) else {
            return;
        };
        if message.opcode != 0 || message.rcode != 0 {
            return;
        }
        if message.response {
            // RFC 6762 §6: responses not from port 5353 are ignored.
            if from.port() == MDNS_PORT {
                self.handle_response(interface, &message, now);
            }
        } else {
            self.handle_query(interface, from, &message, now);
        }
    }

    /// The next packet to send, if one is due by `now`. Call until it
    /// returns `None`.
    pub fn poll_transmit(&mut self, now: u64) -> Option<Transmit> {
        if self.transmits.is_empty() {
            self.tick(now);
        }
        self.transmits.pop_front().map(|(_, t)| t)
    }

    /// The next event, if any.
    pub fn poll_event(&mut self) -> Option<ResponderEvent> {
        self.events.pop_front()
    }

    /// When [`Responder::poll_transmit`] next has something to send: a
    /// time already past if a packet waits now; `None` if nothing is
    /// due until a packet comes or a call changes something.
    pub fn next_deadline(&self) -> Option<u64> {
        let claims = core::iter::once(&self.host).chain(self.services.iter().map(|s| &s.claim));
        let phases = claims.flat_map(|c| c.phases.iter().filter_map(|(_, p)| p.due()));
        let pending = self.pending.iter().map(|p| p.due);
        let queued = self.transmits.iter().map(|(at, _)| *at);
        phases.chain(pending).chain(queued).min()
    }

    // Randomness and the conflict rate.

    /// Uniform in `low..=high` (xorshift64).
    fn random(&mut self, low: u64, high: u64) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        low + self.rng % (high - low + 1)
    }

    /// When a fresh probe attempt starts: after a random 0 to 250 ms, or
    /// five seconds while conflicts come fast (RFC 6762 §8.1).
    fn probe_start(&mut self, now: u64) -> u64 {
        if now < self.slow_until {
            now + SLOW_PROBE
        } else {
            now + self.random(0, PROBE_DELAY)
        }
    }

    /// Counts a conflict: fifteen within ten seconds slow every probe
    /// attempt for the next ten (RFC 6762 §8.1).
    fn conflict(&mut self, now: u64) {
        self.conflicts.push_back(now);
        while self.conflicts.len() > CONFLICTS {
            self.conflicts.pop_front();
        }
        if self.conflicts.len() == CONFLICTS
            && self
                .conflicts
                .front()
                .is_some_and(|first| now - first <= CONFLICT_WINDOW)
        {
            self.slow_until = now + CONFLICT_WINDOW;
        }
    }

    fn event(&mut self, event: ResponderEvent) {
        if self.events.len() >= self.limits.max_events {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn queue(&mut self, interface: IfIndex, to: SocketAddr, message: &Message, now: u64) {
        if self.transmits.len() >= self.limits.max_transmits {
            return;
        }
        if let Ok(bytes) = message.write() {
            self.transmits.push_back((
                now,
                Transmit {
                    interface,
                    to,
                    bytes,
                },
            ));
        }
    }

    // Our records.

    fn owners(&self) -> Vec<Owner> {
        core::iter::once(Owner::Host)
            .chain((0..self.services.len()).map(Owner::Service))
            .collect()
    }

    fn claim(&self, owner: Owner) -> Option<&Claim> {
        match owner {
            Owner::Host => Some(&self.host),
            Owner::Service(index) => self.services.get(index).map(|s| &s.claim),
        }
    }

    fn claim_mut(&mut self, owner: Owner) -> Option<&mut Claim> {
        match owner {
            Owner::Host => Some(&mut self.host),
            Owner::Service(index) => self.services.get_mut(index).map(|s| &mut s.claim),
        }
    }

    fn addresses(&self, interface: IfIndex) -> &[Ipv4Addr] {
        self.interfaces
            .iter()
            .find(|i| i.index == interface)
            .map_or(&[], |i| &i.addresses)
    }

    /// The host's records on an interface: its addresses there, and the
    /// NSEC saying it has nothing else (RFC 6762 §6.1, §6.2, §14).
    fn host_records(&self, interface: IfIndex) -> Vec<Record> {
        let host = &self.host.name;
        let mut records: Vec<Record> = self
            .addresses(interface)
            .iter()
            .map(|a| unique(Record::new(host.clone(), HOST_TTL, RecordData::A(*a))))
            .collect();
        records.push(self.host_nsec());
        records
    }

    fn host_nsec(&self) -> Record {
        let host = &self.host.name;
        unique(Record::new(
            host.clone(),
            HOST_TTL,
            RecordData::Nsec {
                next: host.clone(),
                types: vec![TYPE_A],
            },
        ))
    }

    /// A service's records: PTR from its type (and subtype) to the
    /// instance (shared, RFC 6763 §4.1, §7.1); SRV and TXT (unique,
    /// §5, §6); an NSEC saying the instance has nothing else (RFC 6762
    /// §6.1); and the type under `_services._dns-sd._udp` (shared, RFC
    /// 6763 §9).
    fn service_records(&self, service: &Service) -> Vec<Record> {
        let instance = &service.claim.name;
        let mut records = vec![Record::new(
            service.type_name.clone(),
            SERVICE_TTL,
            RecordData::Ptr(instance.clone()),
        )];
        if let Some(subtype) = &service.subtype_name {
            records.push(Record::new(
                subtype.clone(),
                SERVICE_TTL,
                RecordData::Ptr(instance.clone()),
            ));
        }
        records.push(unique(Record::new(
            instance.clone(),
            HOST_TTL,
            RecordData::Srv {
                priority: 0,
                weight: 0,
                port: service.spec.port,
                target: self.host.name.clone(),
            },
        )));
        records.push(unique(Record::new(
            instance.clone(),
            SERVICE_TTL,
            RecordData::Txt(service.spec.txt.clone()),
        )));
        records.push(unique(Record::new(
            instance.clone(),
            HOST_TTL,
            RecordData::Nsec {
                next: instance.clone(),
                types: vec![TYPE_TXT, TYPE_SRV],
            },
        )));
        records.push(Record::new(
            services_name(&service.type_name),
            SERVICE_TTL,
            RecordData::Ptr(service.type_name.clone()),
        ));
        records
    }

    /// The records an owner holds on an interface, published or not.
    fn owner_records(&self, owner: Owner, interface: IfIndex) -> Vec<Record> {
        match owner {
            Owner::Host => self.host_records(interface),
            Owner::Service(index) => self
                .services
                .get(index)
                .map(|s| self.service_records(s))
                .unwrap_or_default(),
        }
    }

    /// What a probe for the owner proposes (RFC 6762 §8.2): its unique
    /// records but the NSEC. For the host, its addresses on the interface.
    fn proposals(&self, owner: Owner, interface: IfIndex) -> Vec<Record> {
        self.owner_records(owner, interface)
            .into_iter()
            .filter(|r| r.cache_flush && r.record_type() != TYPE_NSEC)
            .collect()
    }

    /// The types of the owner's unique records.
    fn unique_types(owner: Owner) -> &'static [u16] {
        match owner {
            Owner::Host => &[TYPE_A, TYPE_NSEC],
            Owner::Service(_) => &[TYPE_SRV, TYPE_TXT, TYPE_NSEC],
        }
    }

    /// Every record published on an interface: those of names that have
    /// finished probing there.
    fn published(&self, interface: IfIndex) -> Vec<Record> {
        let mut records = Vec::new();
        if self.host.published(interface) {
            records.extend(self.host_records(interface));
        }
        for service in &self.services {
            if service.claim.published(interface) {
                for record in self.service_records(service) {
                    push_new(&mut records, record);
                }
            }
        }
        records
    }

    /// Every record of ours, on any interface, probed or not: one of
    /// these heard back (our own packet looped back, or bridged from
    /// another interface, RFC 6762 §14) is no conflict (§9: identical
    /// data never is). Made once per packet: at most the host's
    /// addresses, one NSEC, and six records a service.
    fn all_records(&self) -> Vec<Record> {
        let host = &self.host.name;
        let mut records = vec![self.host_nsec()];
        for interface in &self.interfaces {
            for address in &interface.addresses {
                push_new(
                    &mut records,
                    unique(Record::new(host.clone(), HOST_TTL, RecordData::A(*address))),
                );
            }
        }
        for service in &self.services {
            records.extend(self.service_records(service));
        }
        records
    }

    /// The additional records for a set of answers (RFC 6763 §12, RFC
    /// 6762 §6.2): for a PTR to one of our instances, its SRV and TXT;
    /// for an SRV (given or added), the host's addresses; for addresses,
    /// the host's NSEC.
    fn additionals(answers: &[Record], published: &[Record]) -> Vec<Record> {
        let mut extra: Vec<Record> = Vec::new();
        let find = |owner: &Name, record_type: u16| -> Vec<Record> {
            published
                .iter()
                .filter(|r| r.name == *owner && r.record_type() == record_type)
                .cloned()
                .collect()
        };
        for answer in answers {
            if let RecordData::Ptr(instance) = &answer.data {
                for record in find(instance, TYPE_SRV)
                    .into_iter()
                    .chain(find(instance, TYPE_TXT))
                {
                    push_new(&mut extra, record);
                }
            }
        }
        let targets: Vec<Name> = answers
            .iter()
            .chain(&extra)
            .filter_map(|r| match &r.data {
                RecordData::Srv { target, .. } => Some(target.clone()),
                _ => None,
            })
            .collect();
        for target in &targets {
            for record in find(target, TYPE_A) {
                push_new(&mut extra, record);
            }
        }
        let hosts: Vec<Name> = answers
            .iter()
            .chain(&extra)
            .filter(|r| r.record_type() == TYPE_A)
            .map(|r| r.name.clone())
            .collect();
        for host in &hosts {
            for record in find(host, TYPE_NSEC) {
                push_new(&mut extra, record);
            }
        }
        extra.retain(|r| !answers.iter().any(|a| same(a, r)));
        extra
    }

    fn last_multicast(&self, interface: IfIndex, record: &Record) -> Option<u64> {
        self.interfaces
            .iter()
            .find(|i| i.index == interface)?
            .multicast
            .iter()
            .find(|(held, _)| same(held, record))
            .map(|(_, at)| *at)
    }

    fn multicast_within(&self, interface: IfIndex, record: &Record, now: u64, span: u64) -> bool {
        self.last_multicast(interface, record)
            .is_some_and(|at| now.saturating_sub(at) < span)
    }

    /// Notes the records as multicast now, and forgets records no
    /// longer published, so the list holds at most our own records.
    fn mark_multicast(&mut self, interface: IfIndex, records: &[Record], now: u64) {
        let published = self.published(interface);
        let Some(entry) = self.interfaces.iter_mut().find(|i| i.index == interface) else {
            return;
        };
        for record in records {
            match entry
                .multicast
                .iter_mut()
                .find(|(held, _)| same(held, record))
            {
                Some(held) => held.1 = now,
                None => entry.multicast.push((record.clone(), now)),
            }
        }
        entry
            .multicast
            .retain(|(held, _)| published.iter().any(|r| same(r, held)));
    }

    // Packets in.

    fn handle_response(&mut self, interface: IfIndex, response: &Message, now: u64) {
        let published = self.published(interface);
        let ours = self.all_records();
        let owners = self.owners();
        let mut refresh: Vec<Record> = Vec::new();
        let mut renames: Vec<Owner> = Vec::new();
        let mut reprobes: Vec<Owner> = Vec::new();
        // RFC 6762 §6: questions in a response are ignored.
        for record in response
            .answers
            .iter()
            .chain(&response.authorities)
            .chain(&response.additionals)
        {
            if let Some(ours) = published.iter().find(|r| same(r, record)) {
                // §6.6, §10.1: our record given with less than half its
                // TTL (a goodbye included) is multicast again.
                if (record.ttl as u64) * 2 < ours.ttl as u64 {
                    push_new(&mut refresh, ours.clone());
                }
                continue;
            }
            // A goodbye asserts nothing; our own data is no conflict.
            if record.ttl == 0 || ours.iter().any(|r| same(r, record)) {
                continue;
            }
            for &owner in &owners {
                let Some(claim) = self.claim(owner) else {
                    continue;
                };
                if claim.name != record.name {
                    continue;
                }
                match claim.phase(interface) {
                    // §8.1: before the first probe, ignored.
                    None | Some(Phase::Probing { sent: 0, .. }) => {}
                    // §8.1: probing with ANY, any record of the name is a
                    // conflict.
                    Some(Phase::Probing { .. }) => {
                        if !renames.contains(&owner) {
                            renames.push(owner);
                        }
                    }
                    // §9: announced, a unique record of the same name, type
                    // and class with other data is.
                    Some(_) => {
                        if record.class == CLASS_IN
                            && Self::unique_types(owner).contains(&record.record_type())
                            && !reprobes.contains(&owner)
                        {
                            reprobes.push(owner);
                        }
                    }
                }
            }
        }
        if !refresh.is_empty() {
            let delay = self.random(SHARED_DELAY.0, SHARED_DELAY.1);
            self.schedule(interface, None, refresh, now + delay, Kind::Delayed, None);
        }
        for owner in renames {
            self.conflict(now);
            self.rename(owner, now);
        }
        for owner in reprobes {
            self.conflict(now);
            let start = self.probe_start(now);
            if let Some(claim) = self.claim_mut(owner) {
                claim.set(interface, Phase::Probing { sent: 0, at: start });
            }
        }
    }

    /// Gives up a name to another host (RFC 6762 §9) and probes the next.
    fn rename(&mut self, owner: Owner, now: u64) {
        let indexes: Vec<IfIndex> = self.interfaces.iter().map(|i| i.index).collect();
        match owner {
            Owner::Host => {
                let from = self.host.name.clone();
                let mut attempt = self.host.attempt;
                let to = loop {
                    attempt = attempt.saturating_add(1);
                    let label = host_label(&self.host_base, attempt);
                    if let Ok(name) =
                        Name::from_labels(core::iter::once(&label[..]).chain(from.labels().skip(1)))
                    {
                        break name;
                    }
                    if attempt == u32::MAX {
                        return;
                    }
                };
                self.host.name = to.clone();
                self.host.attempt = attempt;
                self.host.reported = false;
                for interface in &indexes {
                    let start = self.probe_start(now);
                    self.host
                        .set(*interface, Phase::Probing { sent: 0, at: start });
                }
                // §8.4: every SRV now holds the new name: announce again.
                for service in &mut self.services {
                    for (_, phase) in &mut service.claim.phases {
                        if phase.published() {
                            *phase = Phase::Announcing { sent: 0, at: now };
                        }
                    }
                }
                self.event(ResponderEvent::HostRenamed { from, to });
            }
            Owner::Service(index) => {
                let Some(service) = self.services.get(index) else {
                    return;
                };
                let from = service.spec.instance.clone();
                let type_name = service.type_name.clone();
                let base = service.base.clone();
                let mut attempt = service.claim.attempt;
                // The next number no other service of ours holds.
                let (text, name) = loop {
                    attempt = attempt.saturating_add(1);
                    let text = instance_text(&base, attempt);
                    if let Ok(name) = Name::instance(&text, &type_name) {
                        if !self.services.iter().any(|s| s.claim.name == name) {
                            break (text, name);
                        }
                    }
                    if attempt == u32::MAX {
                        return;
                    }
                };
                let mut starts = Vec::new();
                for _ in &indexes {
                    starts.push(self.probe_start(now));
                }
                let Some(service) = self.services.get_mut(index) else {
                    return;
                };
                service.spec.instance = text.clone();
                service.claim.name = name;
                service.claim.attempt = attempt;
                service.claim.reported = false;
                let id = service.id;
                for (interface, start) in indexes.iter().zip(starts) {
                    if service.serves(*interface) {
                        service
                            .claim
                            .set(*interface, Phase::Probing { sent: 0, at: start });
                    }
                }
                self.event(ResponderEvent::Renamed { id, from, to: text });
            }
        }
    }

    fn handle_query(&mut self, interface: IfIndex, from: SocketAddr, query: &Message, now: u64) {
        // RFC 6762 §6.7: a query not from port 5353 is a legacy resolver's.
        let legacy = from.port() != MDNS_PORT;
        // §7.2: known answers that follow a truncated query remove what
        // that asker would have been sent.
        if !query.answers.is_empty() {
            for pending in &mut self.pending {
                if pending.interface == interface && pending.asker == Some(from) {
                    pending.answers.retain(|a| !suppressed(a, &query.answers));
                }
            }
            self.pending.retain(|p| !p.answers.is_empty());
        }
        let published = self.published(interface);
        // §8.2: a question for one of our names, with records of that
        // name proposed in the authority section, is a probe. Each name
        // is settled once per packet, however many questions repeat it.
        let mut probed: Vec<Name> = Vec::new();
        if !legacy && !query.authorities.is_empty() {
            for owner in self.owners() {
                let Some(name) = self.claim(owner).map(|c| c.name.clone()) else {
                    continue;
                };
                let Some(question) = query.questions.iter().find(|q| q.name == name) else {
                    continue;
                };
                let proposed: Vec<Record> = query
                    .authorities
                    .iter()
                    .filter(|r| r.name == name)
                    .cloned()
                    .collect();
                if !proposed.is_empty()
                    && self.probe_seen(interface, owner, question, &proposed, from, now)
                {
                    probed.push(name);
                }
            }
        }
        // Each of our records, if a question asks for it: so the work is
        // our records times the questions, however the questions repeat.
        let mut found: Vec<(Record, bool)> = Vec::new();
        for record in &published {
            if probed.contains(&record.name) {
                continue;
            }
            let mut asked = false;
            // §5.4: unicast only if every question asking for it says so.
            let mut unicast = true;
            for question in query.questions.iter().filter(|q| q.answered_by(record)) {
                asked = true;
                unicast &= question.unicast_response;
            }
            if asked {
                found.push((record.clone(), unicast));
            }
        }
        // §6.1: for a name we own, a question for a type it lacks is
        // answered with the name's NSEC.
        for nsec in published.iter().filter(|r| r.record_type() == TYPE_NSEC) {
            if probed.contains(&nsec.name) || found.iter().any(|(r, _)| same(r, nsec)) {
                continue;
            }
            let lacking = query.questions.iter().find(|q| {
                q.name == nsec.name
                    && q.record_type != TYPE_ANY
                    && (q.class == CLASS_IN || q.class == CLASS_ANY)
                    && !published.iter().any(|r| q.answered_by(r))
            });
            if let Some(question) = lacking {
                found.push((nsec.clone(), question.unicast_response));
            }
        }
        // §7.1: known-answer suppression, once per record of ours.
        found.retain(|(r, _)| !suppressed(r, &query.answers));
        let mut group_answers: Vec<Record> = Vec::new();
        let mut direct_answers: Vec<Record> = Vec::new();
        let all_unique = found.iter().all(|(r, _)| r.cache_flush);
        for (record, unicast) in found {
            // §5.4: asked for unicast, and multicast within a quarter of
            // its TTL, it goes to the asker; otherwise to all.
            let quarter = record.ttl as u64 * 1000 / 4;
            if !legacy && unicast && self.multicast_within(interface, &record, now, quarter) {
                direct_answers.push(record);
            } else {
                group_answers.push(record);
            }
        }
        if legacy {
            self.legacy_reply(interface, from, query, group_answers, &published, now);
            return;
        }
        if group_answers.is_empty() && direct_answers.is_empty() {
            return;
        }
        // §6: unique answers to one question go at once; others wait 20
        // to 120 ms; §6, §7.2: 400 to 500 ms if known answers follow.
        let delay = if query.truncated {
            self.random(TRUNCATED_DELAY.0, TRUNCATED_DELAY.1)
        } else if all_unique && query.questions.len() == 1 {
            0
        } else {
            self.random(SHARED_DELAY.0, SHARED_DELAY.1)
        };
        let kind = if delay == 0 {
            Kind::AtOnce
        } else {
            Kind::Delayed
        };
        if !group_answers.is_empty() {
            self.schedule(
                interface,
                None,
                group_answers,
                now + delay,
                kind,
                Some(from),
            );
        }
        if !direct_answers.is_empty() {
            self.schedule(
                interface,
                Some(from),
                direct_answers,
                now + delay,
                kind,
                Some(from),
            );
        }
    }

    /// A probe from another host, for a name we may hold. Probing it
    /// ourselves: settled by the tiebreak (§8.2). Holding it: defended
    /// at once (§6, §8.1). Returns whether the name is one of ours here
    /// (probed or held), so not to be answered as a question too.
    fn probe_seen(
        &mut self,
        interface: IfIndex,
        owner: Owner,
        question: &Question,
        proposed: &[Record],
        from: SocketAddr,
        now: u64,
    ) -> bool {
        let Some(phase) = self.claim(owner).and_then(|c| c.phase(interface)) else {
            return false;
        };
        let mine = self.proposals(owner, interface);
        let order = tiebreak(&mine, proposed);
        match phase {
            Phase::Probing { .. } => {
                // Lexicographically earlier: wait a second, then probe
                // afresh.
                if order == Ordering::Less {
                    if let Some(claim) = self.claim_mut(owner) {
                        claim.set(
                            interface,
                            Phase::Probing {
                                sent: 0,
                                at: now + DEFER,
                            },
                        );
                    }
                }
            }
            _ => {
                // The same records (our own probe heard back, or a
                // twin): nothing to defend.
                if order == Ordering::Equal {
                    return true;
                }
                let defense: Vec<Record> = self
                    .owner_records(owner, interface)
                    .into_iter()
                    .filter(|r| r.cache_flush)
                    .collect();
                // §5.4: a QU probe is answered by unicast, and by
                // multicast too unless multicast within a quarter TTL.
                let quarter = HOST_TTL as u64 * 1000 / 4;
                let recently = defense
                    .iter()
                    .all(|r| self.multicast_within(interface, r, now, quarter));
                if question.unicast_response {
                    self.schedule(
                        interface,
                        Some(from),
                        defense.clone(),
                        now,
                        Kind::Defense,
                        None,
                    );
                }
                if !question.unicast_response || !recently {
                    self.schedule(interface, None, defense, now, Kind::Defense, None);
                }
            }
        }
        true
    }

    fn legacy_reply(
        &mut self,
        interface: IfIndex,
        from: SocketAddr,
        query: &Message,
        answers: Vec<Record>,
        published: &[Record],
        now: u64,
    ) {
        if answers.is_empty() {
            return;
        }
        // §6.7: TTLs of at most ten seconds and no cache-flush bit.
        let legacy = |mut r: Record| {
            r.ttl = r.ttl.min(LEGACY_TTL);
            r.cache_flush = false;
            r
        };
        let additionals: Vec<Record> = Self::additionals(&answers, published)
            .into_iter()
            .map(legacy)
            .collect();
        let answers: Vec<Record> = answers.into_iter().map(legacy).collect();
        // §6.7: the ID and the questions repeated, as a DNS server would.
        let mut reply = Message::response();
        reply.id = query.id;
        reply.recursion_desired = query.recursion_desired;
        reply.questions = query.questions.clone();
        let size = query
            .edns
            .as_ref()
            .map_or(LEGACY_MESSAGE, |e| e.udp_payload_size as usize)
            .clamp(LEGACY_MESSAGE, self.limits.max_message_len);
        let mut messages = self.pack(&reply, answers, additionals, Some(size));
        if messages.is_empty() {
            return;
        }
        let mut first = messages.swap_remove(0);
        // What did not fit is cut, as a DNS server would say.
        first.truncated = !messages.is_empty();
        self.queue(interface, from, &first, now);
    }

    /// Queues answers to go at `due`, merged with the answers already
    /// waiting for the same interface and destination (§6.4).
    fn schedule(
        &mut self,
        interface: IfIndex,
        to: Option<SocketAddr>,
        answers: Vec<Record>,
        due: u64,
        kind: Kind,
        asker: Option<SocketAddr>,
    ) {
        if let Some(pending) = self
            .pending
            .iter_mut()
            .find(|p| p.interface == interface && p.to == to && p.kind == kind)
        {
            for record in answers {
                push_new(&mut pending.answers, record);
            }
            pending.due = pending.due.min(due);
            if pending.asker != asker {
                pending.asker = None;
            }
            return;
        }
        if self.pending.len() >= self.limits.max_pending {
            return;
        }
        self.pending.push(Pending {
            interface,
            due,
            to,
            answers,
            kind,
            asker,
        });
    }

    // Packets out.

    /// Everything due by `now`: probes, announcements and answers.
    fn tick(&mut self, now: u64) {
        let indexes: Vec<IfIndex> = self.interfaces.iter().map(|i| i.index).collect();
        for interface in indexes {
            let mut probes: Vec<(Question, Vec<Record>)> = Vec::new();
            // Each with the interval it may be multicast at.
            let mut out: Vec<(Record, u64)> = Vec::new();
            for owner in self.owners() {
                let Some(mut phase) = self.claim(owner).and_then(|c| c.phase(interface)) else {
                    continue;
                };
                if let Phase::Probing { sent, at } = phase {
                    if at <= now {
                        if sent < PROBES {
                            // §8.1: ANY, for every type of the name. Sent QM,
                            // not QU as §8.1 suggests: a unicast reply to
                            // port 5353 may reach another responder's socket
                            // on this machine instead of ours.
                            let name = self.claim(owner).map(|c| c.name.clone());
                            if let Some(name) = name {
                                probes.push((
                                    Question::new(name, TYPE_ANY),
                                    self.proposals(owner, interface),
                                ));
                            }
                            phase = Phase::Probing {
                                sent: sent + 1,
                                at: now + PROBE_INTERVAL,
                            };
                        } else {
                            phase = Phase::Announcing { sent: 0, at: now };
                        }
                    }
                }
                if let Phase::Announcing { sent, at } = phase {
                    if at <= now {
                        // §8.3: every record, in the answers.
                        for record in self.owner_records(owner, interface) {
                            out.push((record, MULTICAST_INTERVAL));
                        }
                        phase = if sent + 1 >= ANNOUNCEMENTS {
                            Phase::Live
                        } else {
                            Phase::Announcing {
                                sent: sent + 1,
                                at: now + ANNOUNCE_INTERVAL,
                            }
                        };
                        self.report_live(owner);
                    }
                }
                if let Some(claim) = self.claim_mut(owner) {
                    claim.set(interface, phase);
                }
            }
            let mut direct: Vec<(SocketAddr, Vec<Record>)> = Vec::new();
            let published = self.published(interface);
            let mut waiting = Vec::new();
            for mut pending in core::mem::take(&mut self.pending) {
                if pending.interface != interface || pending.due > now {
                    waiting.push(pending);
                    continue;
                }
                // What is still ours, as it now is.
                let current: Vec<Record> = pending
                    .answers
                    .iter()
                    .filter_map(|a| published.iter().find(|r| same(r, a)).cloned())
                    .collect();
                if current.is_empty() {
                    continue;
                }
                match pending.to {
                    Some(to) => direct.push((to, current)),
                    None if pending.kind == Kind::Defense => {
                        // §6: defending, at most every 250 ms.
                        let last = current
                            .iter()
                            .filter_map(|r| self.last_multicast(interface, r))
                            .max();
                        match last {
                            Some(last) if now < last + DEFENSE_INTERVAL => {
                                pending.due = last + DEFENSE_INTERVAL;
                                pending.answers = current;
                                waiting.push(pending);
                            }
                            _ => out.extend(current.into_iter().map(|r| (r, DEFENSE_INTERVAL))),
                        }
                    }
                    None => out.extend(current.into_iter().map(|r| (r, MULTICAST_INTERVAL))),
                }
            }
            self.pending = waiting;
            self.send_probes(interface, probes, now);
            self.send_multicast(interface, out, now);
            for (to, answers) in direct {
                let additionals = Self::additionals(&answers, &published);
                for message in self.pack(&Message::response(), answers, additionals, None) {
                    self.queue(interface, to, &message, now);
                }
            }
        }
    }

    fn report_live(&mut self, owner: Owner) {
        let Owner::Service(index) = owner else {
            return;
        };
        let Some(service) = self.services.get_mut(index) else {
            return;
        };
        if service.claim.reported {
            return;
        }
        service.claim.reported = true;
        let event = ResponderEvent::Live {
            id: service.id,
            instance: service.spec.instance.clone(),
        };
        self.event(event);
    }

    fn send_probes(&mut self, interface: IfIndex, probes: Vec<(Question, Vec<Record>)>, now: u64) {
        let mut message = Message::query(Vec::new());
        for (question, proposed) in probes {
            let mut next = message.clone();
            next.questions.push(question.clone());
            next.authorities.extend(proposed.iter().cloned());
            if self.fits(&next, self.limits.max_message_len) || message.questions.is_empty() {
                message = next;
            } else {
                self.queue(interface, group(), &message, now);
                message = Message::query(vec![question]);
                message.authorities = proposed;
            }
        }
        if !message.questions.is_empty() {
            self.queue(interface, group(), &message, now);
        }
    }

    /// Multicasts answers, each at most once per its interval (RFC 6762
    /// §6), with their additional records.
    fn send_multicast(&mut self, interface: IfIndex, out: Vec<(Record, u64)>, now: u64) {
        let mut answers: Vec<Record> = Vec::new();
        for (record, interval) in out {
            if !self.multicast_within(interface, &record, now, interval) {
                push_new(&mut answers, record);
            }
        }
        if answers.is_empty() {
            return;
        }
        self.mark_multicast(interface, &answers, now);
        let additionals = Self::additionals(&answers, &self.published(interface));
        for message in self.pack(&Message::response(), answers, additionals, None) {
            self.queue(interface, group(), &message, now);
        }
    }

    fn fits(&self, message: &Message, size: usize) -> bool {
        message.write().is_ok_and(|bytes| bytes.len() <= size)
    }

    /// Answers spread over as few messages as hold them within `size`
    /// (the limit when `None`), each message then given the additional
    /// records that fit. An answer too large to go alone is dropped.
    fn pack(
        &self,
        template: &Message,
        answers: Vec<Record>,
        additionals: Vec<Record>,
        size: Option<usize>,
    ) -> Vec<Message> {
        let size = size.unwrap_or(self.limits.max_message_len);
        if !self.fits(template, size) {
            return Vec::new();
        }
        let mut messages = Vec::new();
        let mut current = template.clone();
        for record in answers {
            current.answers.push(record);
            if self.fits(&current, size) {
                continue;
            }
            let Some(record) = current.answers.pop() else {
                continue;
            };
            if current.answers.is_empty() {
                continue;
            }
            messages.push(core::mem::replace(&mut current, template.clone()));
            current.answers.push(record);
            if !self.fits(&current, size) {
                current.answers.pop();
            }
        }
        if !current.answers.is_empty() {
            messages.push(current);
        }
        for message in &mut messages {
            for record in &additionals {
                if message.answers.iter().any(|a| same(a, record)) {
                    continue;
                }
                message.additionals.push(record.clone());
                if !self.fits(message, size) {
                    message.additionals.pop();
                }
            }
        }
        messages
    }
}

/// `_services._dns-sd._udp.<domain>` for a type `<service>.<domain>`
/// (RFC 6763 §9).
fn services_name(type_name: &Name) -> Name {
    let head: [&[u8]; 3] = [b"_services", b"_dns-sd", b"_udp"];
    let domain = type_name.labels().skip(2);
    Name::from_labels(head.into_iter().chain(domain)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_count_and_stay_within_a_label() {
        assert_eq!(numbered("Mix"), ("Mix", 1));
        assert_eq!(numbered("Mix (2)"), ("Mix", 2));
        assert_eq!(numbered("Mix (1)"), ("Mix (1)", 1));
        assert_eq!(numbered("(3)"), ("(3)", 1));
        assert_eq!(numbered("Mix ()"), ("Mix ()", 1));
        assert_eq!(instance_text("Mix", 2), "Mix (2)");
        // 62 two-byte characters cut on a boundary.
        let long: String = core::iter::repeat_n('\u{e9}', 40).collect();
        let renamed = instance_text(&long, 12);
        assert!(renamed.len() <= MAX_LABEL);
        assert!(renamed.ends_with(" (12)"));
        assert_eq!(host_label(b"amp-1", 2), b"amp-1-2");
        assert_eq!(host_label(&[b'h'; 63], 3).len(), 63);
    }

    #[test]
    fn services_name_keeps_the_domain() {
        assert_eq!(
            services_name(&Name::new("_oca._tcp.local").unwrap()),
            Name::new("_services._dns-sd._udp.local").unwrap()
        );
    }
}
