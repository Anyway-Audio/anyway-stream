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
//!   conflict after announcing has the name checked again, still answered
//!   (see "Departures from the RFCs" below).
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
//! * A service's probe may run alongside the host name's, but nothing
//!   naming the host (an SRV record, [`ResponderEvent::Live`]) goes out
//!   until the host name is won on that interface. When the host name
//!   changes, every service's SRV waits for the new one to be won, then
//!   goes out with it (cache-flush, §10.2) in a fresh announcement; its
//!   PTR and TXT records are answered throughout.
//! * A probe or announcement that finds the queue of packets full waits
//!   for room rather than counting as sent: no name is answered as ours
//!   on an interface before three probes for it have left there.
//! * After fifteen conflicts within ten seconds, for any of the names,
//!   each probe attempt of the host's waits five seconds, and goes on
//!   waiting until ten seconds pass with no conflict (§8.1). This rule is
//!   the host's as a whole, as §8.1 has it: while it holds, a service
//!   registered meanwhile, with no conflict of its own, also waits, and
//!   goes live after about 5.8 s instead of 0.8 s. A lost simultaneous
//!   probe (§8.2) counts as a conflict.
//! * Against a slow, steady attacker, each name (the host's, or a
//!   service's, kept across its renames) has a rule of its own beyond
//!   §8.1: more than thirty conflicts within five minutes make its probe
//!   attempts wait fifteen seconds, until a minute passes with no
//!   conflict for it. Three probes an attempt: at most 12 probes a
//!   minute for the name's rename attempts.
//! * Both rules pace rename attempts, and the checks of a held name
//!   (below); neither ever leaves a held name unanswered.
//! * Unicast replies are rate limited (see [`ResponderLimits`]), so that
//!   a forged source address cannot turn this host into a reflector.
//!   The price: under a flood from many forged sources, a real legacy
//!   resolver gets nothing (none of 10 answered among 1000 forged
//!   addresses in a second); see [`ResponderLimits`].
//!
//! # Departures from the RFCs
//!
//! **A name we hold is defended while it is checked again.** RFC 6762
//! §9 has a responder that receives a conflicting record for a name it
//! holds "immediately reset its conflicted unique record to probing
//! state", so that the name goes unanswered until the probes are done.
//! Then a single forged packet a second keeps a host's address
//! unanswered nearly all the time (measured before this change: answered
//! 1.5 % of the time), and no new browser can reach its services. So:
//!
//! * A conflicting record for a name we hold (the host's or a service's)
//!   starts a check: three probes, as §8.1, while the name's records go
//!   on being answered and defended and its announcements stand.
//! * The check is contested, and the name given up (renamed, and for the
//!   host name the services' SRV held for the new one), only on two signs
//!   of another owner while its probes are out (from the first probe
//!   until 250 ms after the third): two packets with a conflicting record,
//!   or lost simultaneous probes (§8.2), or one of each. A real owner
//!   defends each of our three probes (§6 lets it multicast every 250 ms
//!   when defending); one forged packet in a window, however it is timed,
//!   does not take the name. Uncontested, the name is announced once more
//!   (cache-flush), to put right the caches the conflicting record
//!   reached.
//! * A check begins at most once each 5 s per name, counted from when its
//!   probing begins. A conflicting record that comes while a check runs is
//!   counted for the rate rules and starts nothing. One that comes within
//!   5 s of the last check is remembered: one more check (one per name
//!   and interface, not a queue) begins when the 5 s are up. A name's
//!   spacing starts afresh when it is renamed. So a held name is probed
//!   at most 3 times each 5 s (36 a minute), and announced at most once
//!   each 5 s.
//! * The rate rules above may delay a check (up to 15 s), but the name is
//!   answered meanwhile.
//! * A new name (first registered, or after a rename) is still not
//!   answered until its probes are done (§8.1).
//!
//! The cost: if another host really owns the name, it answers our first
//! check, so we go on using its name for at most about 750 ms after its
//! first conflicting record (one probe window and its replies), or, if a
//! check began within the last 5 s, that and up to 5 s more; while the
//! rate rules slow us, up to 15 s more again.
//!
//! Measured over ten minutes, a forged conflict every 1, 2, 5, 10 or
//! 10.5 s, with our own multicast heard back (as below): the address and
//! every service record answered 100 % of the time, no rename, at most
//! 21, 36, 36, 19 and 18 probes a minute and at most 12 announcements a
//! minute. One forged conflicting record, once, on any name we hold:
//! one check (3 probes, 1 announcement) on the interface it came in on,
//! and then nothing pending at all.
//!
//! # Limits that remain
//!
//! * An attacker who sends conflicting records twice inside each probe
//!   window looks the same as a real owner, and we rename. Without
//!   authentication this is inherent. The rate rules bound the renames:
//!   after the trip, at most 12 probes a minute for the name (the
//!   reviewer measured 13 host renames in ten minutes). While a host
//!   rename is under way, the host's address and the services' SRV go
//!   unanswered; PTR and TXT stay answered.
//! * An attacker kept under both rate rules (a conflict every 10.5 s, 29
//!   in five minutes) makes us send about 18 probes a minute for as long
//!   as it goes on.
//! * The announcement after a check amplifies: one 57-byte forged packet
//!   each 5 s, for an instance with a 1.2 KB TXT, causes about 1 KB/s of
//!   multicast (93 times in bytes; the reviewer's measure, and the same
//!   with our own multicast heard back). The 5 s spacing bounds it.
//! * After a partition heals, both hosts may rename, and it may take more
//!   than two renames to settle. In `tests/responder.rs` (400 heals, own
//!   multicast heard back): both in 2 of 400, more than two renames in
//!   2 of 400, every one settled on distinct names and quiet, the slowest
//!   6.0 s after the heal. The reviewer's simulation, on this code: 1
//!   and 1 of 100.
//! * A real owner on a lossy link can be intruded on for a while: its
//!   defence must land twice inside one of our checks' probe windows
//!   before we give a name up. Two hosts holding the same names after a
//!   heal, with 30 % loss, 0 to 200 ms of latency and a third party
//!   asking every 10 s: distinct after a median of 13 s, at worst 73 s
//!   (4 of 200 seeds over 60 s; `tests/responder.rs`); the reviewer's
//!   simulation, 81 s at worst. With no loss and 0 to 50 ms: 2.1 s at
//!   worst after the first question (the reviewer's simulation).
//! * A record multicast within the last second is not sent again for a
//!   query, but waits until the second is up (§6). The asker listed no
//!   known answer, so it did not hear the record: a link just healed, or
//!   a packet was lost.
//! * The worst CPU time per hostile packet measured (by the reviewer, in
//!   release): 3.6 ms, for a 20 KB response of 1000 records.
//!
//! The driver's duties, because only it can see the sockets:
//!
//! * Pass only packets received on the multicast DNS socket of the
//!   interface named, with the source address and port as received.
//!   That may include our own multicast heard back (`IP_MULTICAST_LOOP`
//!   is on by default), or bridged from another of our interfaces
//!   (§14): there is no need to filter it out. Our own records, as
//!   written, are never a conflict, our own probes tie with ours (§8.2),
//!   and every test simulation feeds each host its own multicast.
//! * The source address check of RFC 6762 §11: a query or response from
//!   off the link is to be ignored, judged by the packet's IP TTL (255
//!   on the link) or the source's subnet; and whether a query came to
//!   the group or by direct unicast (§5.5): a query by direct unicast
//!   goes to [`Responder::handle_direct`]. This state machine takes
//!   every packet given as from the link.
//! * Drain [`Responder::poll_transmit`] until it returns `None` after
//!   every [`Responder::handle`] and at each
//!   [`Responder::next_deadline`]: defences and unique answers are due
//!   at once.
//! * Send each [`Transmit`] from source port 5353 on its interface, to
//!   its address, with an IP TTL of 255 (§11).
//! * When a link goes down and up again (a cable, a wake from sleep,
//!   a new network), call [`Responder::interface_down`] then
//!   [`Responder::interface_up`]: the names are probed afresh (§8).
//! * Before closing the sockets, [`Responder::shutdown`], and send what
//!   it queues (§10.1).
//!
//! Everything that grows with input is bounded by [`ResponderLimits`];
//! no packet, limit or time can make it panic, and times near the end of
//! `u64` saturate.

use alloc::boxed::Box;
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
use crate::sd::{IfIndex, ServiceType, Transmit, MDNS_GROUP_V4, MDNS_PORT};

/// The TTL, in seconds, of records named for the host or holding its
/// name: A, SRV and the NSEC records here (RFC 6762 §10).
pub const HOST_TTL: u32 = 120;
/// The TTL, in seconds, of every other record: PTR and TXT, 75 minutes
/// (RFC 6762 §10).
pub const SERVICE_TTL: u32 = 4500;
/// The most a legacy unicast answer may give (RFC 6762 §6.7).
const LEGACY_TTL: u32 = 10;
/// The largest unicast reply to a legacy query, whatever its EDNS says:
/// what every DNS resolver accepts (RFC 1035 §4.2.1). The source of a
/// UDP query may be forged, so a larger reply would let a stranger turn
/// this host into an amplifier against a third party.
const LEGACY_MESSAGE: usize = 512;
/// The smallest and largest `max_message_len` that can work: a legacy
/// reply needs 512 bytes; a multicast DNS packet, with its IPv4 and UDP
/// headers, may not pass 9000 (RFC 6762 §17).
const MIN_MESSAGE: usize = 512;
const MAX_MESSAGE: usize = 9000 - 20 - 8;

const PROBES: u8 = 3;
/// Between probes, and from the last probe to the first announcement
/// (RFC 6762 §8.1).
const PROBE_INTERVAL: u64 = 250;
/// The random delay before the first probe: 0 to this (§8.1).
const PROBE_DELAY: u64 = 250;
const ANNOUNCEMENTS: u8 = 2;
/// Between announcements (§8.3).
const ANNOUNCE_INTERVAL: u64 = 1000;
/// Goodbyes go twice, this far apart, against loss (§10.1 allows
/// repeating them; 250 ms keeps a shutdown short).
const GOODBYES: u8 = 2;
const GOODBYE_INTERVAL: u64 = 250;
/// After losing a simultaneous probe (§8.2).
const DEFER: u64 = 1000;
/// Fifteen conflicts in ten seconds make each later probe attempt wait
/// five seconds, until ten seconds pass with none (§8.1).
const CONFLICTS: usize = 15;
const CONFLICT_WINDOW: u64 = 10_000;
const SLOW_PROBE: u64 = 5000;
/// Beyond §8.1, against a slow, steady attacker: more than thirty
/// conflicts for one name (the host's, or a service's, kept across its
/// renames) within five minutes make each of its probe attempts wait
/// fifteen seconds, until a minute passes with no conflict for it. Three
/// probes an attempt, so at most 12 probes a minute.
const LONG_CONFLICTS: usize = 31;
const LONG_WINDOW: u64 = 300_000;
const LONG_QUIET: u64 = 60_000;
const LONG_SLOW_PROBE: u64 = 15_000;
/// A held name is checked again at most once each five seconds, however
/// often conflicting records come: so that spoofed records cannot make
/// us probe faster than 3 probes each 5 s (36 a minute) for a name we
/// hold; and a real owner, which answers the first check, is put up with
/// for no longer than this and the check itself.
const VERIFY_SPACING: u64 = 5000;
/// A check is contested by two conflicting packets (or lost simultaneous
/// probes) while its probes are out, not one: a real owner defends each
/// of our three probes (§6 lets it multicast every 250 ms when
/// defending), while one forged packet in a window, however it is timed,
/// must not take a held name.
const CONTESTS: u8 = 2;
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

/// `now` plus `ms`, at most the end of time.
fn later(now: u64, ms: u64) -> u64 {
    now.saturating_add(ms)
}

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
///
/// The queue holds [`ResponderLimits::max_events`]. When it is full, a
/// rename of a name whose rename is still waiting replaces that one (its
/// `from` kept), and a `Live` replaces a waiting `Live` of the same
/// service; anything else is counted in [`Dropped::events`] and one
/// [`ResponderEvent::EventsDropped`] is queued. Then read the state
/// again: [`Responder::host`], [`Responder::services`] and
/// [`Responder::instance`] are always current.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResponderEvent {
    /// The service has finished probing under this instance name, its
    /// host name is won, and it is announced. Reported once per name.
    Live {
        /// The service.
        id: ServiceId,
        /// Its instance name.
        instance: String,
    },
    /// Another host holds the instance name, so the service now goes
    /// under a new one (RFC 6762 §9). A user may wish to be told, and to
    /// keep the new name for next time.
    ///
    /// While conflicts come fast enough that probing is slowed (RFC
    /// 6762 §8.1: fifteen in ten seconds), a name that is never made live
    /// is not reported: one `Renamed`, from the last name reported to the
    /// name that goes live, comes just before its `Live`.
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
    /// every service's SRV record will point at it. While probing is
    /// slowed, reported only when a name is won, as for `Renamed`.
    HostRenamed {
        /// The name given up.
        from: Name,
        /// The name now probed.
        to: Name,
    },
    /// The queue was full and events were lost (counted in
    /// [`Dropped::events`]): read the state again.
    EventsDropped,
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
    /// TXT data longer than [`ResponderLimits::max_txt_len`], or too
    /// long for the service's records to fit one message.
    TxtTooLong,
    /// [`ResponderLimits::max_services`] are registered already.
    TooManyServices,
    /// No service has this id (it was withdrawn, or never registered).
    UnknownService,
    /// A service type whose second label is not `_tcp` or `_udp`
    /// (RFC 6763 §7). [`ServiceType`] itself allows any, for browsing.
    BadServiceType,
    /// Limits that cannot work: see [`ResponderLimits`] for the least
    /// and most of each.
    BadLimits,
    /// [`Responder::shutdown`] was called: nothing more is registered.
    ShutDown,
}

