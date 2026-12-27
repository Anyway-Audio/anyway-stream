// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The other half of PTP by address: a clock that leads grants its
//! messages to the machines that ask for them (IEEE 1588-2019 16.1).
//!
//! **Who is served.** PTP has no proof of address: whoever forges the
//! address of another machine in one request makes this clock send to that
//! machine. So by default only addresses on the interface's own subnets are
//! served, with a time to live of 1: nothing of it leaves the link, where
//! the clock's multicast messages arrive anyway. A client behind a router
//! is served only when a person has listed its address. A request from
//! anywhere else gets no answer at all.
//!
//! **How much.** One message is answered with one of about its size, 4 a
//! second to an address, and 64 in all to neighbours. A neighbour that is
//! new gets Syncs only when it asks this clock by its name, which it knows
//! from the first grant: whoever forges a neighbour's address from beyond
//! the link, and does not see the answer, gets it ten Announces for a
//! message, however often.
//!
//! A neighbour that is not listed is granted 10 s at first, and then 60 s
//! at a time once it has asked again 3 s later or more. That second message
//! proves nothing, as it can be forged like the first by somebody on the
//! link, who hears this clock's name; without the name it changes nothing.
//! So, for two messages of 102 octets in a neighbour's name, that neighbour
//! gets up to 70 s of messages: some 88 kB at 8 Syncs a second, 168 kB at 16,
//! the most that is granted. For one message it is 10 s. At
//! most 16 first grants stand at a time. One that names this clock takes the
//! place of one that never did, so 16 names forged from beyond the link, again
//! and again, keep out only a new neighbour that does not name it until it is
//! granted something, as `ptp4l` 4.4. By asking again by name, a forger on the
//! link can hold every place but those kept for the listed, [`MAX_CLIENTS`] in all,
//! and new neighbours are refused meanwhile. All of it stays on the link.
//!
//! An address that is listed is taken at its word: 300 s at once, by name or
//! not. Where the network lets forged sources through, one message of 102
//! octets in its name brings it some 375 kB at 8 Syncs a second, 720 kB at
//! 16, and across the routers. PTP has nothing against that.
//!
//! **What it can't prevent.** On its link, somebody can forge a client's
//! cancel, take the free places for neighbours, or spend the answers of an
//! address. A client that is served has answers of its own, asks again
//! when it is cancelled, and a listed one has its place. A client that asks
//! for Announces only (the second choice of a follower) is heard only as it
//! renews, so two others at its address can have its place meanwhile.

use super::*;
use crate::ordinary_clock::Bucket;

/// Clients served at a time.
pub const MAX_CLIENTS: usize = 64;
/// Addresses beyond the own subnets that can be listed.
pub const MAX_LISTED: usize = 32;
/// Clients at one address: a machine may run two programs.
const PER_ADDRESS: usize = 2;
/// A client not heard for this long gives way to another at its address.
const GONE_NS: i64 = 10 * S;
/// The longest grant, whatever is asked.
const MAX_GRANT_S: u32 = 300;
/// The longest first grant to a neighbour that is not listed.
pub(crate) const FIRST_GRANT_S: u32 = 10;
/// A neighbour is no longer new once it asked again this long after its
/// first grant.
const PROVEN_NS: i64 = 3 * S;
/// The longest later grant to such a neighbour: how long what somebody
/// forges in its name goes on.
pub(crate) const NEIGHBOUR_GRANT_S: u32 = 60;
/// The shortest interval granted, 2^-4 s: 16 Syncs a second.
const FASTEST_LOG: i8 = -4;
/// First grants to neighbours standing at a time.
pub(crate) const MAX_NEW: usize = 16;
/// Answers a second, and at once, to one address, to all neighbours, and
/// kept for each client that is served, whatever the others ask.
pub(crate) const REPLY_RATE_SOURCE: i64 = 4;
const REPLY_BURST_SOURCE: i64 = 8;
pub(crate) const REPLY_RATE_ALL: i64 = 64;
const REPLY_BURST_ALL: i64 = 64;
const REPLY_RATE_KEPT: i64 = 1;
const REPLY_BURST_KEPT: i64 = 4;
/// Addresses whose answers are counted.
const SOURCES: usize = 128;

