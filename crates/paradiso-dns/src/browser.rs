// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A DNS-SD service browser over multicast DNS, as a state machine with
//! no I/O and no clock (RFC 6762, RFC 6763).
//!
//! The caller owns the sockets and the time. Time is a `u64` of
//! monotonic milliseconds, passed in; a time earlier than one already
//! seen is taken as that one. Times saturate at `u64::MAX`, and no
//! query is sent at it.
//!
//! * Packets received on port 5353 go to [`Browser::handle`], with the
//!   interface they arrived on and their source.
//! * [`Browser::poll_transmit`] runs the timers and gives each query to
//!   send, to 224.0.0.251:5353 on its interface, from port 5353
//!   (RFC 6762 §5.2).
//! * [`Browser::poll_event`] gives what was found, changed or lost.
//! * [`Browser::next_deadline`] says when to call `poll_transmit` again
//!   if no packet comes first.
//!
//! What the caller must judge, since only it can see them (each is a
//! rule of RFC 6762 the browser relies on):
//!
//! * Unicast responses: this browser never asks for one (it never sets
//!   the QU bit, §5.4), so §6 says every unicast response is to be
//!   ignored. Pass only packets sent to 224.0.0.251.
//! * The source check of §11: a packet sent to 224.0.0.251 is from the
//!   local link whatever its source address.
//! * The interface a packet arrived on (`IP_PKTINFO` or the like), so
//!   that what is found on one link is not mixed with another (§14).
//!
//! What the browser checks itself: that the source port is 5353 (§6),
//! that the source is IPv4 (only IPv4 is browsed, for now), that the
//! interface was brought up with [`Browser::interface_up`], and that the
//! message is a response (records in a query's known-answer list are
//! not cached, §7.1) with opcode 0 (§18.3) and response code 0 (§18.11).
//! Its questions in a response are ignored (§6).
//!
//! Every packet is taken as hostile. All that grows with what arrives
//! is bounded by [`BrowseLimits`]; what is dropped at a bound is counted
//! in [`Browser::dropped`]. Only records for an instance of a browsed
//! type are kept: the PTR naming it, its SRV and TXT, and the A records
//! of the hosts its SRV records name.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Reverse;
use core::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};

use crate::message::{
    Error, Message, Question, Record, RecordData, Txt, CLASS_IN, TYPE_A, TYPE_PTR, TYPE_SRV,
    TYPE_TXT,
};
use crate::name::Name;

/// The multicast DNS port (RFC 6762 §3).
const MDNS_PORT: u16 = 5353;
/// The multicast DNS IPv4 group (RFC 6762 §3).
const MDNS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
/// The first query of a series waits 20-120 ms (RFC 6762 §5.2).
const FIRST_DELAY_MIN: u64 = 20;
const FIRST_DELAY_SPAN: u64 = 101;
/// At least one second between the first two queries, then at least
/// twice as long each time (RFC 6762 §5.2).
const FIRST_INTERVAL: u64 = 1_000;
/// "a querier MAY cap the interval to a maximum of 60 minutes"
/// (RFC 6762 §5.2).
const MAX_INTERVAL: u64 = 3_600_000;
/// Refresh queries at 80, 85, 90 and 95 % of a record's lifetime, each
/// with up to 2 % more at random (RFC 6762 §5.2).
const REFRESH_PERCENT: [u64; 4] = [80, 85, 90, 95];
const REFRESH_JITTER_PERCENT: u64 = 2;
/// A goodbye (TTL 0) leaves a record one second (RFC 6762 §10.1); so does
/// a cache flush, to records received more than one second before it
/// (§10.2).
const GRACE: u64 = 1_000;
/// Times saturate here: a query put off this far is never sent.
const NEVER: u64 = u64::MAX;

/// A network interface, as the operating system numbers it (the
/// `ifindex` of `if_nametoindex`). The browser only tells interfaces
/// apart by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IfIndex(pub u32);

/// A kind of service to browse for: `_oca._tcp` in `local`, perhaps
/// narrowed to a subtype (RFC 6763 §4.1.2, §7.1).
///
/// Two compare equal without regard to ASCII case, as DNS names do
/// (RFC 6763 §7.1 says this of subtypes too).
#[derive(Debug, Clone)]
pub struct ServiceType {
    service: Name,
    subtype: Option<String>,
    domain: Name,
    /// `<service>.<domain>`: the parent of every instance's name.
    parent: Name,
    /// The name browsed: the parent, or `<subtype>._sub.<parent>`.
    browse: Name,
}

impl ServiceType {
    /// A service type: `service` is the two labels of RFC 6763 §4.1.2,
    /// each starting with `_` (`_oca._tcp`), and `domain` is where to
    /// look (`local`, the only domain multicast DNS serves). Fails with
    /// [`Error::BadLabel`] if `service` is not two such labels or the
    /// domain is empty, or [`Error::NameTooLong`] if the two together
    /// pass 255 bytes.
    pub fn new(service: &str, domain: &str) -> Result<Self, Error> {
        let service = Name::new(service)?;
        let domain = Name::new(domain)?;
        let two_labels = service.label_count() == 2
            && service.labels().all(|label| label.first() == Some(&b'_'));
        if !two_labels || domain.is_root() {
            return Err(Error::BadLabel);
        }
        let parent = Name::from_labels(service.labels().chain(domain.labels()))?;
        Ok(ServiceType {
            service,
            subtype: None,
            domain,
            browse: parent.clone(),
            parent,
        })
    }