impl fmt::Display for ResponderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ResponderError::BadHostName => "host name cannot be claimed",
            ResponderError::BadInstance => "instance name empty, too long or already registered",
            ResponderError::TxtTooLong => "TXT record longer than the limit",
            ResponderError::TooManyServices => "too many services registered",
            ResponderError::UnknownService => "no such service",
            ResponderError::BadServiceType => "service type not _tcp or _udp",
            ResponderError::BadLimits => "limits that cannot work",
            ResponderError::ShutDown => "the responder is shut down",
        })
    }
}

impl core::error::Error for ResponderError {}

/// The bounds on what a [`Responder`] holds and sends, and what it drops
/// at each. [`Responder::new`] refuses limits that cannot work
/// ([`ResponderError::BadLimits`]): the least and most of each are given
/// with it.
///
/// Non-exhaustive: start from [`ResponderLimits::default`] or
/// [`ResponderLimits::small`] and set fields.
///
/// # Memory
///
/// What a responder holds at most, all queues full, is bounded by
/// [`ResponderLimits::worst_case_bytes`] (allocator overhead aside):
///
/// ```text
///   max_transmits      x (max_message_len + 48)
/// + 2 x max_services   x (max_txt_len + 1900 + 24 x max_interfaces)
/// + max_interfaces     x (40 + 4 x max_addresses + 64 x (1 + max_services)
///                         + 16 x (1 + max_services))
/// + max_pending        x (88 + (1 + max_services) / 8 + 8)
/// + (max_events + 1)   x 600
/// + max_destinations   x 48
/// + (1 + max_services) x 256
/// + 3000
/// ```
///
/// (A service is counted twice: once registered, once leaving with its
/// goodbyes still to send; the last line is each name's history of
/// conflicts, at most 31 times. A packet waiting holds exactly its
/// length.) At the defaults that is 428 432 bytes; at
/// [`ResponderLimits::small`], 30 768 bytes. `tests/responder_memory.rs`
/// measures the worst it can drive (every queue full, names and TXT at
/// their longest, but no conflicts) on four configurations and 200
/// random ones: at the defaults 286 627 bytes, at `small` 14 900, with
/// 128 packets of 8972 bytes 396 673 (bound 1 365 056); the closest to
/// its bound was 88 %. Reading one packet sets
/// aside more for a moment (at most 1.65 MB for 64 KiB, see
/// [`Message::parse`]), freed before [`Responder::handle`] returns.
///
/// # Unicast
///
/// Every unicast packet (legacy replies, answers to QU questions, QU
/// probe defences) spends a token from a bucket of
/// [`ResponderLimits::unicast_burst`] refilled at
/// [`ResponderLimits::unicast_rate`] a second, and one from the
/// asker's address's own bucket of
/// [`ResponderLimits::unicast_per_destination`] (refilled at that a
/// second), so that forged sources cannot make this host a reflector.
/// The tokens are spent per packet sent, so a reply that takes several
/// packets spends several, and stops (the rest dropped and counted in
/// [`Dropped::unicast`]) when either bucket is empty. At the defaults the
/// worst is 20 packets a second after a burst of 20: 20 x 1472 = 29 440
/// bytes a second (legacy replies, at most 512 bytes, 10 240), and to
/// any one address 2 packets a second.
///
/// The price: under a flood of queries from many forged sources the
/// budget is spent on them, and a real legacy resolver (one not on port
/// 5353, which can only be answered by unicast, RFC 6762 §6.7) mostly
/// gets nothing: none of 10 answered among 1000 forged addresses in a
/// second. No fallback exists, because the source of a UDP query cannot
/// be told from a forged one, and a legacy resolver cannot hear a
/// multicast answer. Multicast DNS queriers (port 5353) are not
/// starved: a QU answer refused by the budget is multicast instead,
/// within the multicast limits, and plain queries are answered by
/// multicast anyway.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResponderLimits {
    /// Services registered at once. Default 32, least 0. Past it,
    /// [`Responder::register`] fails with
    /// [`ResponderError::TooManyServices`].
    pub max_services: usize,
    /// Interfaces up at once. Default 16, least 1. Past it,
    /// [`Responder::interface_up`] returns `false` and the interface is
    /// not served.
    pub max_interfaces: usize,
    /// Addresses kept per interface. Default 8, least 1. Past it, the
    /// addresses after the first given are not published.
    pub max_addresses: usize,
    /// Answers waiting for their delay. Answers for the same interface
    /// and destination are merged into one entry (§6.4), at most three
    /// (delayed, at once, defending a name), so this bounds the unicast
    /// askers waiting at once. Default 64, least 1. Past it, a new
    /// answer is not queued (the asker will ask again, RFC 6762 §5.2),
    /// counted in [`Dropped::answers`].
    pub max_pending: usize,
    /// Packets waiting for [`Responder::poll_transmit`]. Default 64,
    /// least 1. Past it, a new packet is dropped, counted in
    /// [`Dropped::transmits`]; a goodbye waits for room instead.
    pub max_transmits: usize,
    /// Events waiting for [`Responder::poll_event`]. Default 64, least
    /// 1. Past it, see [`ResponderEvent`].
    pub max_events: usize,
    /// TXT data, in bytes as written. Default 1300, above which RFC 6763
    /// §6.2 advises against; at most `max_message_len - 86`.
    pub max_txt_len: usize,
    /// The longest message sent. Default 1472: an Ethernet MTU of 1500
    /// less the IPv4 and UDP headers (RFC 6762 §17); least 512, most
    /// 8972 (§17: 9000 with the headers). Answers that do not fit go in
    /// further messages; an additional record that does not fit is left
    /// out.
    pub max_message_len: usize,
    /// Unicast packets a second, all askers together. Default 20; 0
    /// sends no unicast at all.
    pub unicast_rate: u32,
    /// Unicast packets that may go at once before the rate applies.
    /// Default 20.
    pub unicast_burst: u32,
    /// Unicast packets a second, and at once, to any one address.
    /// Default 2.
    pub unicast_per_destination: u32,
    /// Addresses whose unicast rate is kept. Default 32. When it is full
    /// and every address in it has sent within the last second or so,
    /// a new address is held only to the overall rate.
    pub max_destinations: usize,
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
            unicast_rate: 20,
            unicast_burst: 20,
            unicast_per_destination: 2,
            max_destinations: 32,
        }
    }
}

impl ResponderLimits {
    /// A configuration for a microcontroller: 4 services, 2 interfaces of
    /// 2 addresses, 4 answers waiting, 4 packets and 8 events queued, TXT
    /// of 200 bytes, messages of 512, 5 unicast packets a second (1 to
    /// any address) over 8 addresses. At most 30 768 bytes held
    /// ([`ResponderLimits::worst_case_bytes`]).
    pub fn small() -> Self {
        ResponderLimits {
            max_services: 4,
            max_interfaces: 2,
            max_addresses: 2,
            max_pending: 4,
            max_transmits: 4,
            max_events: 8,
            max_txt_len: 200,
            max_message_len: 512,
            unicast_rate: 5,
            unicast_burst: 5,
            unicast_per_destination: 1,
            max_destinations: 8,
        }
    }

    /// The most bytes a responder with these limits holds, by the formula
    /// above. Saturates rather than overflowing.
    pub fn worst_case_bytes(&self) -> usize {
        let services = self.max_services;
        let owners = services.saturating_add(1);
        let sum = |parts: &[usize]| parts.iter().fold(0usize, |a, b| a.saturating_add(*b));
        let product = |parts: &[usize]| parts.iter().fold(1usize, |a, b| a.saturating_mul(*b));
        sum(&[
            product(&[self.max_transmits, self.max_message_len.saturating_add(48)]),
            product(&[
                2,
                services,
                sum(&[self.max_txt_len, 1900, product(&[24, self.max_interfaces])]),
            ]),
            product(&[
                self.max_interfaces,
                sum(&[
                    40,
                    product(&[4, self.max_addresses]),
                    product(&[64, owners]),
                    product(&[16, owners]),
                ]),
            ]),
            product(&[self.max_pending, sum(&[88, owners / 8, 8])]),
            product(&[self.max_events.saturating_add(1), 600]),
            product(&[self.max_destinations, 48]),
            product(&[owners, 256]),
            3000,
        ])
    }

    /// Whether these limits can work.
    fn check(&self) -> bool {
        (MIN_MESSAGE..=MAX_MESSAGE).contains(&self.max_message_len)
            && self.max_interfaces >= 1
            && self.max_addresses >= 1
            && self.max_pending >= 1
            && self.max_transmits >= 1
            && self.max_events >= 1
            && self.max_txt_len <= self.max_message_len - 86
            // Ids of records are small numbers.
            && self.max_services <= u16::MAX as usize
    }
}

/// What the responder had to leave out, by bound, since it was made.
/// See [`ResponderLimits`] for each bound.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Dropped {
    /// Answers not queued: [`ResponderLimits::max_pending`] were waiting.
    pub answers: u64,
    /// Packets not queued: [`ResponderLimits::max_transmits`] were
    /// waiting.
    pub transmits: u64,
    /// Events not queued, after coalescing.
    pub events: u64,
    /// Unicast packets refused by the unicast budget. A refused answer
    /// to a QU question is multicast instead if the multicast limits
    /// allow it.
    pub unicast: u64,
    /// Records too large to go in a message even alone.
    pub oversized: u64,
    /// Goodbyes not sent: more services were leaving at once than
    /// [`ResponderLimits::max_services`].
    pub goodbyes: u64,
}

/// How much a responder holds now, by bound: see [`Responder::held`].
/// Diagnostic: fields may be added, none removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Held {
    /// Services registered (at most [`ResponderLimits::max_services`]).
    pub services: usize,
    /// Interfaces up (at most [`ResponderLimits::max_interfaces`]).
    pub interfaces: usize,
    /// Answers waiting (at most [`ResponderLimits::max_pending`]).
    pub pending: usize,
    /// Packets waiting (at most [`ResponderLimits::max_transmits`]).
    pub transmits: usize,
    /// Events waiting (at most [`ResponderLimits::max_events`], and one
    /// [`ResponderEvent::EventsDropped`]).
    pub events: usize,
    /// Services, and the host, with goodbyes still to send (at most
    /// [`ResponderLimits::max_services`] and one).
    pub leaving: usize,
    /// Addresses whose unicast rate is kept (at most
    /// [`ResponderLimits::max_destinations`]).
    pub destinations: usize,
}

/// Where a name stands on one interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `sent` probes have gone; the next step is at `at`.
    Probing { sent: u8, at: u64 },
    /// A service name probed, waiting for the host name to be won
    /// before anything naming the host goes out.
    Probed,
    /// `sent` announcements have gone; the next is at `at`.
    Announcing { sent: u8, at: u64 },
    /// Announced; answered and defended.
    Live,
    /// A name we hold, checked again after a conflicting record: still
    /// answered and defended, while `sent` probes have gone and the next
    /// step is at `at`. See "Departures from the RFCs" in the module
    /// documentation.
    Verifying { sent: u8, at: u64 },
    /// A service announced, whose host name is changing: still answered
    /// and defended, but for its SRV, which waits for the new host name
    /// to be won, then goes out with it (cache-flush, §10.2).
    Held,
}

impl Phase {
    /// Whether the name is ours: its records answered and defended.
    fn published(self) -> bool {
        matches!(
            self,
            Phase::Announcing { .. } | Phase::Live | Phase::Held | Phase::Verifying { .. }
        )
    }