/// The clients beyond the interface's own subnets that may be served, up
/// to [`MAX_LISTED`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct UnicastClients([Option<UnicastAddress>; MAX_LISTED]);

impl Default for UnicastClients {
    fn default() -> Self {
        UnicastClients([None; MAX_LISTED])
    }
}

impl UnicastClients {
    /// These clients.
    pub fn new(addresses: &[IpAddr]) -> Result<Self, UnicastAddressError> {
        let mut clients = UnicastClients::default();
        super::fill(&mut clients.0, addresses)?;
        Ok(clients)
    }

    /// The addresses, in the order given.
    pub fn iter(&self) -> impl Iterator<Item = UnicastAddress> + '_ {
        self.0.iter().copied().flatten()
    }

    /// Whether `ip` is one of them.
    pub fn contains(&self, ip: IpAddr) -> bool {
        self.iter().any(|address| address.ip() == ip)
    }
}

impl std::fmt::Debug for UnicastClients {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter().map(|a| a.ip())).finish()
    }
}

/// What a clock that serves by address does, for a host to show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnicastServing {
    /// Clients that have something granted now.
    pub clients: usize,
    /// Of those, neighbours on their first, short grant.
    pub new_clients: usize,
    /// Grants made since the start.
    pub grants: u64,
    /// Services refused as this clock does not lead.
    pub refused_not_leading: u64,
    /// Services refused as they, or their interval, are not offered.
    pub refused_not_offered: u64,
    /// Services refused for want of a place.
    pub refused_full: u64,
    /// Services refused to a new neighbour that had not asked this clock by
    /// its name.
    pub refused_unnamed: u64,
    /// Messages not answered: their sender is neither a neighbour nor
    /// listed.
    pub ignored_not_listed: u64,
    /// Messages not answered: more than are answered.
    pub ignored_too_many: u64,
    /// Messages not answered: of another PTP domain, or not readable.
    pub ignored_not_for_us: u64,
    /// Delay_Reqs not answered: more than were granted.
    pub delay_reqs_refused: u64,
}