    /// The same type narrowed to the instances that also advertise
    /// `subtype` (RFC 6763 §7.1): browsing then asks for
    /// `<subtype>._sub.<service>.<domain>`. The subtype is one label of
    /// 1 to 63 bytes, taken as it is (dots included).
    pub fn with_subtype(mut self, subtype: &str) -> Result<Self, Error> {
        self.browse = Name::from_labels(
            [subtype.as_bytes(), &b"_sub"[..]]
                .into_iter()
                .chain(self.parent.labels()),
        )?;
        self.subtype = Some(subtype.into());
        Ok(self)
    }

    /// The service's two labels, such as `_oca._tcp`.
    pub fn service(&self) -> &Name {
        &self.service
    }

    /// The subtype, if the type is narrowed to one.
    pub fn subtype(&self) -> Option<&str> {
        self.subtype.as_deref()
    }

    /// The domain, such as `local`.
    pub fn domain(&self) -> &Name {
        &self.domain
    }

    /// The name PTR records are asked for: `_oca._tcp.local`, or
    /// `_mixer._sub._oca._tcp.local` for a subtype.
    pub fn browse_name(&self) -> &Name {
        &self.browse
    }

    /// The name every instance of the service is directly under:
    /// `_oca._tcp.local`, with or without a subtype.
    pub fn instance_parent(&self) -> &Name {
        &self.parent
    }
}

impl PartialEq for ServiceType {
    fn eq(&self, other: &Self) -> bool {
        self.service == other.service
            && self.domain == other.domain
            && match (&self.subtype, &other.subtype) {
                (None, None) => true,
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                _ => false,
            }
    }
}

impl Eq for ServiceType {}

/// A service instance found on one interface, with all it takes to reach
/// it: its SRV record's host and port, that host's addresses, and its TXT
/// record (RFC 6763 §5, §6).
///
/// Non-exhaustive, so that fields can be added without breaking callers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServiceInfo {
    /// The instance's full name, `amp-1._oca._tcp.local`: what tells
    /// instances apart (without regard to ASCII case).
    pub name: Name,
    /// The instance's own label, `amp-1`, as text. RFC 6763 §4.1.1 asks
    /// for UTF-8; bytes that are not are shown as U+FFFD, so two names
    /// may show alike: tell them apart by [`ServiceInfo::name`].
    pub instance: String,
    /// The type it was found by browsing for.
    pub service: ServiceType,
    /// The interface it was seen on. An instance seen on two is reported
    /// once for each.
    pub interface: IfIndex,
    /// The host its SRV record names.
    pub host: Name,
    /// The host's IPv4 addresses on this interface, in ascending order;
    /// never empty when reported.
    pub addresses: Vec<IpAddr>,
    /// The port its SRV record names.
    pub port: u16,
    /// Its TXT record.
    pub txt: Txt,
}

impl ServiceInfo {
    /// An instance with no addresses and an empty TXT record; set the
    /// fields after.
    pub fn new(
        name: Name,
        service: ServiceType,
        interface: IfIndex,
        host: Name,
        port: u16,
    ) -> Self {
        ServiceInfo {
            instance: label_text(&name),
            name,
            service,
            interface,
            host,
            addresses: Vec::new(),
            port,
            txt: Txt::default(),
        }
    }
}

fn label_text(name: &Name) -> String {
    String::from_utf8_lossy(name.first_label().unwrap_or(&[])).into_owned()
}

/// What the browser has learned.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BrowseEvent {
    /// An instance can now be reached: its PTR, SRV, TXT and at least one
    /// address are known.
    Found(ServiceInfo),
    /// Something of an instance already found changed: host, port,
    /// addresses or TXT.
    Updated(ServiceInfo),
    /// An instance found before can no longer be reached: its PTR expired
    /// or was withdrawn, or its SRV, TXT or every address expired, or its
    /// interface went down. If its records come back, it is found again.
    #[non_exhaustive]
    Lost {
        /// The instance's full name.
        name: Name,
        /// Its label as text, as in [`ServiceInfo::instance`].
        instance: String,
        /// The type it was found by.
        service: ServiceType,
        /// The interface it was lost on.
        interface: IfIndex,
    },
}

/// A packet to send: always a query, to 224.0.0.251:5353 on `interface`,
/// to be sent from port 5353 (RFC 6762 §5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Transmit {
    /// The interface to send it on.
    pub interface: IfIndex,
    /// Where to send it.
    pub to: SocketAddr,
    /// The message.
    pub bytes: Vec<u8>,
}