    fn due(self) -> Option<u64> {
        match self {
            Phase::Probing { at, .. }
            | Phase::Announcing { at, .. }
            | Phase::Verifying { at, .. } => Some(at),
            Phase::Probed | Phase::Live | Phase::Held => None,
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
    /// Whether the current name has been reported won.
    reported: bool,
    /// The times of this claim's last conflicts, at most
    /// [`LONG_CONFLICTS`] (kept across its renames).
    conflicts: VecDeque<u64>,
    /// Probe attempts wait [`LONG_SLOW_PROBE`] while set...
    slow: bool,
    /// ...until [`LONG_QUIET`] passes after this, its last conflict.
    last_conflict: u64,
    /// When the last check of the name, held, began probing (or will).
    verified_at: Option<u64>,
    /// Conflicting packets (or lost simultaneous probes) while the
    /// current check's probes are out.
    contests: u8,
    /// Interfaces where a conflict came within [`VERIFY_SPACING`] of the
    /// last check: one check each, at `verified_at + VERIFY_SPACING`.
    check_due: Vec<IfIndex>,
}

impl Claim {
    fn new(name: Name, attempt: u32) -> Self {
        Claim {
            name,
            attempt,
            phases: Vec::new(),
            reported: false,
            conflicts: VecDeque::new(),
            slow: false,
            last_conflict: 0,
            verified_at: None,
            contests: 0,
            check_due: Vec::new(),
        }
    }

    /// Counts a conflict for this claim.
    fn conflict(&mut self, now: u64) {
        self.conflicts.push_back(now);
        while self.conflicts.len() > LONG_CONFLICTS {
            self.conflicts.pop_front();
        }
        if self.conflicts.len() == LONG_CONFLICTS
            && self
                .conflicts
                .front()
                .is_some_and(|first| now.saturating_sub(*first) <= LONG_WINDOW)
        {
            self.slow = true;
        }
        self.last_conflict = now;
    }

    /// Whether this claim is slowed by the long-window rule.
    fn is_slow(&mut self, now: u64) -> bool {
        if self.slow && now.saturating_sub(self.last_conflict) >= LONG_QUIET {
            self.slow = false;
        }
        self.slow
    }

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
    /// The name last reported, while renames go unreported.
    unreported: Option<String>,
}

impl Service {
    fn serves(&self, interface: IfIndex) -> bool {
        self.spec
            .interfaces
            .as_ref()
            .is_none_or(|list| list.contains(&interface))
    }

    fn type_name(&self) -> &Name {
        self.spec.service.instance_parent()
    }
}

/// Which of an owner's records. The host owns two kinds, a service six.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The host's addresses on the interface: one RRset (§10.2).
    Addresses,
    HostNsec,
    Ptr,
    SubtypePtr,
    Srv,
    Txt,
    InstanceNsec,
    /// The type under `_services._dns-sd._udp`.
    TypeEnum,
}

const KINDS: usize = 8;
const ALL_KINDS: [Kind; KINDS] = [
    Kind::Addresses,
    Kind::HostNsec,
    Kind::Ptr,
    Kind::SubtypePtr,
    Kind::Srv,
    Kind::Txt,
    Kind::InstanceNsec,
    Kind::TypeEnum,
];
const HOST_KINDS: [Kind; 2] = [Kind::Addresses, Kind::HostNsec];
const SERVICE_KINDS: [Kind; 6] = [
    Kind::Ptr,
    Kind::SubtypePtr,
    Kind::Srv,
    Kind::Txt,
    Kind::InstanceNsec,
    Kind::TypeEnum,
];

impl Kind {
    fn unique(self) -> bool {
        !matches!(self, Kind::Ptr | Kind::SubtypePtr | Kind::TypeEnum)
    }

    fn ttl(self) -> u32 {
        match self {
            Kind::Addresses | Kind::HostNsec | Kind::Srv | Kind::InstanceNsec => HOST_TTL,
            Kind::Ptr | Kind::SubtypePtr | Kind::Txt | Kind::TypeEnum => SERVICE_TTL,
        }
    }

    fn index(self) -> usize {
        ALL_KINDS.iter().position(|k| *k == self).unwrap_or(0)
    }
}

/// One of our record sets: owner 0 is the host, owner `n + 1` the
/// service in slot `n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ref {
    owner: usize,
    kind: Kind,
}

impl Ref {
    fn index(self) -> usize {
        self.owner
            .saturating_mul(KINDS)
            .saturating_add(self.kind.index())
    }

    fn from_index(index: usize) -> Ref {
        Ref {
            owner: index / KINDS,
            kind: ALL_KINDS
                .get(index % KINDS)
                .copied()
                .unwrap_or(Kind::Addresses),
        }
    }
}

/// A set of [`Ref`]s, one bit each.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refs(Vec<u64>);

impl Refs {
    fn new(owners: usize) -> Self {
        Refs(vec![0; owners.saturating_mul(KINDS).div_ceil(64)])
    }

    fn insert(&mut self, r: Ref) {
        let index = r.index();
        if let Some(word) = self.0.get_mut(index / 64) {
            *word |= 1 << (index % 64);
        }
    }

    fn remove(&mut self, r: Ref) {
        let index = r.index();
        if let Some(word) = self.0.get_mut(index / 64) {
            *word &= !(1 << (index % 64));
        }
    }

    fn union(&mut self, other: &Refs) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= *b;
        }
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|w| *w == 0)
    }

    fn iter(&self) -> impl Iterator<Item = Ref> + '_ {
        self.0.iter().enumerate().flat_map(|(at, word)| {
            (0..64)
                .filter(move |bit| word & (1 << bit) != 0)
                .map(move |bit| Ref::from_index(at * 64 + bit))
        })
    }
}

/// Never multicast.
const NEVER: u64 = u64::MAX;

#[derive(Debug, Clone)]
struct Interface {
    index: IfIndex,
    addresses: Vec<Ipv4Addr>,
    /// When each of our record sets was last multicast here, by
    /// [`Ref::index`]; [`NEVER`] if not.
    multicast: Vec<u64>,
}

/// How an answer waits. Answers of one kind for the same interface and
/// destination are merged; of different kinds, never, so that an answer
/// due at once does not pull a delayed one forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// A random delay (§6).
    Delayed,
    /// Unique answers to a single question: at once (§6).
    AtOnce,
    /// Defending a name against a probe: at once, multicast at most
    /// every 250 ms rather than every second (§6).
    Defense,
}

impl Wait {
    fn interval(self) -> u64 {
        match self {
            Wait::Defense => DEFENSE_INTERVAL,
            Wait::Delayed | Wait::AtOnce => MULTICAST_INTERVAL,
        }
    }
}

/// An answer waiting for its delay.
#[derive(Debug, Clone)]
struct Pending {
    interface: IfIndex,
    due: u64,
    /// `None` for the group.
    to: Option<SocketAddr>,
    refs: Refs,
    wait: Wait,
    /// Who asked, while only one asker's answers are held: their further
    /// known answers (RFC 6762 §7.2) remove answers here.
    asker: Option<SocketAddr>,
}

/// What is saying goodbye.
#[derive(Debug, Clone)]
enum Gone {
    /// A withdrawn service, with the host name its SRV held.
    Service { service: Box<Service>, host: Name },
    /// The host, at shutdown, with its addresses on each interface.
    Host { name: Name },
}

/// Goodbyes still to send (§10.1).
#[derive(Debug, Clone)]
struct Leaving {
    gone: Gone,
    /// Each interface it was announced on, with the host's addresses
    /// there (for the host's own goodbye).
    interfaces: Vec<(IfIndex, Vec<Ipv4Addr>)>,
    sent: u8,
    at: u64,
    /// Messages of this round already queued, when the queue filled
    /// part way: they are not queued again.
    queued: usize,
}

/// A token bucket, in thousandths of a packet.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    milli: u64,
    at: u64,
}

impl Bucket {
    fn full(burst: u32, now: u64) -> Self {
        Bucket {
            milli: (burst as u64).saturating_mul(1000),
            at: now,
        }
    }

    /// Refills at `rate` a second, to at most `burst`.
    fn refill(&mut self, now: u64, rate: u32, burst: u32) {
        let elapsed = now.saturating_sub(self.at);
        let most = (burst as u64).saturating_mul(1000);
        self.milli = self
            .milli
            .saturating_add(elapsed.saturating_mul(rate as u64))
            .min(most);
        self.at = self.at.max(now);
    }

    fn has(&self) -> bool {
        self.milli >= 1000
    }

    fn take(&mut self) {
        self.milli = self.milli.saturating_sub(1000);
    }
}

/// The responder. See the [module documentation](self).
#[derive(Debug, Clone)]
pub struct Responder {
    limits: ResponderLimits,
    rng: u64,
    host: Claim,
    /// The host's first label as given.
    host_base: Vec<u8>,
    /// The host name last reported, while renames go unreported.
    host_unreported: Option<Name>,
    /// Slot `n` is owner `n + 1`.
    services: Vec<Option<Service>>,
    next_id: u64,
    interfaces: Vec<Interface>,
    pending: Vec<Pending>,
    leaving: Vec<Leaving>,
    /// Each with the time it was queued.
    transmits: VecDeque<(u64, Transmit)>,
    events: VecDeque<ResponderEvent>,
    /// The times of the last fifteen conflicts.
    conflicts: VecDeque<u64>,
    /// Probe attempts wait five seconds while set (§8.1)...
    slow: bool,
    /// ...until ten seconds pass after this, the last conflict.
    last_conflict: u64,
    unicast: Bucket,
    destinations: Vec<(core::net::IpAddr, Bucket)>,
    dropped: Dropped,
    shut: bool,
}

/// Whether two records are the same record: name, type, class and data
/// as on the wire; TTL and cache-flush bit aside.
fn same(a: &Record, b: &Record) -> bool {
    a.class == b.class
        && a.record_type() == b.record_type()
        && a.name == b.name
        && match (&a.data, &b.data) {
            (RecordData::Txt(x), RecordData::Txt(y)) => same_txt(x, y),
            (x, y) => x == y,
        }
}

/// Whether two text records are written the same. A text record with
/// no strings is written as one empty string (RFC 6763 §6.1), and read
/// back as that one empty string: so our own empty TXT, heard back
/// (our multicast looped back to us, as a socket does by default), is
/// still our record and no conflict.
fn same_txt(a: &Txt, b: &Txt) -> bool {
    fn written(t: &Txt) -> impl Iterator<Item = &[u8]> + '_ {
        let empty: &[u8] = &[];
        core::iter::once(empty)
            .filter(move |_| t.is_empty())
            .chain(t.strings())
    }
    written(a).eq(written(b))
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
        while end > 0 && !s.is_char_boundary(end) {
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
    let head = cut(base.as_bytes(), MAX_LABEL.saturating_sub(suffix.len()));
    // Cut on a character boundary of valid UTF-8, so still UTF-8.
    let head = core::str::from_utf8(head).unwrap_or_default();
    format!("{head}{suffix}")
}