impl std::fmt::Display for UnicastServing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = if self.clients == 1 { "" } else { "s" };
        write!(f, "serves {} client{s} by address", self.clients)?;
        for (count, what) in [
            (
                self.refused_not_leading,
                "refused as this clock did not lead",
            ),
            (self.refused_not_offered, "refused as not offered"),
            (self.refused_full, "refused for want of a place"),
            (self.refused_unnamed, "refused until asked for by name"),
            (
                self.ignored_not_listed,
                "not answered: from another subnet and not listed",
            ),
            (self.ignored_too_many, "not answered: too many"),
            (
                self.ignored_not_for_us,
                "not answered: of another PTP domain, or not readable",
            ),
            (self.delay_reqs_refused, "Delay_Reqs over the rate granted"),
        ] {
            if count > 0 {
                write!(f, "; {count} {what}")?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct Granted {
    log: i8,
    until_ns: i64,
    /// When the next message is due.
    next_ns: i64,
}

struct Client {
    /// Names it in [`crate::ordinary_clock::Sent::UnicastSync`].
    id: u32,
    to: Destination,
    identity: PortIdentity,
    listed: bool,
    grants: [Option<Granted>; 3],
    since_ns: i64,
    /// When it last asked for something, or sent a Delay_Req.
    heard_ns: i64,
    /// It asked again: more than one request came from it.
    proven: bool,
    /// It asked this clock by its name.
    named: bool,
    /// Cancels of a withdrawn service still to send, and when.
    cancels: [(u8, i64); 3],
    /// Last sequenceIds of each type to it (7.3.7).
    announce_sequence: u16,
    sync_sequence: u16,
    signaling_sequence: u16,
    /// Answers kept for it, and its Delay_Reqs.
    kept: Bucket,
    delay_reqs: Bucket,
}

impl Client {
    fn granted(&self, now_ns: i64) -> bool {
        self.grants.iter().flatten().any(|g| now_ns < g.until_ns)
    }

    fn is_new(&self) -> bool {
        !self.listed && !self.proven
    }
}

/// A message due to a client, for the clock to fill in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Due {
    Announce {
        to: Destination,
        sequence: u16,
    },
    Sync {
        to: Destination,
        client: u32,
        sequence: u16,
    },
}

/// Who is served, with what: see the module's documentation.
pub(crate) struct Grantor {
    own: PortIdentity,
    domain: u8,
    ranges: Option<IntervalRanges>,
    listed: UnicastClients,
    subnets: Vec<(Ipv4Addr, Ipv4Addr)>,
    clients: Vec<Client>,
    next_id: u32,
    all: Bucket,
    sources: Vec<(Ipv4Addr, Bucket)>,
    /// The same for the listed, each its own: no neighbour takes from it.
    listed_sources: Vec<(UnicastAddress, Bucket)>,
    left: bool,
    rng: u64,
    counts: UnicastServing,
}

impl Grantor {
    pub(crate) fn new(
        own: PortIdentity,
        domain: u8,
        profile: PtpProfile,
        listed: UnicastClients,
        seed: u64,
    ) -> Self {
        Grantor {
            own,
            domain,
            ranges: profile.interval_ranges(),
            listed,
            subnets: Vec::new(),
            clients: Vec::with_capacity(MAX_CLIENTS),
            next_id: 0,
            all: Bucket::full(REPLY_BURST_ALL, 0),
            sources: Vec::with_capacity(SOURCES),
            listed_sources: listed
                .iter()
                .map(|address| (address, Bucket::full(REPLY_BURST_SOURCE, 0)))
                .collect(),
            left: false,
            rng: seed,
            counts: UnicastServing::default(),
        }
    }

    pub(crate) fn set_subnets(&mut self, subnets: Vec<(Ipv4Addr, Ipv4Addr)>) {
        self.subnets = subnets;
    }

    /// The clock took a new identity: what it granted was in the old
    /// one's name.
    pub(crate) fn set_identity(&mut self, own: PortIdentity) {
        self.own = own;
        self.clients.clear();
    }

    /// How a client at `from` is reached; `None` for one not to be served.
    fn destination(&self, from: IpAddr) -> Option<(Destination, bool)> {
        let address = UnicastAddress::new(from).ok()?;
        if self.listed.contains(from) {
            return Some((Destination::given(address), true));
        }
        let IpAddr::V4(ip) = from else {
            return None;
        };
        let neighbour = on_subnets(&self.subnets, ip) && !not_a_host(&self.subnets, ip);
        neighbour.then_some((Destination::neighbour(address), false))
    }

    /// Whether one more answer may go to `from`.
    fn may_reply(&mut self, from: Ipv4Addr, client: Option<usize>, now_ns: i64) -> bool {
        if let Some(n) = client {
            let kept = &mut self.clients[n].kept;
            if kept.ready(REPLY_RATE_KEPT, REPLY_BURST_KEPT, now_ns) {
                kept.take();
                return true;
            }
        }
        if let Some((_, bucket)) = self
            .listed_sources
            .iter_mut()
            .find(|(address, _)| address.ip() == IpAddr::V4(from))
        {
            let ready = bucket.ready(REPLY_RATE_SOURCE, REPLY_BURST_SOURCE, now_ns);
            if ready {
                bucket.take();
            }
            return ready;
        }
        let known = self.sources.iter().position(|(ip, _)| *ip == from);
        let n = match known {
            Some(n) => n,
            None => {
                if self.sources.len() >= SOURCES {
                    // Only one whose bucket is full gives way: forgetting
                    // it loses nothing.
                    let full = self.sources.iter().position(|(_, bucket)| {
                        bucket.full_at(REPLY_RATE_SOURCE, REPLY_BURST_SOURCE, now_ns)
                    });
                    let Some(full) = full else {
                        return false;
                    };
                    self.sources.swap_remove(full);
                }
                self.sources
                    .push((from, Bucket::full(REPLY_BURST_SOURCE, now_ns)));
                self.sources.len() - 1
            }
        };
        let source = &mut self.sources[n].1;
        if !source.ready(REPLY_RATE_SOURCE, REPLY_BURST_SOURCE, now_ns)
            || !self.all.ready(REPLY_RATE_ALL, REPLY_BURST_ALL, now_ns)
        {
            return false;
        }
        source.take();
        self.all.take();
        true
    }

    /// Reads a Signaling message sent to this clock's address, and gives
    /// the one answer to it, if any.
    pub(crate) fn signaling(
        &mut self,
        message: &signaling::Signaling<'_>,
        from: Option<IpAddr>,
        leads: bool,
        now_ns: i64,
    ) -> Option<(Destination, Vec<u8>)> {
        let source = message.header.source;
        if self.left
            || !signaling::is_for(message.target, self.own)
            || source.clock == self.own.clock
        {
            return None;
        }
        let asks = |tlv: &Tlv<'_>| matches!(tlv, Tlv::Request { .. } | Tlv::Cancel { .. });
        let tlvs = || message.tlvs().take(MAX_TLVS).flatten();
        let known = |c: &Client| Some(c.to.ip()) == from && c.identity == source;
        let client = self.clients.iter().position(known);
        if let Some(n) = client {
            for tlv in tlvs() {
                if let Tlv::AcknowledgeCancel {
                    message_type,
                    maintain_grant: false,
                    ..
                } = tlv
                {
                    if let Some(service) = Service::of(message_type) {
                        self.clients[n].cancels[service as usize].0 = 0;
                    }
                }
            }
        }
        if !tlvs().any(|tlv| asks(&tlv)) {
            return None;
        }
        let from = from?;
        let (Some((to, listed)), IpAddr::V4(ip)) = (self.destination(from), from) else {
            self.counts.ignored_not_listed += 1;
            return None;
        };
        let served = client.filter(|&n| self.clients[n].granted(now_ns));
        if !self.may_reply(ip, served, now_ns) {
            self.counts.ignored_too_many += 1;
            return None;
        }
        let mut answers = Vec::new();
        for tlv in tlvs() {
            match tlv {
                Tlv::Request {
                    message_type,
                    log_interval,
                    duration_s,
                } => {
                    let granted_s = self.request(
                        (to, listed, source),
                        message.target.clock == self.own.clock,
                        message_type,
                        log_interval,
                        duration_s,
                        leads,
                        now_ns,
                    );
                    answers.push(Tlv::Grant {
                        message_type,
                        log_interval,
                        duration_s: granted_s,
                        renewal_invited: granted_s > 0,
                    });
                }
                Tlv::Cancel {
                    message_type,
                    maintain_request,
                    ..
                } => {
                    let grant = Service::of(message_type).and_then(|service| {
                        let n = self.clients.iter().position(known)?;
                        Some(&mut self.clients[n].grants[service as usize])
                    });
                    let active = match grant {
                        Some(grant) if maintain_request => grant.is_some(),
                        Some(grant) => {
                            *grant = None;
                            false
                        }
                        None => false,
                    };
                    answers.push(Tlv::AcknowledgeCancel {
                        message_type,
                        // As in the cancel, unless there was nothing to
                        // maintain (16.1.3.1). This clock asks its clients
                        // for nothing.
                        maintain_request: active,
                        maintain_grant: false,
                    });
                }
                _ => {}
            }
        }
        let sequence = match self.clients.iter_mut().find(|c| known(c)) {
            Some(client) => {
                client.signaling_sequence = client.signaling_sequence.wrapping_add(1);
                client.signaling_sequence
            }
            // Nothing is kept of a stranger, so its number is random.
            None => self.random() as u16,
        };
        let bytes = signaling::write(&self.header(sequence), source, &answers)?;
        Some((to, bytes))
    }

    fn header(&self, sequence_id: u16) -> Header {
        Header {
            message_type: ptp::SIGNALING,
            domain: self.domain,
            flags: ptp::FLAG_UNICAST,
            correction: 0,
            source: self.own,
            sequence_id,
            log_interval: signaling_interval(),
        }
    }

    fn random(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.rng;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^ (x >> 31)
    }

    /// Grants one service, or refuses it: for how many seconds.
    #[allow(clippy::too_many_arguments)]
    fn request(
        &mut self,
        (to, listed, identity): (Destination, bool, PortIdentity),
        named: bool,
        message_type: u8,
        log: i8,
        asked_s: u32,
        leads: bool,
        now_ns: i64,
    ) -> u32 {
        // 16.1.1 lets a port in any state grant. A clock that does not lead
        // has no time to give, and says so.
        if !leads {
            self.counts.refused_not_leading += 1;
            return 0;
        }
        let service = Service::of(message_type)
            .filter(|_| asked_s > 0 && log >= FASTEST_LOG)
            .filter(|&service| super::allowed(&self.ranges, service, log));
        let Some(service) = service else {
            self.counts.refused_not_offered += 1;
            return 0;
        };
        if !listed && !named && service != Service::Announce {
            self.counts.refused_unnamed += 1;
            return 0;
        }
        let Some(n) = self.place((to, listed, identity), named, now_ns) else {
            self.counts.refused_full += 1;
            return 0;
        };
        let client = &mut self.clients[n];
        client.heard_ns = now_ns;
        client.named |= named;
        // Not by a request that does not name this clock: who forges it from
        // beyond the link does not know the name, however often it asks.
        client.proven |= named && now_ns.saturating_sub(client.since_ns) >= PROVEN_NS;
        let most = match (client.listed, client.proven) {
            (true, _) => MAX_GRANT_S,
            (false, true) => NEIGHBOUR_GRANT_S,
            (false, false) => FIRST_GRANT_S,
        };
        let until_ns = now_ns + i64::from(asked_s.min(most)) * S;
        let slot = &mut client.grants[service as usize];
        let before = slot.filter(|grant| now_ns < grant.until_ns);
        // A renewal never takes from what is left (16.1.3).
        let until_ns = before.map_or(until_ns, |grant| grant.until_ns.max(until_ns));
        let next_ns = before
            .filter(|grant| grant.log == log)
            .map_or(now_ns, |grant| grant.next_ns);
        *slot = Some(Granted {
            log,
            until_ns,
            next_ns,
        });
        client.cancels[service as usize].0 = 0;
        if service == Service::DelayResp && before.is_none_or(|grant| grant.log != log) {
            client.delay_reqs = Bucket::full(DELAY_BURST, now_ns);
        }
        self.counts.grants += 1;
        ((until_ns - now_ns) / S) as u32
    }

    /// The client's place, made if there is room for it. A neighbour that names
    /// this clock takes the place of one that never did, if need be.
    fn place(
        &mut self,
        who: (Destination, bool, PortIdentity),
        named: bool,
        now_ns: i64,
    ) -> Option<usize> {
        let place = self.free_place(who, now_ns);
        if place.is_some() || !named {
            return place;
        }
        let ip = who.0.ip();
        let full_here = self.clients.iter().filter(|c| c.to.ip() == ip).count() >= PER_ADDRESS;
        // The one that had the longest to name it.
        let blind = |(_, c): &(usize, &Client)| {
            !c.listed && !c.named && c.granted(now_ns) && (!full_here || c.to.ip() == ip)
        };
        let clients = self.clients.iter().enumerate().filter(blind);
        let (n, _) = clients.min_by_key(|(_, c)| c.since_ns)?;
        self.clients.remove(n);
        self.free_place(who, now_ns)
    }

    fn free_place(
        &mut self,
        (to, listed, identity): (Destination, bool, PortIdentity),
        now_ns: i64,
    ) -> Option<usize> {
        let same = |c: &Client| c.to.ip() == to.ip() && c.identity == identity;
        if let Some(n) = self.clients.iter().position(same) {
            if !self.clients[n].granted(now_ns) {
                // Back after its grants ran out: as new.
                self.clients[n].since_ns = now_ns;
                self.clients[n].proven = false;
                self.clients[n].named = false;
                if !listed && self.new_clients(now_ns) >= MAX_NEW {
                    return None;
                }
            }
            return Some(n);
        }
        self.clients
            .retain(|c| c.granted(now_ns) || c.cancels.iter().any(|(left, _)| *left > 0));
        let at_address = self.clients.iter().filter(|c| c.to.ip() == to.ip()).count();
        if at_address >= PER_ADDRESS {
            // A clock that only follows has another identity at each start:
            // what it left behind makes room for it.
            let (n, client) = self
                .clients
                .iter()
                .enumerate()
                .filter(|(_, c)| c.to.ip() == to.ip())
                .min_by_key(|(_, c)| c.heard_ns)?;
            if now_ns.saturating_sub(client.heard_ns) < GONE_NS {
                return None;
            }
            self.clients.remove(n);
        }
        if self.clients.len() >= MAX_CLIENTS {
            return None;
        }
        // A place for each listed client that is not here now: neither a
        // neighbour takes it nor a second one at a listed address.
        let here = |ip: IpAddr| self.clients.iter().any(|c| c.to.ip() == ip);
        if !listed || here(to.ip()) {
            let kept = self.listed.iter().filter(|a| !here(a.ip())).count();
            if self.clients.len() + kept >= MAX_CLIENTS {
                return None;
            }
        }
        if !listed && self.new_clients(now_ns) >= MAX_NEW {
            return None;
        }
        let random = self.random();
        self.next_id = self.next_id.wrapping_add(1);
        self.clients.push(Client {
            id: self.next_id,
            to,
            identity,
            listed,
            grants: [None; 3],
            since_ns: now_ns,
            heard_ns: now_ns,
            proven: false,
            named: false,
            cancels: [(0, 0); 3],
            announce_sequence: random as u16,
            sync_sequence: (random >> 16) as u16,
            signaling_sequence: (random >> 32) as u16,
            kept: Bucket::full(REPLY_BURST_KEPT, now_ns),
            delay_reqs: Bucket::full(DELAY_BURST, now_ns),
        });
        Some(self.clients.len() - 1)
    }

    fn new_clients(&self, now_ns: i64) -> usize {
        self.clients
            .iter()
            .filter(|c| c.is_new() && c.granted(now_ns))
            .count()
    }

    /// A Delay_Req from `from` under `identity`: `Some` when its answers
    /// were granted, with where the answer goes, or `None` in it when it
    /// came faster than granted.
    pub(crate) fn delay_req(
        &mut self,
        from: Option<IpAddr>,
        identity: PortIdentity,
        now_ns: i64,
    ) -> Option<Option<Destination>> {
        let client = self
            .clients
            .iter_mut()
            .find(|c| Some(c.to.ip()) == from && c.identity == identity)?;
        let grant = client.grants[Service::DelayResp as usize].filter(|g| now_ns < g.until_ns)?;
        // Twice what was granted: a follower may draw its waits from 0 to
        // twice the interval (9.5.11.2), and then asks several times in one.
        let rate = 2i64 << (-grant.log).clamp(0, 7);
        if !client.delay_reqs.ready(rate, DELAY_BURST, now_ns) {
            self.counts.delay_reqs_refused += 1;
            return Some(None);
        }
        client.delay_reqs.take();
        client.heard_ns = now_ns;
        Some(Some(client.to))
    }

    /// What is due to be sent at `now_ns`, and the cancels, when this clock
    /// has stopped leading: it sends no time it does not stand behind, so it
    /// stops at once and does not wait to be acknowledged.
    pub(crate) fn poll(
        &mut self,
        leads: bool,
        now_ns: i64,
    ) -> (Vec<Due>, Vec<(Destination, Vec<u8>)>) {
        let mut due = Vec::new();
        if self.left {
            return (due, Vec::new());
        }
        // Whatever it granted since the last pass too, if it led in between.
        if !leads {
            for client in &mut self.clients {
                for (grant, cancels) in client.grants.iter_mut().zip(&mut client.cancels) {
                    if grant.take().is_some_and(|grant| now_ns < grant.until_ns) {
                        *cancels = (CANCELS, now_ns);
                    }
                }
            }
        }
        for client in &mut self.clients {
            for service in [Service::Announce, Service::Sync] {
                let slot = &mut client.grants[service as usize];
                let Some(grant) = slot.as_mut() else {
                    continue;
                };
                if now_ns >= grant.until_ns {
                    *slot = None;
                    continue;
                }
                if now_ns < grant.next_ns {
                    continue;
                }
                let interval_ns = crate::ordinary_clock::log_interval_ns(grant.log);
                // On its own beat, unless that is lost by a whole interval.
                grant.next_ns = (grant.next_ns + interval_ns).max(now_ns + interval_ns / 2);
                due.push(if service == Service::Announce {
                    client.announce_sequence = client.announce_sequence.wrapping_add(1);
                    Due::Announce {
                        to: client.to,
                        sequence: client.announce_sequence,
                    }
                } else {
                    client.sync_sequence = client.sync_sequence.wrapping_add(1);
                    Due::Sync {
                        to: client.to,
                        client: client.id,
                        sequence: client.sync_sequence,
                    }
                });
            }
        }
        (due, self.cancels(now_ns))
    }

    fn cancels(&mut self, now_ns: i64) -> Vec<(Destination, Vec<u8>)> {
        let mut out = Vec::new();
        for n in 0..self.clients.len() {
            let client = &mut self.clients[n];
            let mut tlvs = Vec::new();
            for (service, (left, at)) in SERVICES.into_iter().zip(&mut client.cancels) {
                if *left > 0 && *at <= now_ns {
                    *left -= 1;
                    *at = now_ns + CANCEL_GAP_NS;
                    tlvs.push(cancel(service));
                }
            }
            if tlvs.is_empty() {
                continue;
            }
            client.signaling_sequence = client.signaling_sequence.wrapping_add(1);
            let (sequence, identity, to) = (client.signaling_sequence, client.identity, client.to);
            if let Some(bytes) = signaling::write(&self.header(sequence), identity, &tlvs) {
                out.push((to, bytes));
            }
        }
        out
    }

    /// The last messages: every grant cancelled, once. No answer is waited
    /// for.
    pub(crate) fn leave(&mut self, now_ns: i64) -> Vec<(Destination, Vec<u8>)> {
        let (_, out) = self.poll(false, now_ns);
        self.left = true;
        self.clients.clear();
        out
    }

    /// Every grant is forgotten: the machine slept, and its clients have
    /// long looked elsewhere, or its address changed.
    pub(crate) fn forget(&mut self) {
        self.clients.clear();
    }

    /// Where the Follow_Up of a Sync to `client` goes, if it is still
    /// served.
    pub(crate) fn client(&self, client: u32) -> Option<Destination> {
        self.clients.iter().find(|c| c.id == client).map(|c| c.to)
    }

    pub(crate) fn next_due_ns(&self) -> Option<i64> {
        self.clients
            .iter()
            .flat_map(|client| {
                let messages = client.grants[..2].iter().flatten().map(|g| g.next_ns);
                let cancels = client.cancels.iter().filter(|c| c.0 > 0).map(|c| c.1);
                messages.chain(cancels)
            })
            .min()
    }

    pub(crate) fn status(&self, now_ns: i64) -> UnicastServing {
        UnicastServing {
            clients: self.clients.iter().filter(|c| c.granted(now_ns)).count(),
            new_clients: self.new_clients(now_ns),
            ..self.counts
        }
    }
}

/// Delay_Reqs answered at once to a client that was granted answers.
const DELAY_BURST: i64 = 8;

/// Whether `ip` is a subnet's own number or its broadcast address.
fn not_a_host(subnets: &[(Ipv4Addr, Ipv4Addr)], ip: Ipv4Addr) -> bool {
    subnets.iter().any(|&(address, mask)| {
        let (mask, ip) = (u32::from(mask), u32::from(ip));
        let host = ip & !mask;
        // A /31 and a /32 have neither.
        mask.count_ones() < 31
            && u32::from(address) & mask == ip & mask
            && (host == 0 || host == !mask)
    })
}