/// The bounds on what the browser holds. Each says what is dropped when
/// it is reached; [`Browser::dropped`] counts it.
///
/// Non-exhaustive: start from `BrowseLimits::default()` and set fields.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BrowseLimits {
    /// Interfaces browsed at once. Default 16. Past it,
    /// [`Browser::interface_up`] does nothing.
    pub max_interfaces: usize,
    /// Service types browsed. Default 32. Types past it given to
    /// [`Browser::new`] are left out (repeats are left out first).
    pub max_services: usize,
    /// Instances tracked, over all interfaces and types, found or still
    /// being resolved. Default 256. A PTR for a new instance past it
    /// takes the place of the instance being resolved that was first
    /// seen longest ago; an instance that has been reported found (and
    /// not lost) is never displaced. If every place holds one, the new
    /// PTR is dropped.
    pub max_instances: usize,
    /// SRV records kept for one instance, and TXT records likewise.
    /// Default 4 (one is usual). Past it, a new record is dropped, unless
    /// one already held has been flushed or withdrawn and is in its last
    /// second: that one goes first.
    pub max_records_per_set: usize,
    /// A records kept for one host on one interface. Default 8. Past it,
    /// as for `max_records_per_set`: a new address is dropped unless one
    /// held is in its last second; live addresses are not displaced.
    pub max_addresses_per_host: usize,
    /// The longest TXT record kept, in bytes of record data. Default
    /// 1300, what RFC 6763 §6.2 says fits one Ethernet packet. Longer
    /// ones are dropped, so the instance is not found.
    pub max_txt_len: usize,
    /// Questions waiting to be asked to resolve instances (SRV, TXT and
    /// A), over all interfaces. Default 64. Past it, a question is not
    /// queued until one ends; the browse questions, one per type and
    /// interface, do not count.
    pub max_questions: usize,
    /// Packets waiting for [`Browser::poll_transmit`]. Default 32. Past
    /// it, a packet is dropped; its questions are asked again at their
    /// next time.
    pub max_transmits: usize,
    /// Events waiting for [`Browser::poll_event`]. Default 1024. Past it,
    /// an event is dropped; [`Browser::instances`] still tells what is
    /// found.
    pub max_events: usize,
    /// The longest query sent, in bytes. Default 1472: a 1500-byte
    /// Ethernet packet less the IPv4 and UDP headers (RFC 6762 §17).
    /// Known answers that do not fit go in further packets (§7.2).
    pub max_message_len: usize,
}

impl Default for BrowseLimits {
    fn default() -> Self {
        BrowseLimits {
            max_interfaces: 16,
            max_services: 32,
            max_instances: 256,
            max_records_per_set: 4,
            max_addresses_per_host: 8,
            max_txt_len: 1300,
            max_questions: 64,
            max_transmits: 32,
            max_events: 1024,
            max_message_len: 1472,
        }
    }
}

/// What has been dropped at each bound of [`BrowseLimits`] since the
/// browser was made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Dropped {
    /// Interfaces not browsed: past `max_interfaces`.
    pub interfaces: u64,
    /// Service types left out: past `max_services`, or repeated.
    pub services: u64,
    /// Instances displaced or not taken: past `max_instances`.
    pub instances: u64,
    /// Records not kept: past `max_records_per_set`,
    /// `max_addresses_per_host` or `max_txt_len`.
    pub records: u64,
    /// Times a question could not be queued: past `max_questions`.
    pub questions: u64,
    /// Packets not queued: past `max_transmits`.
    pub transmits: u64,
    /// Events not queued: past `max_events`.
    pub events: u64,
}

/// A name as a key: its bytes in full, lower case, so that names equal
/// without regard to ASCII case are the same key.
type Key = Vec<u8>;

fn key(name: &Name) -> Key {
    name.as_wire().to_ascii_lowercase()
}

/// A record held, with its clock.
#[derive(Debug, Clone)]
struct Cached {
    /// The name as received, to be sent back in known answers.
    name: Name,
    data: RecordData,
    /// The TTL it came with, in ms.
    ttl_ms: u64,
    received: u64,
    expires: u64,
    /// When to ask for it again (RFC 6762 §5.2), if at all.
    refresh: Option<u64>,
    /// How many of the four refresh times have passed.
    stage: usize,
    /// Withdrawn (TTL 0) or flushed: in its last second, not refreshed,
    /// not given as a known answer.
    doomed: bool,
}

/// What one interface holds: records by type and name.
#[derive(Debug, Default)]
struct Cache {
    sets: BTreeMap<(u16, Key), Vec<Cached>>,
}

#[derive(Debug)]
struct Instance {
    name: Name,
    /// When its PTR was first taken: the oldest unresolved instance is
    /// the first displaced.
    since: u64,
    /// What was last reported, if it is found.
    reported: Option<ServiceInfo>,
}

#[derive(Debug)]
struct Query {
    name: Name,
    next_at: u64,
    interval: u64,
    /// A browse question, asked for as long as the interface is up;
    /// otherwise a question to resolve an instance, asked while the
    /// answer is missing.
    browse: bool,
}

/// A small generator for the random delays RFC 6762 asks for, so that
/// queriers started together do not stay together. Not for secrets.
#[derive(Debug)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*.
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            0
        } else {
            self.next() % bound
        }
    }

    fn mix(&mut self, value: u64) {
        self.0 = (self.0 ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    }
}

/// Where an [`upsert`] left a record.
#[derive(PartialEq, Eq)]
enum Taken {
    Kept,
    Dropped,
}