fn host_label(base: &[u8], attempt: u32) -> Vec<u8> {
    if attempt <= 1 {
        return base.to_vec();
    }
    let suffix = format!("-{attempt}");
    let mut label = cut(base, MAX_LABEL.saturating_sub(suffix.len())).to_vec();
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

/// `_services._dns-sd._udp.<domain>` for a type `<service>.<domain>`
/// (RFC 6763 §9).
fn services_name(type_name: &Name) -> Name {
    let head: [&[u8]; 3] = [b"_services", b"_dns-sd", b"_udp"];
    let domain = type_name.labels().skip(2);
    Name::from_labels(head.into_iter().chain(domain)).unwrap_or_default()
}

fn fits(message: &Message, size: usize) -> bool {
    message.write().is_ok_and(|bytes| bytes.len() <= size)
}

/// The records of a service, as they are or for its goodbye.
fn service_records(service: &Service, host: &Name, kind: Kind) -> Vec<Record> {
    let instance = &service.claim.name;
    let type_name = service.type_name();
    let record = match kind {
        Kind::Ptr => Record::new(
            type_name.clone(),
            SERVICE_TTL,
            RecordData::Ptr(instance.clone()),
        ),
        Kind::SubtypePtr => match service
            .spec
            .service
            .subtype()
            .map(|_| service.spec.service.browse_name())
        {
            Some(subtype) => Record::new(
                subtype.clone(),
                SERVICE_TTL,
                RecordData::Ptr(instance.clone()),
            ),
            None => return Vec::new(),
        },
        Kind::Srv => unique(Record::new(
            instance.clone(),
            HOST_TTL,
            RecordData::Srv {
                priority: 0,
                weight: 0,
                port: service.spec.port,
                target: host.clone(),
            },
        )),
        Kind::Txt => unique(Record::new(
            instance.clone(),
            SERVICE_TTL,
            RecordData::Txt(service.spec.txt.clone()),
        )),
        Kind::InstanceNsec => unique(Record::new(
            instance.clone(),
            HOST_TTL,
            RecordData::Nsec {
                next: instance.clone(),
                types: vec![TYPE_TXT, TYPE_SRV],
            },
        )),
        Kind::TypeEnum => Record::new(
            services_name(type_name),
            SERVICE_TTL,
            RecordData::Ptr(type_name.clone()),
        ),
        Kind::Addresses | Kind::HostNsec => return Vec::new(),
    };
    vec![record]
}

fn host_records(host: &Name, addresses: &[Ipv4Addr], kind: Kind) -> Vec<Record> {
    match kind {
        Kind::Addresses => addresses
            .iter()
            .map(|a| unique(Record::new(host.clone(), HOST_TTL, RecordData::A(*a))))
            .collect(),
        Kind::HostNsec => vec![unique(Record::new(
            host.clone(),
            HOST_TTL,
            RecordData::Nsec {
                next: host.clone(),
                types: vec![TYPE_A],
            },
        ))],
        _ => Vec::new(),
    }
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
    /// on, reported as [`ResponderEvent::HostRenamed`]. Fails with
    /// [`ResponderError::BadLimits`] for limits that cannot work.
    pub fn new(host: Name, seed: u64, limits: ResponderLimits) -> Result<Self, ResponderError> {
        if !limits.check() {
            return Err(ResponderError::BadLimits);
        }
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
        let unicast = Bucket::full(limits.unicast_burst, 0);
        Ok(Responder {
            limits,
            rng: if z == 0 { 0x2545_f491_4f6c_dd1d } else { z },
            host: Claim::new(host, 1),
            host_base: base,
            host_unreported: None,
            services: Vec::new(),
            next_id: 1,
            interfaces: Vec::new(),
            pending: Vec::new(),
            leaving: Vec::new(),
            transmits: VecDeque::new(),
            events: VecDeque::new(),
            conflicts: VecDeque::new(),
            slow: false,
            last_conflict: 0,
            unicast,
            destinations: Vec::new(),
            dropped: Dropped::default(),
            shut: false,
        })
    }

    /// The host name now claimed (it changes on a conflict).
    pub fn host(&self) -> &Name {
        &self.host.name
    }

    /// The services registered, in no promised order.
    pub fn services(&self) -> impl Iterator<Item = ServiceId> + '_ {
        self.services.iter().flatten().map(|s| s.id)
    }

    /// The instance name a service now claims, or `None` if there is no
    /// such service.
    pub fn instance(&self, id: ServiceId) -> Option<String> {
        self.service(id).map(|s| s.spec.instance.clone())
    }

    /// What was left out at each bound, since the responder was made.
    pub fn dropped(&self) -> Dropped {
        self.dropped.clone()
    }

    /// How much is held now, against each bound: for a driver's
    /// diagnostics, and for tests of the bounds. Diagnostic only: [`Held`]
    /// is non-exhaustive, and its fields may grow but will not go away.
    pub fn held(&self) -> Held {
        Held {
            services: self.services.iter().flatten().count(),
            interfaces: self.interfaces.len(),
            pending: self.pending.len(),
            transmits: self.transmits.len(),
            events: self.events.len(),
            leaving: self.leaving.len(),
            destinations: self.destinations.len(),
        }
    }

    fn service(&self, id: ServiceId) -> Option<&Service> {
        self.services.iter().flatten().find(|s| s.id == id)
    }

    fn slot_of(&self, id: ServiceId) -> Option<usize> {
        self.services
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.id == id))
    }

    fn owners(&self) -> usize {
        self.limits.max_services.saturating_add(1)
    }

    /// An interface is up with these IPv4 addresses (the first
    /// [`ResponderLimits::max_addresses`] are kept), or its addresses
    /// changed. A new interface starts probing the host name and every
    /// service published there (RFC 6762 §8); new addresses on an
    /// interface already announced are announced again (§8.4), without
    /// a new probe. For a link that went down and up (a cable pulled, a
    /// wake from sleep) call [`Responder::interface_down`] first, so that
    /// the names are probed again (§8). Returns `false`, and serves
    /// nothing there, past [`ResponderLimits::max_interfaces`] or after
    /// [`Responder::shutdown`].
    pub fn interface_up(&mut self, interface: IfIndex, addresses: &[Ipv4Addr], now: u64) -> bool {
        if self.shut {
            return false;
        }
        let mut kept: Vec<Ipv4Addr> = Vec::new();
        for address in addresses {
            if kept.len() < self.limits.max_addresses && !kept.contains(address) {
                kept.push(*address);
            }
        }
        if let Some(known) = self.interfaces.iter_mut().find(|i| i.index == interface) {
            if known.addresses != kept {
                known.addresses = kept;
                let addresses = Ref {
                    owner: 0,
                    kind: Kind::Addresses,
                };
                if let Some(at) = known.multicast.get_mut(addresses.index()) {
                    *at = NEVER;
                }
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
            multicast: vec![NEVER; self.owners().saturating_mul(KINDS)],
        });
        let start = self.probe_start(now, Some(0));
        self.host
            .set(interface, Phase::Probing { sent: 0, at: start });
        for slot in 0..self.services.len() {
            if self.services[slot]
                .as_ref()
                .is_some_and(|s| s.serves(interface))
            {
                let start = self.probe_start(now, Some(slot + 1));
                if let Some(service) = self.services[slot].as_mut() {
                    service
                        .claim
                        .set(interface, Phase::Probing { sent: 0, at: start });
                }
            }
        }
        true
    }

    /// An interface is gone: nothing more is sent or answered there, and
    /// what was waiting to go there is dropped. It cannot carry goodbyes.
    pub fn interface_down(&mut self, interface: IfIndex) {
        self.interfaces.retain(|i| i.index != interface);
        self.host.phases.retain(|(i, _)| *i != interface);
        for service in self.services.iter_mut().flatten() {
            service.claim.phases.retain(|(i, _)| *i != interface);
        }
        self.pending.retain(|p| p.interface != interface);
        self.transmits.retain(|(_, t)| t.interface != interface);
        for leaving in &mut self.leaving {
            leaving.interfaces.retain(|(i, _)| *i != interface);
        }
        self.leaving.retain(|l| !l.interfaces.is_empty());
    }

    /// Whether a service's records, at their longest (the instance and
    /// host names with the longest number a rename adds), fit one
    /// message: its probe, and its announcement with the additional
    /// records.
    fn service_fits(&self, service: &Service) -> bool {
        let mut longest = service.clone();
        // The longest names renames can make: the most digits a rename
        // adds, to the instance and to the host name.
        let label = instance_text(&service.base, u32::MAX);
        let Ok(name) = Name::instance(&label, service.type_name()) else {
            return false;
        };
        longest.claim.name = name.clone();
        let host_label = host_label(&self.host_base, u32::MAX);
        let host = Name::from_labels(
            core::iter::once(&host_label[..]).chain(self.host.name.labels().skip(1)),
        )
        .unwrap_or_else(|_| self.host.name.clone());
        let records: Vec<Record> = SERVICE_KINDS
            .iter()
            .flat_map(|k| service_records(&longest, &host, *k))
            .collect();
        let mut probe = Message::query(vec![Question::new(name, TYPE_ANY)]);
        probe.authorities = records
            .iter()
            .filter(|r| r.cache_flush && r.record_type() != TYPE_NSEC)
            .cloned()
            .collect();
        let mut announcement = Message::response();
        announcement.answers = records;
        let addresses = vec![Ipv4Addr::UNSPECIFIED; self.limits.max_addresses];
        announcement
            .additionals
            .extend(host_records(&host, &addresses, Kind::Addresses));
        announcement
            .additionals
            .extend(host_records(&host, &addresses, Kind::HostNsec));
        let size = self.limits.max_message_len;
        // The announcement may go in two messages; each record alone fits.
        fits(&probe, size)
            && announcement.answers.iter().all(|r| {
                let mut alone = Message::response();
                alone.answers = vec![r.clone()];
                fits(&alone, size)
            })
    }

    /// Registers a service: it is probed on each of its interfaces that
    /// is up, then, once the host name is won there, announced;
    /// [`ResponderEvent::Live`] follows.
    pub fn register(&mut self, spec: ServiceSpec, now: u64) -> Result<ServiceId, ResponderError> {
        if self.shut {
            return Err(ResponderError::ShutDown);
        }
        // RFC 6763 §7: `_tcp` for TCP, `_udp` for everything else.
        let protocol = spec.service.service().labels().nth(1).unwrap_or_default();
        if !protocol.eq_ignore_ascii_case(b"_tcp") && !protocol.eq_ignore_ascii_case(b"_udp") {
            return Err(ResponderError::BadServiceType);
        }
        let slot = match self.services.iter().position(Option::is_none) {
            Some(slot) => slot,
            None if self.services.len() < self.limits.max_services => {
                self.services.push(None);
                self.services.len() - 1
            }
            None => return Err(ResponderError::TooManyServices),
        };
        if spec.instance.is_empty() || spec.instance.len() > MAX_LABEL {
            return Err(ResponderError::BadInstance);
        }
        let type_name = spec.service.instance_parent().clone();
        let name =
            Name::instance(&spec.instance, &type_name).map_err(|_| ResponderError::BadInstance)?;
        // Every name a rename can make must fit under the type, or a
        // conflict would leave no name to move to.
        let (base, _) = numbered(&spec.instance);
        Name::instance(&instance_text(base, u32::MAX), &type_name)
            .map_err(|_| ResponderError::BadInstance)?;
        if self.services.iter().flatten().any(|s| s.claim.name == name) {
            return Err(ResponderError::BadInstance);
        }
        if Record::new(Name::root(), 0, RecordData::Txt(spec.txt.clone()))
            .rdata()
            .len()
            > self.limits.max_txt_len
        {
            return Err(ResponderError::TxtTooLong);
        }
        let (base, attempt) = numbered(&spec.instance);
        let base = String::from(base);
        let id = ServiceId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let mut service = Service {
            id,
            spec,
            base,
            claim: Claim::new(name, attempt),
            unreported: None,
        };
        if !self.service_fits(&service) {
            return Err(ResponderError::TxtTooLong);
        }
        let indexes: Vec<IfIndex> = self.interfaces.iter().map(|i| i.index).collect();
        for interface in indexes {
            if service.serves(interface) {
                let start = self.probe_start(now, None);
                service
                    .claim
                    .set(interface, Phase::Probing { sent: 0, at: start });
            }
        }
        self.forget(slot + 1);
        if let Some(entry) = self.services.get_mut(slot) {
            *entry = Some(service);
        }
        Ok(id)
    }

    /// Forgets what is held about an owner's records: waiting answers
    /// and when they were last multicast.
    fn forget(&mut self, owner: usize) {
        self.forget_kinds(owner, &ALL_KINDS);
    }

    fn forget_kinds(&mut self, owner: usize, kinds: &[Kind]) {
        for kind in kinds {
            let r = Ref { owner, kind: *kind };
            for pending in &mut self.pending {
                pending.refs.remove(r);
            }
            for interface in &mut self.interfaces {
                if let Some(at) = interface.multicast.get_mut(r.index()) {
                    *at = NEVER;
                }
            }
        }
        self.pending.retain(|p| !p.refs.is_empty());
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
        let slot = self.slot_of(id).ok_or(ResponderError::UnknownService)?;
        let Some(mut changed) = self.services.get(slot).cloned().flatten() else {
            return Err(ResponderError::UnknownService);
        };
        if let Some(txt) = txt {
            let length = Record::new(Name::root(), 0, RecordData::Txt(txt.clone()))
                .rdata()
                .len();
            if length > self.limits.max_txt_len {
                return Err(ResponderError::TxtTooLong);
            }
            changed.spec.txt = txt;
        }
        if let Some(port) = port {
            changed.spec.port = port;
        }
        if !self.service_fits(&changed) {
            return Err(ResponderError::TxtTooLong);
        }
        for (_, phase) in &mut changed.claim.phases {
            // Held services announce afresh once the host name is won.
            if matches!(phase, Phase::Announcing { .. } | Phase::Live) {
                *phase = Phase::Announcing { sent: 0, at: now };
            }
        }
        if let Some(entry) = self.services.get_mut(slot) {
            *entry = Some(changed);
        }
        self.forget_kinds(slot + 1, &[Kind::Srv, Kind::Txt]);
        Ok(())
    }

    /// Withdraws a service: its records are sent with TTL 0 on every
    /// interface where they were announced (RFC 6762 §10.1), at once and
    /// again 250 ms later, and nothing more is answered for them. A
    /// goodbye that finds the queue of packets full waits for room. The
    /// type's entry under `_services._dns-sd._udp` goes too when no other
    /// service of the type remains there. Returns `false` if there is no
    /// such service.
    pub fn withdraw(&mut self, id: ServiceId, now: u64) -> bool {
        let Some(slot) = self.slot_of(id) else {
            return false;
        };
        let Some(service) = self.services.get_mut(slot).and_then(Option::take) else {
            return false;
        };
        self.forget(slot + 1);
        let interfaces: Vec<(IfIndex, Vec<Ipv4Addr>)> = self
            .interfaces
            .iter()
            .filter(|i| service.claim.published(i.index))
            .map(|i| (i.index, Vec::new()))
            .collect();
        if !interfaces.is_empty() {
            let host = self.host.name.clone();
            self.leave(Leaving {
                gone: Gone::Service {
                    service: Box::new(service),
                    host,
                },
                interfaces,
                sent: 0,
                at: now,
                queued: 0,
            });
        }
        true
    }

    fn leave(&mut self, leaving: Leaving) {
        // At most one leaving entry per service slot, and the host.
        if self.leaving.len() >= self.owners() {
            self.leaving.remove(0);
            self.dropped.goodbyes = self.dropped.goodbyes.saturating_add(1);
        }
        self.leaving.push(leaving);
    }

    /// Stops: every service is withdrawn and the host's addresses are
    /// sent with TTL 0 too (RFC 6762 §10.1), twice 250 ms apart; nothing
    /// more is answered, probed or registered. Keep calling
    /// [`Responder::poll_transmit`] until [`Responder::next_deadline`]
    /// says `None` (250 ms) before closing the sockets.
    pub fn shutdown(&mut self, now: u64) {
        if self.shut {
            return;
        }
        let ids: Vec<ServiceId> = self.services().collect();
        for id in ids {
            self.withdraw(id, now);
        }
        let interfaces: Vec<(IfIndex, Vec<Ipv4Addr>)> = self
            .interfaces
            .iter()
            .filter(|i| self.host.published(i.index))
            .map(|i| (i.index, i.addresses.clone()))
            .collect();
        if !interfaces.is_empty() {
            self.leave(Leaving {
                gone: Gone::Host {
                    name: self.host.name.clone(),
                },
                interfaces,
                sent: 0,
                at: now,
                queued: 0,
            });
        }
        self.host.phases.clear();
        self.pending.clear();
        self.shut = true;
    }

    /// Takes a packet received on `interface` from `from`. What it asks
    /// is answered, after the delay the rules give; what it says may be
    /// a conflict with one of our names. A packet that cannot be read,
    /// or whose opcode or response code is not 0 (RFC 6762 §18.3,
    /// §18.11), is ignored, as is any packet on an interface not up and a
    /// response not from port 5353 (§6). Call
    /// [`Responder::poll_transmit`] after each call: a defence or a
    /// unique answer is due at once.
    pub fn handle(&mut self, interface: IfIndex, from: SocketAddr, bytes: &[u8], now: u64) {
        self.take(interface, from, bytes, now, false);
    }

    /// As [`Responder::handle`], for a packet that came by direct unicast
    /// to one of this host's own addresses rather than to the group (RFC
    /// 6762 §5.5): each question of a query is taken as asking for a
    /// unicast answer, as §5.5 says ("as it would for QU queries"). The
    /// driver checks that the source is on the link's subnet (§5.5)
    /// before it calls this.
    pub fn handle_direct(&mut self, interface: IfIndex, from: SocketAddr, bytes: &[u8], now: u64) {
        self.take(interface, from, bytes, now, true);
    }

    fn take(&mut self, interface: IfIndex, from: SocketAddr, bytes: &[u8], now: u64, direct: bool) {
        if self.shut || !self.interfaces.iter().any(|i| i.index == interface) {
            return;
        }
        let Ok(mut message) = Message::parse(bytes) else {
            return;
        };
        if direct && !message.response {
            for question in &mut message.questions {
                question.unicast_response = true;
            }
        }
        if message.opcode != 0 || message.rcode != 0 {
            return;
        }
        if message.response {
            if from.port() == MDNS_PORT {
                self.handle_response(interface, &message, now);
            }
        } else {
            self.handle_query(interface, from, &message, now);
        }
    }

    /// The next packet to send, if one is due by `now`. Call until it
    /// returns `None`, after each [`Responder::handle`] and at each
    /// [`Responder::next_deadline`].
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
        let claims =
            core::iter::once(&self.host).chain(self.services.iter().flatten().map(|s| &s.claim));
        let checks = claims.clone().filter_map(Self::check_due_at);
        let phases = claims.flat_map(|c| c.phases.iter().filter_map(|(_, p)| p.due()));
        let phases = phases.chain(checks);
        let pending = self.pending.iter().map(|p| p.due);
        let leaving = self.leaving.iter().map(|l| l.at);
        let queued = self.transmits.iter().map(|(at, _)| *at);
        phases.chain(pending).chain(leaving).chain(queued).min()
    }

    // Randomness, the conflict rate, events, the queue, the budget.

    /// Uniform in `low..=high` (xorshift64).
    fn random(&mut self, low: u64, high: u64) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let span = high.saturating_sub(low).saturating_add(1);
        low.saturating_add(self.rng % span)
    }

    /// Whether probing is slowed: from fifteen conflicts within ten
    /// seconds until ten seconds pass with no conflict (RFC 6762 §8.1).
    fn is_slow(&mut self, now: u64) -> bool {
        if self.slow && now.saturating_sub(self.last_conflict) >= CONFLICT_WINDOW {
            self.slow = false;
        }
        self.slow
    }

    /// Whether probing for an owner is slowed: by the host's rule of
    /// §8.1, or by the owner's long-window rule.
    fn slowed(&mut self, now: u64, owner: Option<usize>) -> bool {
        let long = owner
            .and_then(|owner| self.claim_mut(owner))
            .is_some_and(|claim| claim.is_slow(now));
        self.is_slow(now) || long
    }

    /// When a fresh probe attempt for an owner (`None` for one not yet
    /// registered) starts: after a random 0 to 250 ms; while the host is
    /// slowed (RFC 6762 §8.1), five seconds and that; while the owner is
    /// slowed by the long-window rule, fifteen seconds and that.
    fn probe_start(&mut self, now: u64, owner: Option<usize>) -> u64 {
        let long = owner
            .and_then(|owner| self.claim_mut(owner))
            .is_some_and(|claim| claim.is_slow(now));
        let wait = if long {
            LONG_SLOW_PROBE
        } else if self.is_slow(now) {
            SLOW_PROBE
        } else {
            0
        };
        let delay = self.random(0, PROBE_DELAY);
        later(now, wait.saturating_add(delay))
    }

    /// Counts a conflict (a conflicting response, or a lost simultaneous
    /// probe) for an owner, and for the host as a whole.
    fn conflict(&mut self, now: u64, owner: usize) {
        if let Some(claim) = self.claim_mut(owner) {
            claim.conflict(now);
        }
        self.conflicts.push_back(now);
        while self.conflicts.len() > CONFLICTS {
            self.conflicts.pop_front();
        }
        if self.conflicts.len() == CONFLICTS
            && self
                .conflicts
                .front()
                .is_some_and(|first| now.saturating_sub(*first) <= CONFLICT_WINDOW)
        {
            self.slow = true;
        }
        self.last_conflict = now;
    }

    fn event(&mut self, event: ResponderEvent) {
        if self.events.len() < self.limits.max_events {
            self.events.push_back(event);
            return;
        }
        // Full: coalesce with a waiting event of the same name.
        match &event {
            ResponderEvent::Renamed { id, to, .. } => {
                let waiting = self.events.iter_mut().find_map(|e| match e {
                    ResponderEvent::Renamed { id: held, to, .. } if held == id => Some(to),
                    _ => None,
                });
                if let Some(held) = waiting {
                    *held = to.clone();
                    let id = *id;
                    self.events.retain(
                        |e| !matches!(e, ResponderEvent::Live { id: live, .. } if *live == id),
                    );
                    return;
                }
            }
            ResponderEvent::HostRenamed { to, .. } => {
                let waiting = self.events.iter_mut().find_map(|e| match e {
                    ResponderEvent::HostRenamed { to, .. } => Some(to),
                    _ => None,
                });
                if let Some(held) = waiting {
                    *held = to.clone();
                    return;
                }
            }
            ResponderEvent::Live { id, instance } => {
                let waiting = self.events.iter_mut().find_map(|e| match e {
                    ResponderEvent::Live { id: held, instance } if held == id => Some(instance),
                    _ => None,
                });
                if let Some(held) = waiting {
                    *held = instance.clone();
                    return;
                }
            }
            ResponderEvent::EventsDropped => {}
        }
        self.dropped.events = self.dropped.events.saturating_add(1);
        // One room past the limit, kept for this.
        if !self
            .events
            .iter()
            .any(|e| matches!(e, ResponderEvent::EventsDropped))
        {
            self.events.push_back(ResponderEvent::EventsDropped);
        }
    }

    /// Queues a packet; `false` if the queue is full.
    fn queue(&mut self, interface: IfIndex, to: SocketAddr, message: &Message, now: u64) -> bool {
        if self.transmits.len() >= self.limits.max_transmits {
            return false;
        }
        if let Ok(mut bytes) = message.write() {
            // Exactly the message: a writer's spare capacity would
            // otherwise be held for as long as the packet waits.
            bytes.shrink_to_fit();
            self.transmits
                .push_back((now, Transmit::new(interface, to, bytes)));
        }
        true
    }

    fn queue_or_count(&mut self, interface: IfIndex, to: SocketAddr, message: &Message, now: u64) {
        if !self.queue(interface, to, message, now) {
            self.dropped.transmits = self.dropped.transmits.saturating_add(1);
        }
    }

    /// Whether one more unicast packet to `to` is within the budget;
    /// if so, spends it.
    fn unicast_allowed(&mut self, to: SocketAddr, now: u64) -> bool {
        let limits = &self.limits;
        let (rate, burst, each) = (
            limits.unicast_rate,
            limits.unicast_burst,
            limits.unicast_per_destination,
        );
        self.unicast.refill(now, rate, burst);
        let address = to.ip();
        let mut slot = self.destinations.iter().position(|(a, _)| *a == address);
        if slot.is_none() {
            if self.destinations.len() < self.limits.max_destinations {
                self.destinations.push((address, Bucket::full(each, now)));
                slot = Some(self.destinations.len() - 1);
            } else if let Some(idle) = self.destinations.iter_mut().position(|(_, b)| {
                b.refill(now, each, each);
                b.milli >= (each as u64).saturating_mul(1000)
            }) {
                // An address that has used none of its share lately
                // makes room.
                if let Some(entry) = self.destinations.get_mut(idle) {
                    *entry = (address, Bucket::full(each, now));
                }
                slot = Some(idle);
            }
        }
        let mut each_has = true;
        if let Some((_, bucket)) = slot.and_then(|s| self.destinations.get_mut(s)) {
            bucket.refill(now, each, each);
            each_has = bucket.has();
        }
        if !(self.unicast.has() && each_has) {
            self.dropped.unicast = self.dropped.unicast.saturating_add(1);
            return false;
        }
        self.unicast.take();
        if let Some((_, bucket)) = slot.and_then(|s| self.destinations.get_mut(s)) {
            bucket.take();
        }
        true
    }

    // Our records.

    fn claim(&self, owner: usize) -> Option<&Claim> {
        match owner {
            0 => Some(&self.host),
            n => self
                .services
                .get(n - 1)
                .and_then(Option::as_ref)
                .map(|s| &s.claim),
        }
    }

    fn claim_mut(&mut self, owner: usize) -> Option<&mut Claim> {
        match owner {
            0 => Some(&mut self.host),
            n => self
                .services
                .get_mut(n - 1)
                .and_then(Option::as_mut)
                .map(|s| &mut s.claim),
        }
    }

    /// The owners there are: the host, then each slot in use.
    fn present(&self) -> Vec<usize> {
        core::iter::once(0)
            .chain(
                self.services
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_some())
                    .map(|(slot, _)| slot + 1),
            )
            .collect()
    }

    fn addresses(&self, interface: IfIndex) -> &[Ipv4Addr] {
        self.interfaces
            .iter()
            .find(|i| i.index == interface)
            .map_or(&[], |i| &i.addresses)
    }

    /// The records of one set on an interface, as they now are.
    fn records(&self, r: Ref, interface: IfIndex) -> Vec<Record> {
        match r.owner {
            0 => host_records(&self.host.name, self.addresses(interface), r.kind),
            n => match self.services.get(n - 1).and_then(Option::as_ref) {
                Some(service) => service_records(service, &self.host.name, r.kind),
                None => Vec::new(),
            },
        }
    }

    fn kinds(owner: usize) -> &'static [Kind] {
        if owner == 0 {
            &HOST_KINDS
        } else {
            &SERVICE_KINDS
        }
    }

    /// Every record set published on an interface (names that have
    /// finished probing there), with its records.
    fn published(&self, interface: IfIndex) -> Vec<(Ref, Vec<Record>)> {
        let mut out = Vec::new();
        for owner in self.present() {
            let Some(phase) = self.claim(owner).and_then(|c| c.phase(interface)) else {
                continue;
            };
            if !phase.published() {
                continue;
            }
            for kind in Self::kinds(owner) {
                // Held: its SRV waits for the new host name.
                if phase == Phase::Held && *kind == Kind::Srv {
                    continue;
                }
                let r = Ref { owner, kind: *kind };
                let records = self.records(r, interface);
                if !records.is_empty() {
                    out.push((r, records));
                }
            }
        }
        out
    }

    /// What a probe for the owner proposes (RFC 6762 §8.2): its unique
    /// records but the NSEC. For the host, its addresses on the interface.
    fn proposals(&self, owner: usize, interface: IfIndex) -> Vec<Record> {
        let kinds: &[Kind] = if owner == 0 {
            &[Kind::Addresses]
        } else {
            &[Kind::Srv, Kind::Txt]
        };
        kinds
            .iter()
            .flat_map(|k| self.records(Ref { owner, kind: *k }, interface))
            .collect()
    }

    /// Every record of ours, on any interface, probed or not: one of
    /// these heard back (our own packet looped back, or bridged from
    /// another interface, RFC 6762 §14) is no conflict (§9: identical
    /// data never is). Made once per packet.
    fn all_records(&self) -> Vec<Record> {
        let host = &self.host.name;
        let mut records = host_records(host, &[], Kind::HostNsec);
        for interface in &self.interfaces {
            for record in host_records(host, &interface.addresses, Kind::Addresses) {
                push_new(&mut records, record);
            }
        }
        for service in self.services.iter().flatten() {
            for kind in SERVICE_KINDS {
                records.extend(service_records(service, host, kind));
            }
        }
        records
    }

    /// The additional record sets for a set of answers (RFC 6763 §12,
    /// RFC 6762 §6.2): for a PTR to one of our instances, its SRV and
    /// TXT; for an SRV, the host's addresses; for addresses, the host's
    /// NSEC. Only sets published on the interface.
    fn additionals(answers: &[Ref], published: &[(Ref, Vec<Record>)]) -> Vec<Ref> {
        let is_published = |r: &Ref| published.iter().any(|(p, _)| p == r);
        let mut extra: Vec<Ref> = Vec::new();
        let add = |r: Ref, extra: &mut Vec<Ref>| {
            if is_published(&r) && !answers.contains(&r) && !extra.contains(&r) {
                extra.push(r);
            }
        };
        for answer in answers {
            if matches!(answer.kind, Kind::Ptr | Kind::SubtypePtr) {
                for kind in [Kind::Srv, Kind::Txt] {
                    add(
                        Ref {
                            owner: answer.owner,
                            kind,
                        },
                        &mut extra,
                    );
                }
            }
        }
        let with_srv = answers
            .iter()
            .chain(extra.clone().iter())
            .any(|r| r.kind == Kind::Srv);
        if with_srv {
            add(
                Ref {
                    owner: 0,
                    kind: Kind::Addresses,
                },
                &mut extra,
            );
        }
        let with_addresses = answers
            .iter()
            .chain(extra.clone().iter())
            .any(|r| r.kind == Kind::Addresses);
        if with_addresses {
            add(
                Ref {
                    owner: 0,
                    kind: Kind::HostNsec,
                },
                &mut extra,
            );
        }
        extra
    }

    fn last_multicast(&self, interface: IfIndex, r: Ref) -> Option<u64> {
        let at = *self
            .interfaces
            .iter()
            .find(|i| i.index == interface)?
            .multicast
            .get(r.index())?;
        (at != NEVER).then_some(at)
    }

    fn multicast_within(&self, interface: IfIndex, r: Ref, now: u64, span: u64) -> bool {
        self.last_multicast(interface, r)
            .is_some_and(|at| now.saturating_sub(at) < span)
    }

    /// Notes the sets as multicast now. A type's entry under
    /// `_services._dns-sd._udp` is the same record for every service of
    /// the type, so all of them are noted.
    fn mark_multicast(&mut self, interface: IfIndex, refs: &[Ref], now: u64) {
        let mut marks: Vec<Ref> = refs.to_vec();
        for r in refs.iter().filter(|r| r.kind == Kind::TypeEnum) {
            let Some(type_name) = self
                .services
                .get(r.owner.wrapping_sub(1))
                .and_then(Option::as_ref)
                .map(|s| s.type_name().clone())
            else {
                continue;
            };
            for (slot, service) in self.services.iter().enumerate() {
                if service
                    .as_ref()
                    .is_some_and(|s| *s.type_name() == type_name)
                {
                    marks.push(Ref {
                        owner: slot + 1,
                        kind: Kind::TypeEnum,
                    });
                }
            }
        }
        let at = now.min(NEVER - 1);
        if let Some(entry) = self.interfaces.iter_mut().find(|i| i.index == interface) {
            for r in marks {
                if let Some(held) = entry.multicast.get_mut(r.index()) {
                    *held = at;
                }
            }
        }
    }

    // Packets in.

    fn handle_response(&mut self, interface: IfIndex, response: &Message, now: u64) {
        let published = self.published(interface);
        let ours = self.all_records();
        let owners = self.present();
        let mut refresh: Vec<Ref> = Vec::new();
        let mut renames: Vec<usize> = Vec::new();
        let mut reprobes: Vec<usize> = Vec::new();
        // RFC 6762 §6: questions in a response are ignored.
        for record in response
            .answers
            .iter()
            .chain(&response.authorities)
            .chain(&response.additionals)
        {
            let held = published
                .iter()
                .find(|(_, records)| records.iter().any(|r| same(r, record)));
            if let Some((r, _)) = held {
                // §6.6, §10.1: our record given with less than half its
                // TTL (a goodbye included) is multicast again.
                if (record.ttl as u64) * 2 < r.kind.ttl() as u64 && !refresh.contains(r) {
                    refresh.push(*r);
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
                    // conflict; a service probed and waiting for its host
                    // name has not claimed its name yet either.
                    Some(Phase::Probing { .. }) | Some(Phase::Probed) => {
                        if !renames.contains(&owner) {
                            renames.push(owner);
                        }
                    }
                    // §9: held (being checked again too), a unique record
                    // of the same name, type and class with other data is.
                    Some(_) => {
                        let types: &[u16] = if owner == 0 {
                            &[TYPE_A, TYPE_NSEC]
                        } else {
                            &[TYPE_SRV, TYPE_TXT, TYPE_NSEC]
                        };
                        if record.class == CLASS_IN
                            && types.contains(&record.record_type())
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
            self.schedule(
                interface,
                None,
                &refresh,
                later(now, delay),
                Wait::Delayed,
                None,
            );
        }
        for owner in renames {
            self.conflict(now, owner);
            self.rename(owner, now);
        }
        // RFC 6762 §9 resets a name we hold to probing on a conflicting
        // record. Departing from it (see the module documentation), the
        // name is checked again while still answered and defended: three
        // probes, as §8.1. The check is contested, and the name given
        // up, only if a conflicting record comes while its probes are out
        // (a real owner answers them, §8.1) or we lose a simultaneous
        // probe (§8.2). Uncontested, the name is announced once more.
        // While a check runs, or within VERIFY_SPACING of the last one
        // beginning, a conflict is counted and starts nothing.
        for owner in reprobes {
            self.conflict(now, owner);
            let Some(claim) = self.claim(owner) else {
                continue;
            };
            match claim.phase(interface) {
                Some(Phase::Verifying { sent: 0, .. }) => {}
                Some(Phase::Verifying { .. }) => {
                    self.contest(owner, now);
                }
                _ => {
                    let spaced = claim
                        .verified_at
                        .is_none_or(|at| now.saturating_sub(at) >= VERIFY_SPACING);
                    // A held service (its host name changing) is not
                    // checked until it is announced again: a check would
                    // publish its SRV early.
                    let held = claim.phase(interface) == Some(Phase::Held);
                    if !spaced || held {
                        // Remembered: one check when the spacing allows.
                        if let Some(claim) = self.claim_mut(owner) {
                            if !claim.check_due.contains(&interface) {
                                claim.check_due.push(interface);
                            }
                        }
                        continue;
                    }
                    self.start_check(owner, interface, now);
                }
            }
        }
    }

    /// One more sign, while a check's probes are out, that another host
    /// holds the name. At [`CONTESTS`] the check is contested and the
    /// name given up; returns whether it was.
    fn contest(&mut self, owner: usize, now: u64) -> bool {
        let Some(claim) = self.claim_mut(owner) else {
            return false;
        };
        claim.contests = claim.contests.saturating_add(1);
        if claim.contests < CONTESTS {
            return false;
        }
        self.rename(owner, now);
        true
    }

    /// Begins a check of a held name on an interface: paced by the rate
    /// rules, but answered meanwhile.
    fn start_check(&mut self, owner: usize, interface: IfIndex, now: u64) {
        let start = self.probe_start(now, Some(owner));
        if let Some(claim) = self.claim_mut(owner) {
            // From when its probing begins: first probes of two checks
            // are then at least VERIFY_SPACING apart.
            claim.verified_at = Some(start);
            claim.contests = 0;
            claim.check_due.retain(|i| *i != interface);
            claim.set(interface, Phase::Verifying { sent: 0, at: start });
        }
    }

    /// When a remembered check is due for a claim, if one is. Not while
    /// the name is held (its host name changing) on every interface it
    /// waits for: winning the host name has its own deadline.
    fn check_due_at(claim: &Claim) -> Option<u64> {
        let waiting = claim
            .check_due
            .iter()
            .any(|i| claim.phase(*i) != Some(Phase::Held));
        if !waiting {
            return None;
        }
        Some(match claim.verified_at {
            Some(at) => later(at, VERIFY_SPACING),
            None => 0,
        })
    }

    /// The host name changed: on every interface, each service announced
    /// keeps answering all but its SRV, which waits until the new name is
    /// won and then goes out with it (cache-flush), in a fresh
    /// announcement.
    fn hold_services(&mut self) {
        let mut held = Vec::new();
        for (slot, service) in self.services.iter_mut().enumerate() {
            let Some(service) = service.as_mut() else {
                continue;
            };
            for (_, phase) in &mut service.claim.phases {
                if matches!(
                    phase,
                    Phase::Announcing { .. } | Phase::Live | Phase::Verifying { .. }
                ) {
                    *phase = Phase::Held;
                    held.push(slot + 1);
                }
            }
        }
        for owner in held {
            self.forget_kinds(owner, &[Kind::Srv]);
        }
    }

    /// Gives up a name to another host (RFC 6762 §9) and probes the next.
    fn rename(&mut self, owner: usize, now: u64) {
        let indexes: Vec<IfIndex> = self.interfaces.iter().map(|i| i.index).collect();
        let quiet = self.slowed(now, Some(owner));
        if owner == 0 {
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
            // A new name: its spacing starts afresh.
            self.host.verified_at = None;
            self.host.check_due.clear();
            for interface in &indexes {
                let start = self.probe_start(now, Some(0));
                self.host
                    .set(*interface, Phase::Probing { sent: 0, at: start });
            }
            self.forget_kinds(0, &HOST_KINDS);
            // Nothing names the new host name until it is won.
            self.hold_services();
            if quiet {
                self.host_unreported.get_or_insert(from);
            } else {
                let from = self.host_unreported.take().unwrap_or(from);
                self.event(ResponderEvent::HostRenamed { from, to });
            }
            return;
        }
        let slot = owner - 1;
        let Some(service) = self.services.get(slot).and_then(Option::as_ref) else {
            return;
        };
        let from = service.spec.instance.clone();
        let type_name = service.type_name().clone();
        let base = service.base.clone();
        let mut attempt = service.claim.attempt;
        // The next number no other service of ours holds.
        let (text, name) = loop {
            attempt = attempt.saturating_add(1);
            let text = instance_text(&base, attempt);
            if let Ok(name) = Name::instance(&text, &type_name) {
                if !self.services.iter().flatten().any(|s| s.claim.name == name) {
                    break (text, name);
                }
            }
            if attempt == u32::MAX {
                return;
            }
        };
        let mut starts = Vec::new();
        for _ in &indexes {
            starts.push(self.probe_start(now, Some(owner)));
        }
        let Some(service) = self.services.get_mut(slot).and_then(Option::as_mut) else {
            return;
        };
        service.spec.instance = text.clone();
        service.claim.name = name;
        service.claim.attempt = attempt;
        service.claim.reported = false;
        service.claim.verified_at = None;
        service.claim.check_due.clear();
        let id = service.id;
        for (interface, start) in indexes.iter().zip(starts) {
            if service.serves(*interface) {
                service
                    .claim
                    .set(*interface, Phase::Probing { sent: 0, at: start });
            }
        }
        let event = if quiet {
            service.unreported.get_or_insert(from);
            None
        } else {
            let from = service.unreported.take().unwrap_or(from);
            Some(ResponderEvent::Renamed { id, from, to: text })
        };
        self.forget(owner);
        if let Some(event) = event {
            self.event(event);
        }
    }

    fn handle_query(&mut self, interface: IfIndex, from: SocketAddr, query: &Message, now: u64) {
        // RFC 6762 §6.7: a query not from port 5353 is a legacy resolver's.
        let legacy = from.port() != MDNS_PORT;
        // §7.2: known answers that follow a truncated query remove what
        // that asker would have been sent.
        if !query.answers.is_empty() {
            let mut gone: Vec<(usize, Ref)> = Vec::new();
            for (at, pending) in self.pending.iter().enumerate() {
                if pending.interface == interface && pending.asker == Some(from) {
                    for r in pending.refs.iter() {
                        let records = self.records(r, interface);
                        if !records.is_empty()
                            && records.iter().all(|x| suppressed(x, &query.answers))
                        {
                            gone.push((at, r));
                        }
                    }
                }
            }
            for (at, r) in gone {
                if let Some(pending) = self.pending.get_mut(at) {
                    pending.refs.remove(r);
                }
            }
            self.pending.retain(|p| !p.refs.is_empty());
        }
        // §8.2: a question for one of our names, with records of that
        // name proposed in the authority section, is a probe. Each name
        // is settled once per packet, however many questions repeat it.
        let mut probed: Vec<usize> = Vec::new();
        if !legacy && !query.authorities.is_empty() {
            for owner in self.present() {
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
                    probed.push(owner);
                }
            }
        }
        let published = self.published(interface);
        // Each of our record sets, if a question asks for it: so the work
        // is our records times the questions, however they repeat.
        let mut found: Vec<(Ref, bool)> = Vec::new();
        for (r, records) in &published {
            if probed.contains(&r.owner) {
                continue;
            }
            let mut asked = false;
            // §5.4: unicast only if every question asking for it says so.
            let mut unicast = true;
            for question in query
                .questions
                .iter()
                .filter(|q| records.iter().any(|x| q.answered_by(x)))
            {
                asked = true;
                unicast &= question.unicast_response;
            }
            if asked {
                found.push((*r, unicast));
            }
        }
        // §6.1: for a name we own, a question for a type it lacks is
        // answered with the name's NSEC.
        for (r, records) in &published {
            if !matches!(r.kind, Kind::HostNsec | Kind::InstanceNsec)
                || probed.contains(&r.owner)
                || found.iter().any(|(f, _)| f == r)
            {
                continue;
            }
            let Some(nsec) = records.first() else {
                continue;
            };
            let lacking = query.questions.iter().find(|q| {
                q.name == nsec.name
                    && q.record_type != TYPE_ANY
                    && (q.class == CLASS_IN || q.class == CLASS_ANY)
                    && !published
                        .iter()
                        .any(|(_, rs)| rs.iter().any(|x| q.answered_by(x)))
            });
            if let Some(question) = lacking {
                found.push((*r, question.unicast_response));
            }
        }
        // §7.1: known-answer suppression: a set goes unless the asker
        // holds all of it with at least half the TTL.
        found.retain(|(r, _)| {
            let records = published
                .iter()
                .find(|(p, _)| p == r)
                .map(|(_, rs)| rs.as_slice())
                .unwrap_or_default();
            !records.iter().all(|x| suppressed(x, &query.answers))
        });
        if found.is_empty() {
            return;
        }
        if legacy {
            let refs: Vec<Ref> = found.iter().map(|(r, _)| *r).collect();
            self.legacy_reply(interface, from, query, &refs, &published, now);
            return;
        }
        let all_unique = found.iter().all(|(r, _)| r.kind.unique());
        let mut group_answers: Vec<Ref> = Vec::new();
        let mut direct_answers: Vec<Ref> = Vec::new();
        for (r, unicast) in found {
            // §5.4: asked for unicast, and multicast within a quarter of
            // its TTL, it goes to the asker; otherwise to all.
            let quarter = r.kind.ttl() as u64 * 1000 / 4;
            if unicast && self.multicast_within(interface, r, now, quarter) {
                direct_answers.push(r);
            } else {
                group_answers.push(r);
            }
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
        let wait = if delay == 0 {
            Wait::AtOnce
        } else {
            Wait::Delayed
        };
        let due = later(now, delay);
        if !group_answers.is_empty() {
            self.schedule(interface, None, &group_answers, due, wait, Some(from));
        }
        if !direct_answers.is_empty() {
            self.schedule(
                interface,
                Some(from),
                &direct_answers,
                due,
                wait,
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
        owner: usize,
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
        if !phase.published() {
            // Lexicographically earlier: wait a second (or, while
            // conflicts come fast, as long as any probe attempt), then
            // probe afresh. Counted as a conflict, so that a stranger
            // cannot keep us probing faster than §8.1 allows.
            if order == Ordering::Less {
                self.conflict(now, owner);
                let at = if self.slowed(now, Some(owner)) {
                    self.probe_start(now, Some(owner))
                } else {
                    later(now, DEFER)
                };
                if let Some(claim) = self.claim_mut(owner) {
                    claim.set(interface, Phase::Probing { sent: 0, at });
                }
            }
            return true;
        }
        // The same records (our own probe heard back, or a twin):
        // nothing to defend.
        if order == Ordering::Equal {
            return true;
        }
        // Checking a held name again, with our probes out, and losing a
        // simultaneous probe (§8.2): the check is contested; given up.
        if matches!(phase, Phase::Verifying { sent: 1.., .. }) && order == Ordering::Less {
            self.conflict(now, owner);
            if self.contest(owner, now) {
                return true;
            }
        }
        let defense: Vec<Ref> = Self::kinds(owner)
            .iter()
            .filter(|k| k.unique())
            .map(|k| Ref { owner, kind: *k })
            .collect();
        // §5.4: a QU probe is answered by unicast, and by multicast too
        // unless multicast within a quarter TTL.
        let quarter = HOST_TTL as u64 * 1000 / 4;
        let recently = defense
            .iter()
            .all(|r| self.multicast_within(interface, *r, now, quarter));
        if question.unicast_response {
            self.schedule(interface, Some(from), &defense, now, Wait::Defense, None);
        }
        if !question.unicast_response || !recently {
            self.schedule(interface, None, &defense, now, Wait::Defense, None);
        }
        true
    }

    fn legacy_reply(
        &mut self,
        interface: IfIndex,
        from: SocketAddr,
        query: &Message,
        answers: &[Ref],
        published: &[(Ref, Vec<Record>)],
        now: u64,
    ) {
        // §6.7: TTLs of at most ten seconds and no cache-flush bit.
        let legacy = |mut r: Record| {
            r.ttl = r.ttl.min(LEGACY_TTL);
            r.cache_flush = false;
            r
        };
        let records = |refs: &[Ref]| -> Vec<Record> {
            refs.iter()
                .filter_map(|r| published.iter().find(|(p, _)| p == r))
                .flat_map(|(_, rs)| rs.iter().cloned().map(legacy))
                .collect()
        };
        let additionals = records(&Self::additionals(answers, published));
        let answers = records(answers);
        // §6.7: the ID and the questions repeated, as a DNS server would.
        let mut reply = Message::response();
        reply.id = query.id;
        reply.recursion_desired = query.recursion_desired;
        reply.questions = query.questions.clone();
        let (mut messages, oversized) = Self::pack(&reply, answers, additionals, LEGACY_MESSAGE);
        self.dropped.oversized = self.dropped.oversized.saturating_add(oversized);
        if messages.is_empty() {
            return;
        }
        let mut first = messages.swap_remove(0);
        // What did not fit is cut, as a DNS server would say.
        first.truncated = !messages.is_empty();
        if self.unicast_allowed(from, now) {
            self.queue_or_count(interface, from, &first, now);
        }
    }

    /// Queues answers to go at `due`, merged with the answers already
    /// waiting of the same kind for the same interface and destination
    /// (§6.4).
    fn schedule(
        &mut self,
        interface: IfIndex,
        to: Option<SocketAddr>,
        answers: &[Ref],
        due: u64,
        wait: Wait,
        asker: Option<SocketAddr>,
    ) {
        let mut refs = Refs::new(self.owners());
        for r in answers {
            refs.insert(*r);
        }
        if let Some(pending) = self
            .pending
            .iter_mut()
            .find(|p| p.interface == interface && p.to == to && p.wait == wait)
        {
            pending.refs.union(&refs);
            pending.due = pending.due.min(due);
            if pending.asker != asker {
                pending.asker = None;
            }
            return;
        }
        if self.pending.len() >= self.limits.max_pending {
            self.dropped.answers = self.dropped.answers.saturating_add(1);
            return;
        }
        self.pending.push(Pending {
            interface,
            due,
            to,
            refs,
            wait,
            asker,
        });
    }

    // Packets out.

    /// Everything due by `now`: goodbyes, probes, announcements and
    /// answers.
    fn tick(&mut self, now: u64) {
        self.send_goodbyes(now);
        let indexes: Vec<IfIndex> = self.interfaces.iter().map(|i| i.index).collect();
        for interface in indexes {
            self.tick_interface(interface, now);
        }
    }

    /// Everything due by `now` on one interface. A probe or announcement
    /// that finds the queue of packets full does not count: its phase
    /// stays due and it goes at the next call, once there is room; so no
    /// name is answered as ours before three probes for it have gone.
    fn tick_interface(&mut self, interface: IfIndex, now: u64) {
        let owners = self.present();
        // Remembered checks now due.
        for &owner in &owners {
            let Some(claim) = self.claim(owner) else {
                continue;
            };
            if !claim.check_due.contains(&interface)
                || Self::check_due_at(claim).is_some_and(|at| at > now)
            {
                continue;
            }
            match claim.phase(interface) {
                // A check runs already, or the name is not held here:
                // nothing to remember.
                Some(Phase::Verifying { .. })
                | Some(Phase::Probing { .. })
                | Some(Phase::Probed)
                | None => {
                    if let Some(claim) = self.claim_mut(owner) {
                        claim.check_due.retain(|i| *i != interface);
                    }
                }
                // Checked once it is announced again.
                Some(Phase::Held) => {}
                Some(_) => self.start_check(owner, interface, now),
            }
        }
        // Probes due, by owner.
        let mut probing: Vec<(usize, u8, bool)> = Vec::new();
        let mut probes: Vec<(Question, Vec<Record>)> = Vec::new();
        for &owner in &owners {
            let (sent, at, verifying) = match self.claim(owner).and_then(|c| c.phase(interface)) {
                Some(Phase::Probing { sent, at }) => (sent, at, false),
                Some(Phase::Verifying { sent, at }) => (sent, at, true),
                _ => continue,
            };
            if at > now {
                continue;
            }
            if sent >= PROBES {
                // Probed; or checked, uncontested: announced once more
                // (cache-flush), to put right caches the conflicting
                // record reached.
                let next = if verifying {
                    Phase::Announcing {
                        sent: ANNOUNCEMENTS - 1,
                        at: now,
                    }
                } else {
                    Phase::Probed
                };
                if let Some(claim) = self.claim_mut(owner) {
                    claim.set(interface, next);
                }
                continue;
            }
            // §8.1: ANY, for every type of the name. Sent QM, not QU as
            // §8.1 suggests: a unicast reply to port 5353 may reach
            // another responder's socket on this machine instead of ours.
            if let Some(name) = self.claim(owner).map(|c| c.name.clone()) {
                probes.push((
                    Question::new(name, TYPE_ANY),
                    self.proposals(owner, interface),
                ));
                probing.push((owner, sent, verifying));
            }
        }
        let queued = self.send_probes(interface, probes, now);
        for ((owner, sent, verifying), queued) in probing.into_iter().zip(queued) {
            if queued {
                let sent = sent.saturating_add(1);
                let at = later(now, PROBE_INTERVAL);
                let next = if verifying {
                    Phase::Verifying { sent, at }
                } else {
                    Phase::Probing { sent, at }
                };
                if let Some(claim) = self.claim_mut(owner) {
                    claim.set(interface, next);
                }
            }
        }
        // Probed names, and held services, announce once the host name is
        // won here; the host first, so services see it in the same call.
        for &owner in &owners {
            let Some(phase) = self.claim(owner).and_then(|c| c.phase(interface)) else {
                continue;
            };
            let ready = match phase {
                Phase::Probed => owner == 0 || self.host.published(interface),
                Phase::Held => self.host.published(interface),
                _ => false,
            };
            if ready {
                if let Some(claim) = self.claim_mut(owner) {
                    claim.set(interface, Phase::Announcing { sent: 0, at: now });
                }
            }
        }
        // Announcements due: §8.3, every record, in the answers.
        let mut announcing: Vec<(usize, u8)> = Vec::new();
        let mut out: Vec<(Ref, u64)> = Vec::new();
        for &owner in &owners {
            let Some(Phase::Announcing { sent, at }) =
                self.claim(owner).and_then(|c| c.phase(interface))
            else {
                continue;
            };
            if at > now {
                continue;
            }
            for kind in Self::kinds(owner) {
                out.push((Ref { owner, kind: *kind }, MULTICAST_INTERVAL));
            }
            announcing.push((owner, sent));
        }
        // Answers due.
        let mut direct: Vec<(SocketAddr, Vec<Ref>, Wait)> = Vec::new();
        let published = self.published(interface);
        let mut waiting = Vec::new();
        for mut pending in core::mem::take(&mut self.pending) {
            if pending.interface != interface || pending.due > now {
                waiting.push(pending);
                continue;
            }
            // What is still ours.
            let current: Vec<Ref> = pending
                .refs
                .iter()
                .filter(|r| published.iter().any(|(p, _)| p == r))
                .collect();
            if current.is_empty() {
                continue;
            }
            match pending.to {
                Some(to) => direct.push((to, current, pending.wait)),
                None if pending.wait == Wait::Defense => {
                    // §6: defending, at most every 250 ms.
                    let last = current
                        .iter()
                        .filter_map(|r| self.last_multicast(interface, *r))
                        .max();
                    match last {
                        Some(last) if now < later(last, DEFENSE_INTERVAL) => {
                            pending.due = later(last, DEFENSE_INTERVAL);
                            waiting.push(pending);
                        }
                        _ => out.extend(current.into_iter().map(|r| (r, DEFENSE_INTERVAL))),
                    }
                }
                None => {
                    // §6: a record multicast within the last second waits
                    // for the second to pass, not dropped: the asker did
                    // not list it as known (§7.1), so did not hear it
                    // (a link just healed, a packet lost).
                    let (recent, ready): (Vec<Ref>, Vec<Ref>) =
                        current.into_iter().partition(|r| {
                            self.multicast_within(interface, *r, now, MULTICAST_INTERVAL)
                        });
                    out.extend(ready.into_iter().map(|r| (r, MULTICAST_INTERVAL)));
                    let due = recent
                        .iter()
                        .filter_map(|r| self.last_multicast(interface, *r))
                        .map(|at| later(at, MULTICAST_INTERVAL))
                        .min();
                    if let Some(due) = due {
                        pending.refs = Refs::new(self.owners());
                        for r in recent {
                            pending.refs.insert(r);
                        }
                        pending.due = due.max(later(now, 1));
                        waiting.push(pending);
                    }
                }
            }
        }
        self.pending = waiting;
        // Announcements and multicast answers first, then unicast.
        let failed = self.send_multicast(interface, out, now);
        for (owner, sent) in announcing {
            if failed.iter().any(|r| r.owner == owner) {
                continue;
            }
            let next = if sent.saturating_add(1) >= ANNOUNCEMENTS {
                Phase::Live
            } else {
                Phase::Announcing {
                    sent: sent.saturating_add(1),
                    at: later(now, ANNOUNCE_INTERVAL),
                }
            };
            if let Some(claim) = self.claim_mut(owner) {
                claim.set(interface, next);
            }
            if sent == 0 {
                self.report_won(owner);
            }
        }
        let mut refused: Vec<(Ref, u64)> = Vec::new();
        for (to, answers, wait) in direct {
            let additionals = Self::additionals(&answers, &published);
            let records = |refs: &[Ref]| -> Vec<Record> {
                refs.iter()
                    .filter_map(|r| published.iter().find(|(p, _)| p == r))
                    .flat_map(|(_, rs)| rs.iter().cloned())
                    .collect()
            };
            let (messages, oversized) = Self::pack(
                &Message::response(),
                records(&answers),
                records(&additionals),
                self.limits.max_message_len,
            );
            self.dropped.oversized = self.dropped.oversized.saturating_add(oversized);
            // One token a packet, from both budgets.
            let count = messages.len();
            for (index, message) in messages.into_iter().enumerate() {
                if !self.unicast_allowed(to, now) {
                    if index == 0 {
                        // Refused whole: multicast instead, only as the
                        // multicast limits allow.
                        refused.extend(answers.iter().map(|r| (*r, wait.interval())));
                    } else {
                        // Part sent: the rest is dropped (one counted
                        // already).
                        let rest = (count - index - 1) as u64;
                        self.dropped.unicast = self.dropped.unicast.saturating_add(rest);
                    }
                    break;
                }
                self.queue_or_count(interface, to, &message, now);
            }
        }
        if !refused.is_empty() {
            self.send_multicast(interface, refused, now);
        }
    }

    /// Reports a name won: a service's `Live` (after its rename, if that
    /// went unreported), or the host's unreported rename.
    fn report_won(&mut self, owner: usize) {
        if owner == 0 {
            if self.host.reported {
                return;
            }
            self.host.reported = true;
            if let Some(from) = self.host_unreported.take() {
                let to = self.host.name.clone();
                self.event(ResponderEvent::HostRenamed { from, to });
            }
            return;
        }
        let Some(service) = self.services.get_mut(owner - 1).and_then(Option::as_mut) else {
            return;
        };
        if service.claim.reported {
            return;
        }
        service.claim.reported = true;
        let id = service.id;
        let instance = service.spec.instance.clone();
        let renamed = service
            .unreported
            .take()
            .map(|from| ResponderEvent::Renamed {
                id,
                from,
                to: instance.clone(),
            });
        if let Some(event) = renamed {
            self.event(event);
        }
        self.event(ResponderEvent::Live { id, instance });
    }

    /// Sends the goodbyes due (§10.1), each twice; one that finds no
    /// room waits for the next call.
    fn send_goodbyes(&mut self, now: u64) {
        let mut at = 0;
        while let Some(leaving) = self.leaving.get(at).cloned() {
            if leaving.at > now {
                at += 1;
                continue;
            }
            let mut all_queued = true;
            let mut index = 0;
            for (interface, addresses) in &leaving.interfaces {
                let records: Vec<Record> = match &leaving.gone {
                    Gone::Host { name } => host_records(name, addresses, Kind::Addresses),
                    Gone::Service { service, host } => {
                        // The type's entry stays while another service of
                        // the type is published there.
                        let type_stays = self.services.iter().flatten().any(|s| {
                            s.type_name() == service.type_name() && s.claim.published(*interface)
                        });
                        SERVICE_KINDS
                            .iter()
                            .filter(|k| !(type_stays && **k == Kind::TypeEnum))
                            .filter(|k| **k != Kind::InstanceNsec)
                            .flat_map(|k| service_records(service, host, *k))
                            .collect()
                    }
                };
                let records: Vec<Record> = records
                    .into_iter()
                    .map(|mut r| {
                        r.ttl = 0;
                        r
                    })
                    .collect();
                let (messages, _) = Self::pack(
                    &Message::response(),
                    records,
                    Vec::new(),
                    self.limits.max_message_len,
                );
                for message in messages {
                    // Each message once a round: with the queue full part
                    // way, the rest go at the next call.
                    if index >= leaving.queued && all_queued {
                        if self.queue(*interface, group(), &message, now) {
                            if let Some(entry) = self.leaving.get_mut(at) {
                                entry.queued = index + 1;
                            }
                        } else {
                            all_queued = false;
                        }
                    }
                    index += 1;
                }
            }
            if !all_queued {
                return;
            }
            let Some(entry) = self.leaving.get_mut(at) else {
                return;
            };
            entry.queued = 0;
            entry.sent = entry.sent.saturating_add(1);
            entry.at = later(now, GOODBYE_INTERVAL);
            if entry.sent >= GOODBYES {
                self.leaving.remove(at);
            } else {
                at += 1;
            }
        }
    }

    /// Sends probes, as few messages as hold them; returns, for each,
    /// whether it was queued.
    fn send_probes(
        &mut self,
        interface: IfIndex,
        probes: Vec<(Question, Vec<Record>)>,
        now: u64,
    ) -> Vec<bool> {
        let size = self.limits.max_message_len;
        let mut queued = vec![false; probes.len()];
        let mut message = Message::query(Vec::new());
        let mut members: Vec<usize> = Vec::new();
        for (index, (question, proposed)) in probes.into_iter().enumerate() {
            let mut next = message.clone();
            next.questions.push(question.clone());
            next.authorities.extend(proposed.iter().cloned());
            if fits(&next, size) || message.questions.is_empty() {
                message = next;
                members.push(index);
                continue;
            }
            self.queue_probe(interface, &message, &members, &mut queued, now);
            message = Message::query(vec![question]);
            message.authorities = proposed;
            members = vec![index];
        }
        if !message.questions.is_empty() {
            self.queue_probe(interface, &message, &members, &mut queued, now);
        }
        queued
    }

    fn queue_probe(
        &mut self,
        interface: IfIndex,
        message: &Message,
        members: &[usize],
        queued: &mut [bool],
        now: u64,
    ) {
        if self.queue(interface, group(), message, now) {
            for member in members {
                if let Some(entry) = queued.get_mut(*member) {
                    *entry = true;
                }
            }
        } else {
            self.dropped.transmits = self.dropped.transmits.saturating_add(1);
        }
    }

    /// Multicasts record sets, each at most once per its interval (RFC
    /// 6762 §6), with their additional records.
    /// Returns the sets that found the queue full (not sent, and not
    /// noted as multicast).
    fn send_multicast(&mut self, interface: IfIndex, out: Vec<(Ref, u64)>, now: u64) -> Vec<Ref> {
        let mut answers: Vec<Ref> = Vec::new();
        for (r, interval) in out {
            if !self.multicast_within(interface, r, now, interval) && !answers.contains(&r) {
                answers.push(r);
            }
        }
        let published = self.published(interface);
        answers.retain(|r| published.iter().any(|(p, _)| p == r));
        if answers.is_empty() {
            return Vec::new();
        }
        let additionals = Self::additionals(&answers, &published);
        let records = |refs: &[Ref]| -> Vec<Record> {
            let mut out = Vec::new();
            for (_, rs) in refs
                .iter()
                .filter_map(|r| published.iter().find(|(p, _)| p == r))
            {
                for record in rs {
                    push_new(&mut out, record.clone());
                }
            }
            out
        };
        let (messages, oversized) = Self::pack(
            &Message::response(),
            records(&answers),
            records(&additionals),
            self.limits.max_message_len,
        );
        self.dropped.oversized = self.dropped.oversized.saturating_add(oversized);
        let mut failed: Vec<Ref> = Vec::new();
        for message in messages {
            if self.queue(interface, group(), &message, now) {
                continue;
            }
            self.dropped.transmits = self.dropped.transmits.saturating_add(1);
            for record in &message.answers {
                for (r, rs) in &published {
                    if answers.contains(r)
                        && !failed.contains(r)
                        && rs.iter().any(|x| same(x, record))
                    {
                        failed.push(*r);
                    }
                }
            }
        }
        let sent: Vec<Ref> = answers
            .into_iter()
            .filter(|r| !failed.contains(r))
            .collect();
        self.mark_multicast(interface, &sent, now);
        failed
    }

    /// Answers spread over as few messages as hold them within `size`,
    /// each message then given the additional records that fit; with the
    /// count of answers too large to go even alone, which are dropped.
    fn pack(
        template: &Message,
        answers: Vec<Record>,
        additionals: Vec<Record>,
        size: usize,
    ) -> (Vec<Message>, u64) {
        if !fits(template, size) {
            return (Vec::new(), 0);
        }
        let mut oversized = 0;
        let mut messages = Vec::new();
        let mut current = template.clone();
        for record in answers {
            current.answers.push(record);
            if fits(&current, size) {
                continue;
            }
            let Some(record) = current.answers.pop() else {
                continue;
            };
            if !current.answers.is_empty() {
                messages.push(core::mem::replace(&mut current, template.clone()));
            }
            current.answers.push(record);
            if !fits(&current, size) {
                current.answers.pop();
                oversized += 1;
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
                if !fits(message, size) {
                    message.additionals.pop();
                }
            }
        }
        (messages, oversized)
    }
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
        assert_eq!(numbered("Mix (99999999999)"), ("Mix (99999999999)", 1));
        assert_eq!(instance_text("Mix", 2), "Mix (2)");
        // 62 two-byte characters cut on a boundary.
        let long: String = core::iter::repeat_n('\u{e9}', 40).collect();
        let renamed = instance_text(&long, 12);
        assert!(renamed.len() <= MAX_LABEL);
        assert!(renamed.ends_with(" (12)"));
        assert_eq!(instance_text("Mix", u32::MAX), "Mix (4294967295)");
        assert_eq!(host_label(b"amp-1", 2), b"amp-1-2");
        assert_eq!(host_label(&[b'h'; 63], 3).len(), 63);
        assert_eq!(cut(&[0xff; 10], 3), &[0xff; 3]);
    }

    #[test]
    fn services_name_keeps_the_domain() {
        assert_eq!(
            services_name(&Name::new("_oca._tcp.local").unwrap()),
            Name::new("_services._dns-sd._udp.local").unwrap()
        );
    }

    #[test]
    fn refs_round_trip_and_buckets_saturate() {
        let mut refs = Refs::new(33);
        let samples = [
            Ref {
                owner: 0,
                kind: Kind::Addresses,
            },
            Ref {
                owner: 32,
                kind: Kind::TypeEnum,
            },
            Ref {
                owner: 7,
                kind: Kind::Srv,
            },
        ];
        for r in samples {
            refs.insert(r);
        }
        // Past the end: ignored.
        refs.insert(Ref {
            owner: 40,
            kind: Kind::Ptr,
        });
        let got: Vec<Ref> = refs.iter().collect();
        assert_eq!(got.len(), 3);
        for r in samples {
            assert!(got.contains(&r));
        }
        let mut bucket = Bucket::full(u32::MAX, 0);
        bucket.refill(u64::MAX, u32::MAX, u32::MAX);
        assert!(bucket.has());
        let mut empty = Bucket::full(0, u64::MAX);
        empty.refill(0, 5, 0);
        assert!(!empty.has());
    }
}