/// A DNS-SD browser for some service types on some interfaces.
///
/// For each type on each interface it asks for the type's PTR records,
/// first after 20-120 ms and then at intervals doubling from one second
/// to at most an hour, with what it already knows as known answers
/// (RFC 6762 §5.2, §7.1). For each instance a PTR names it asks for the
/// SRV and TXT records that are missing, then the A records of the SRV
/// record's host, on the same schedule; and it asks again for every
/// record it holds at 80, 85, 90 and 95 % of its TTL. It reports an
/// instance once it has all of them.
#[derive(Debug)]
pub struct Browser {
    types: Vec<ServiceType>,
    /// Each type's browse name as a key, by index.
    browse_keys: Vec<Key>,
    limits: BrowseLimits,
    caches: BTreeMap<IfIndex, Cache>,
    /// By interface, type (its index) and instance name.
    instances: BTreeMap<(IfIndex, usize, Key), Instance>,
    /// By interface, question type and name.
    queries: BTreeMap<(IfIndex, u16, Key), Query>,
    transmits: VecDeque<Transmit>,
    events: VecDeque<BrowseEvent>,
    rng: Rng,
    now: u64,
    dropped: Dropped,
}

impl Browser {
    /// A browser for `types`, on no interface yet: see
    /// [`Browser::interface_up`].
    pub fn new(types: Vec<ServiceType>, limits: BrowseLimits) -> Self {
        let mut dropped = Dropped::default();
        let mut kept: Vec<ServiceType> = Vec::new();
        for service in types {
            if kept.len() >= limits.max_services || kept.iter().any(|t| t.browse == service.browse)
            {
                dropped.services += 1;
            } else {
                kept.push(service);
            }
        }
        Browser {
            browse_keys: kept.iter().map(|t| key(&t.browse)).collect(),
            types: kept,
            limits,
            caches: BTreeMap::new(),
            instances: BTreeMap::new(),
            queries: BTreeMap::new(),
            transmits: VecDeque::new(),
            events: VecDeque::new(),
            rng: Rng(0x853c_49e6_748f_ea9b),
            now: 0,
            dropped,
        }
    }

    /// The types browsed for.
    pub fn types(&self) -> &[ServiceType] {
        &self.types
    }

    /// Starts browsing on `interface`: the first query of each type goes
    /// 20-120 ms later. `addresses` are the interface's own; the browser
    /// only stirs them into its random delays, so that hosts started
    /// together query apart. Bringing up an interface already up changes
    /// nothing else.
    pub fn interface_up(&mut self, interface: IfIndex, addresses: &[Ipv4Addr], now: u64) {
        let now = self.clock(now);
        self.rng.mix(u64::from(interface.0));
        for address in addresses {
            self.rng.mix(u64::from(u32::from(*address)));
        }
        self.rng.mix(now);
        if self.caches.contains_key(&interface) {
            return;
        }
        if self.caches.len() >= self.limits.max_interfaces {
            self.dropped.interfaces += 1;
            return;
        }
        self.caches.insert(interface, Cache::default());
        for (index, service) in self.types.iter().enumerate() {
            let next_at = now.saturating_add(FIRST_DELAY_MIN + self.rng.below(FIRST_DELAY_SPAN));
            self.queries.insert(
                (interface, TYPE_PTR, self.browse_keys[index].clone()),
                Query {
                    name: service.browse.clone(),
                    next_at,
                    interval: FIRST_INTERVAL,
                    browse: true,
                },
            );
        }
    }

    /// Stops browsing on `interface` and forgets what was learned there
    /// at once (RFC 6762 §10.3): each instance found on it is reported
    /// lost.
    pub fn interface_down(&mut self, interface: IfIndex, now: u64) {
        self.clock(now);
        self.caches.remove(&interface);
        self.queries.retain(|(at, _, _), _| *at != interface);
        let gone: Vec<_> = self
            .instances
            .keys()
            .filter(|(at, _, _)| *at == interface)
            .cloned()
            .collect();
        for k in gone {
            if let Some(Instance {
                reported: Some(info),
                ..
            }) = self.instances.remove(&k)
            {
                self.push_event(lost(info));
            }
        }
    }

    /// Takes a packet received on `interface` from `from`. See the
    /// module's documentation for what is checked here and what the
    /// caller must check.
    pub fn handle(&mut self, interface: IfIndex, from: SocketAddr, bytes: &[u8], now: u64) {
        let now = self.clock(now);
        self.expire(now);
        self.take(interface, from, bytes, now);
        self.update(now);
    }

    /// Runs the timers up to `now`: records whose time is up are
    /// dropped, instances they leave unreachable are reported lost, and
    /// the queries due are queued. [`Browser::poll_transmit`] does this
    /// first itself.
    pub fn handle_timeout(&mut self, now: u64) {
        let now = self.clock(now);
        self.expire(now);
        self.update(now);

        let mut due: BTreeMap<(IfIndex, u16, Key), Name> = BTreeMap::new();
        for ((interface, record_type, k), query) in &mut self.queries {
            // u64::MAX is never: time cannot pass it.
            if query.next_at <= now && query.next_at != NEVER {
                due.insert((*interface, *record_type, k.clone()), query.name.clone());
                query.next_at = now.saturating_add(query.interval);
                query.interval = query.interval.saturating_mul(2).min(MAX_INTERVAL);
            }
        }
        for (interface, cache) in &mut self.caches {
            for ((record_type, k), set) in &mut cache.sets {
                for cached in set.iter_mut() {
                    if cached.refresh.is_some_and(|at| at <= now) {
                        due.insert((*interface, *record_type, k.clone()), cached.name.clone());
                        // Past every refresh time that has gone by.
                        while cached.refresh.is_some_and(|at| at <= now) {
                            cached.stage += 1;
                            schedule(cached, &mut self.rng);
                        }
                    }
                }
            }
        }

        let mut by_interface: BTreeMap<IfIndex, Vec<(Name, u16)>> = BTreeMap::new();
        for ((interface, record_type, _), name) in due {
            by_interface
                .entry(interface)
                .or_default()
                .push((name, record_type));
        }
        for (interface, questions) in by_interface {
            self.queue_queries(interface, questions, now);
        }
    }

    /// The next packet to send, after running the timers up to `now`
    /// ([`Browser::handle_timeout`]). Call until it gives `None`.
    pub fn poll_transmit(&mut self, now: u64) -> Option<Transmit> {
        self.handle_timeout(now);
        self.transmits.pop_front()
    }

    /// The next event, if any.
    pub fn poll_event(&mut self) -> Option<BrowseEvent> {
        self.events.pop_front()
    }

    /// When to call [`Browser::poll_transmit`] next if no packet comes
    /// first: now, if packets are waiting; otherwise the next query,
    /// refresh or expiry. `None` if there is nothing to wait for (no
    /// interface up).
    pub fn next_deadline(&self) -> Option<u64> {
        if !self.transmits.is_empty() {
            return Some(self.now);
        }
        let queries = self
            .queries
            .values()
            .map(|q| q.next_at)
            .filter(|&t| t != NEVER);
        let records = self.caches.values().flat_map(|cache| {
            cache
                .sets
                .values()
                .flatten()
                .flat_map(|c| core::iter::once(c.expires).chain(c.refresh))
        });
        queries.chain(records).min()
    }

    /// Every instance found and not lost, as last reported.
    pub fn instances(&self) -> impl Iterator<Item = &ServiceInfo> + '_ {
        self.instances.values().filter_map(|i| i.reported.as_ref())
    }

    /// What has been dropped at the bounds of [`BrowseLimits`].
    pub fn dropped(&self) -> Dropped {
        self.dropped
    }

    fn clock(&mut self, now: u64) -> u64 {
        self.now = self.now.max(now);
        self.now
    }

    fn push_event(&mut self, event: BrowseEvent) {
        if self.events.len() >= self.limits.max_events {
            self.dropped.events += 1;
        } else {
            self.events.push_back(event);
        }
    }

    /// Drops the records whose time is up.
    fn expire(&mut self, now: u64) {
        for cache in self.caches.values_mut() {
            cache.sets.retain(|_, set| {
                set.retain(|c| c.expires > now);
                !set.is_empty()
            });
        }
    }

    fn take(&mut self, interface: IfIndex, from: SocketAddr, bytes: &[u8], now: u64) {
        // RFC 6762 §6: "MUST silently ignore any Multicast DNS responses
        // they receive where the source UDP port is not 5353".
        if from.port() != MDNS_PORT || !from.is_ipv4() || !self.caches.contains_key(&interface) {
            return;
        }
        let Ok(message) = Message::parse(bytes) else {
            return;
        };
        // §7.1: a query's known answers are not to be cached; §18.3,
        // §18.11: other opcodes and response codes are ignored.
        if !message.response || message.opcode != 0 || message.rcode != 0 {
            return;
        }
        // §6 and §12 of RFC 6763: answers and additional records alike
        // (the authority section holds only what probes propose).
        let records: Vec<&Record> = message
            .answers
            .iter()
            .chain(&message.additionals)
            .filter(|r| r.class == CLASS_IN)
            .collect();
        // PTRs first, so that the SRV and TXT records after them are for
        // a known instance; SRVs before As, likewise.
        for record in &records {
            if let RecordData::Ptr(target) = &record.data {
                self.take_ptr(interface, record, target, now);
            }
        }
        for record in &records {
            if matches!(record.data, RecordData::Srv { .. } | RecordData::Txt(_)) {
                self.take_instance_record(interface, record, now);
            }
        }
        for record in &records {
            if matches!(record.data, RecordData::A(_)) {
                self.take_address(interface, record, now);
            }
        }
    }

    fn take_ptr(&mut self, interface: IfIndex, record: &Record, target: &Name, now: u64) {
        let Some(ty) = self
            .types
            .iter()
            .position(|t| t.browse == record.name && target.is_instance_of(&t.parent))
        else {
            return;
        };
        let ptr_key = key(&record.name);
        if record.ttl == 0 {
            if let Some(cache) = self.caches.get_mut(&interface) {
                goodbye(cache, TYPE_PTR, ptr_key, &record.data, now);
            }
            return;
        }
        let instance_key = (interface, ty, key(target));
        if !self.instances.contains_key(&instance_key) {
            if self.instances.len() >= self.limits.max_instances && !self.displace_one() {
                self.dropped.instances += 1;
                return;
            }
            self.instances.insert(
                instance_key,
                Instance {
                    name: target.clone(),
                    since: now,
                    reported: None,
                },
            );
        }
        if let Some(cache) = self.caches.get_mut(&interface) {
            // A browse PTR is a shared record (RFC 6763 §4.1): the
            // cache-flush bit must never be set on one (RFC 6762 §10.2),
            // and is not obeyed, so one packet cannot flush every other
            // instance. One PTR per instance, so no bound of its own.
            upsert(
                cache,
                record,
                ptr_key,
                false,
                usize::MAX,
                now,
                &mut self.rng,
            );
        }
    }

    /// Makes room for a new instance: drops the unresolved one seen
    /// first, with its PTR. False if every instance is resolved.
    fn displace_one(&mut self) -> bool {
        let Some(victim) = self
            .instances
            .iter()
            .filter(|(_, i)| i.reported.is_none())
            .min_by_key(|(_, i)| i.since)
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        self.dropped.instances += 1;
        let (interface, ty, _) = victim;
        let Some(gone) = self.instances.remove(&victim) else {
            return false;
        };
        if let (Some(cache), Some(browse)) =
            (self.caches.get_mut(&interface), self.browse_keys.get(ty))
        {
            if let Some(set) = cache.sets.get_mut(&(TYPE_PTR, browse.clone())) {
                set.retain(|c| !matches!(&c.data, RecordData::Ptr(t) if *t == gone.name));
            }
        }
        true
    }

    fn take_instance_record(&mut self, interface: IfIndex, record: &Record, now: u64) {
        let k = key(&record.name);
        let known = (0..self.types.len())
            .any(|ty| self.instances.contains_key(&(interface, ty, k.clone())));
        if !known {
            return;
        }
        if let RecordData::Txt(txt) = &record.data {
            if txt_len(txt) > self.limits.max_txt_len {
                self.dropped.records += 1;
                return;
            }
        }
        let Some(cache) = self.caches.get_mut(&interface) else {
            return;
        };
        let cap = self.limits.max_records_per_set;
        if upsert(
            cache,
            record,
            k,
            record.cache_flush,
            cap,
            now,
            &mut self.rng,
        ) == Taken::Dropped
        {
            self.dropped.records += 1;
        }
    }

    fn take_address(&mut self, interface: IfIndex, record: &Record, now: u64) {
        let Some(cache) = self.caches.get_mut(&interface) else {
            return;
        };
        let wanted = srv_records(cache).any(|(_, target)| *target == record.name);
        if !wanted {
            return;
        }
        let cap = self.limits.max_addresses_per_host;
        let k = key(&record.name);
        if upsert(
            cache,
            record,
            k,
            record.cache_flush,
            cap,
            now,
            &mut self.rng,
        ) == Taken::Dropped
        {
            self.dropped.records += 1;
        }
    }

    /// After anything changed: drops instances with no PTR left and the
    /// records no instance needs, reports what changed, and sets which
    /// questions to ask to resolve the rest.
    fn update(&mut self, now: u64) {
        // Instances whose PTR is gone.
        let gone: Vec<_> = self
            .instances
            .iter()
            .filter(|((interface, ty, _), instance)| {
                let ptr = self
                    .caches
                    .get(interface)
                    .zip(self.browse_keys.get(*ty))
                    .and_then(|(cache, browse)| cache.sets.get(&(TYPE_PTR, browse.clone())));
                !ptr.is_some_and(|set| {
                    set.iter()
                        .any(|c| matches!(&c.data, RecordData::Ptr(t) if *t == instance.name))
                })
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in gone {
            if let Some(Instance {
                reported: Some(info),
                ..
            }) = self.instances.remove(&k)
            {
                self.push_event(lost(info));
            }
        }

        // Records no instance needs: SRV and TXT of instances not
        // tracked, A records of hosts no SRV names (RFC 6762 §5.2: no
        // refresh without an interest).
        let types = self.types.len();
        for (interface, cache) in &mut self.caches {
            let instances = &self.instances;
            cache.sets.retain(|(record_type, k), _| match *record_type {
                TYPE_SRV | TYPE_TXT => {
                    (0..types).any(|ty| instances.contains_key(&(*interface, ty, k.clone())))
                }
                _ => true,
            });
            let hosts: BTreeSet<Key> = srv_records(cache).map(|(_, t)| key(t)).collect();
            cache
                .sets
                .retain(|(record_type, k), _| *record_type != TYPE_A || hosts.contains(k));
        }

        // What each instance is now; what to ask for those not resolved.
        let mut events = Vec::new();
        let mut wanted: BTreeMap<(IfIndex, u16, Key), Name> = BTreeMap::new();
        for ((interface, ty, k), instance) in &mut self.instances {
            let (Some(cache), Some(service)) = (self.caches.get(interface), self.types.get(*ty))
            else {
                continue;
            };
            let info = resolve(cache, k, &instance.name, service, *interface);
            match (&instance.reported, &info) {
                (None, Some(new)) => events.push(BrowseEvent::Found(new.clone())),
                (Some(old), Some(new)) if old != new => {
                    events.push(BrowseEvent::Updated(new.clone()))
                }
                (Some(old), None) => events.push(lost(old.clone())),
                _ => {}
            }
            if info.is_none() {
                for record_type in [TYPE_SRV, TYPE_TXT] {
                    if !cache.sets.contains_key(&(record_type, k.clone())) {
                        wanted.insert((*interface, record_type, k.clone()), instance.name.clone());
                    }
                }
                if let Some(set) = cache.sets.get(&(TYPE_SRV, k.clone())) {
                    for target in set.iter().filter_map(|c| srv_target(&c.data)) {
                        let host = key(target);
                        if !cache.sets.contains_key(&(TYPE_A, host.clone())) {
                            wanted.insert((*interface, TYPE_A, host), target.clone());
                        }
                    }
                }
            }
            instance.reported = info;
        }
        for event in events {
            self.push_event(event);
        }

        // Questions to resolve: those answered end (RFC 6762 §5.2: a
        // unique answer ends the series); new ones start in 20-120 ms,
        // all at the same time so that they share packets (§5.3).
        self.queries
            .retain(|k, q| q.browse || wanted.contains_key(k));
        let mut resolving = self.queries.values().filter(|q| !q.browse).count();
        let next_at = now.saturating_add(FIRST_DELAY_MIN + self.rng.below(FIRST_DELAY_SPAN));
        for (k, name) in wanted {
            if self.queries.contains_key(&k) {
                continue;
            }
            if resolving >= self.limits.max_questions {
                self.dropped.questions += 1;
                continue;
            }
            resolving += 1;
            self.queries.insert(
                k,
                Query {
                    name,
                    next_at,
                    interval: FIRST_INTERVAL,
                    browse: false,
                },
            );
        }
    }

    /// Queues the queries asking `questions` on `interface`, with the
    /// known answers to each: records held with more than half their TTL
    /// left, given with the TTL they have left and never the cache-flush
    /// bit (RFC 6762 §7.1, §10.2). Questions that do not fit one packet
    /// go in another; known answers that do not fit follow in packets of
    /// their own, each but the last with the TC bit (§7.2).
    fn queue_queries(&mut self, interface: IfIndex, questions: Vec<(Name, u16)>, now: u64) {
        let max = self.limits.max_message_len;
        let mut groups: Vec<Vec<(Name, u16)>> = Vec::new();
        let mut probe = Message::query(Vec::new());
        let mut group = Vec::new();
        for (name, record_type) in questions {
            probe
                .questions
                .push(Question::new(name.clone(), record_type));
            if size(&probe) > max && !group.is_empty() {
                groups.push(core::mem::take(&mut group));
                probe.questions.clear();
                probe
                    .questions
                    .push(Question::new(name.clone(), record_type));
            }
            group.push((name, record_type));
        }
        if !group.is_empty() {
            groups.push(group);
        }

        let mut packets = Vec::new();
        for group in groups {
            let mut known = Vec::new();
            if let Some(cache) = self.caches.get(&interface) {
                for (name, record_type) in &group {
                    let Some(set) = cache.sets.get(&(*record_type, key(name))) else {
                        continue;
                    };
                    for cached in set {
                        let left = cached.expires.saturating_sub(now);
                        if !cached.doomed && left.saturating_mul(2) > cached.ttl_ms {
                            let ttl = u32::try_from(left / 1000).unwrap_or(u32::MAX);
                            known.push(Record::new(cached.name.clone(), ttl, cached.data.clone()));
                        }
                    }
                }
            }
            let questions = group
                .into_iter()
                .map(|(name, record_type)| Question::new(name, record_type))
                .collect();
            let mut message = Message::query(questions);
            for record in known {
                message.answers.push(record);
                if size(&message) <= max {
                    continue;
                }
                let Some(record) = message.answers.pop() else {
                    continue;
                };
                if message.questions.is_empty() && message.answers.is_empty() {
                    // Too big to send alone: left out.
                    continue;
                }
                message.truncated = true;
                packets.push(core::mem::replace(&mut message, Message::query(Vec::new())));
                message.answers.push(record);
                if size(&message) > max {
                    message.answers.clear();
                }
            }
            if !message.questions.is_empty() || !message.answers.is_empty() {
                packets.push(message);
            }
        }

        for packet in packets {
            let Ok(bytes) = packet.write() else {
                continue;
            };
            if self.transmits.len() >= self.limits.max_transmits {
                self.dropped.transmits += 1;
                continue;
            }
            self.transmits.push_back(Transmit {
                interface,
                to: SocketAddr::V4(SocketAddrV4::new(MDNS_GROUP, MDNS_PORT)),
                bytes,
            });
        }
    }
}

fn lost(info: ServiceInfo) -> BrowseEvent {
    BrowseEvent::Lost {
        name: info.name,
        instance: info.instance,
        service: info.service,
        interface: info.interface,
    }
}

fn size(message: &Message) -> usize {
    message.write().map_or(usize::MAX, |bytes| bytes.len())
}

fn txt_len(txt: &Txt) -> usize {
    txt.strings().map(|s| s.len() + 1).sum()
}

fn srv_target(data: &RecordData) -> Option<&Name> {
    match data {
        RecordData::Srv { target, .. } => Some(target),
        _ => None,
    }
}

/// Every SRV record held, with its target.
fn srv_records(cache: &Cache) -> impl Iterator<Item = (&Cached, &Name)> + '_ {
    cache
        .sets
        .iter()
        .filter(|((record_type, _), _)| *record_type == TYPE_SRV)
        .flat_map(|(_, set)| set)
        .filter_map(|c| srv_target(&c.data).map(|t| (c, t)))
}

/// Sets when to ask for `cached` again: the refresh time of its stage
/// (RFC 6762 §5.2), or never once all four have passed or it is in its
/// last second.
fn schedule(cached: &mut Cached, rng: &mut Rng) {
    cached.refresh = match REFRESH_PERCENT.get(cached.stage) {
        Some(percent) if !cached.doomed => {
            let at = cached.ttl_ms * percent / 100;
            let jitter = rng.below(cached.ttl_ms * REFRESH_JITTER_PERCENT / 100 + 1);
            Some(cached.received.saturating_add(at + jitter))
        }
        _ => None,
    };
}

/// Puts `cached` in its last second.
fn doom(cached: &mut Cached, now: u64) {
    cached.expires = cached.expires.min(now.saturating_add(GRACE));
    cached.doomed = true;
    cached.refresh = None;
}

/// A goodbye: the record, if held, has one second left (RFC 6762 §10.1).
fn goodbye(cache: &mut Cache, record_type: u16, k: Key, data: &RecordData, now: u64) {
    if let Some(set) = cache.sets.get_mut(&(record_type, k)) {
        for cached in set.iter_mut().filter(|c| c.data == *data) {
            doom(cached, now);
        }
    }
}

/// Takes `record` into its set, of at most `cap` records.
fn upsert(
    cache: &mut Cache,
    record: &Record,
    k: Key,
    flush: bool,
    cap: usize,
    now: u64,
    rng: &mut Rng,
) -> Taken {
    let record_type = record.record_type();
    if record.ttl == 0 {
        goodbye(cache, record_type, k, &record.data, now);
        return Taken::Kept;
    }
    let set = cache.sets.entry((record_type, k)).or_default();
    if flush {
        // RFC 6762 §10.2: the others of this name and type, received more
        // than a second ago, have one second left.
        for cached in set.iter_mut() {
            if cached.data != record.data && now.saturating_sub(cached.received) > GRACE {
                doom(cached, now);
            }
        }
    }
    let ttl_ms = u64::from(record.ttl) * 1000;
    if let Some(cached) = set.iter_mut().find(|c| c.data == record.data) {
        cached.name = record.name.clone();
        cached.ttl_ms = ttl_ms;
        cached.received = now;
        cached.expires = now.saturating_add(ttl_ms);
        cached.doomed = false;
        cached.stage = 0;
        schedule(cached, rng);
        return Taken::Kept;
    }
    if set.len() >= cap {
        // Only a record in its last second gives way.
        let last = set
            .iter()
            .enumerate()
            .filter(|(_, c)| c.doomed)
            .min_by_key(|(_, c)| c.expires)
            .map(|(at, _)| at);
        match last {
            Some(at) => {
                set.remove(at);
            }
            None => return Taken::Dropped,
        }
    }
    let mut cached = Cached {
        name: record.name.clone(),
        data: record.data.clone(),
        ttl_ms,
        received: now,
        expires: now.saturating_add(ttl_ms),
        refresh: None,
        stage: 0,
        doomed: false,
    };
    schedule(&mut cached, rng);
    set.push(cached);
    Taken::Kept
}

/// What an instance is, if all of it is held: the SRV record whose host
/// has an address (preferring one not in its last second, then the
/// lowest priority, then the latest), the TXT record (preferring one not
/// in its last second, then the latest), and that host's addresses.
fn resolve(
    cache: &Cache,
    k: &Key,
    name: &Name,
    service: &ServiceType,
    interface: IfIndex,
) -> Option<ServiceInfo> {
    let txt = cache
        .sets
        .get(&(TYPE_TXT, k.clone()))?
        .iter()
        .filter_map(|c| match &c.data {
            RecordData::Txt(txt) => Some((c, txt)),
            _ => None,
        })
        .max_by_key(|(c, _)| (!c.doomed, c.received))
        .map(|(_, txt)| txt)?;
    let (_, port, host, addresses) = cache
        .sets
        .get(&(TYPE_SRV, k.clone()))?
        .iter()
        .filter_map(|c| {
            let RecordData::Srv {
                priority,
                port,
                target,
                ..
            } = &c.data
            else {
                return None;
            };
            let addresses = addresses(cache, target);
            (!addresses.is_empty()).then(|| {
                let rank = (c.doomed, *priority, Reverse(c.received));
                (rank, *port, target, addresses)
            })
        })
        .min_by(|a, b| a.0.cmp(&b.0))?;
    let mut info = ServiceInfo::new(name.clone(), service.clone(), interface, host.clone(), port);
    info.addresses = addresses;
    info.txt = txt.clone();
    Some(info)
}

fn addresses(cache: &Cache, host: &Name) -> Vec<IpAddr> {
    let mut addresses: Vec<IpAddr> = cache
        .sets
        .get(&(TYPE_A, key(host)))
        .into_iter()
        .flatten()
        .filter_map(|c| match c.data {
            RecordData::A(address) => Some(IpAddr::V4(address)),
            _ => None,
        })
        .collect();
    addresses.sort();
    addresses.dedup();
    addresses
}
