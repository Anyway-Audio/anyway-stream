// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! PTP by address, for networks that pass no multicast: a clock is given
//! the addresses of the clocks to follow (IEEE 1588-2019 17.4) and asks
//! each for the messages it needs, for a time, asking again before the
//! time is over (16.1, unicast message negotiation). Off unless addresses
//! are given; then the clock follows only, and neither sends to nor hears
//! the PTP groups.
//!
//! This is a layer in front of the [`crate::follower::Follower`], with no
//! sockets of its own. It decides whom to ask for what and when, and which
//! messages are heard at all: only those from an address in the table,
//! carrying the port identity that address gave with its grant, of a kind
//! it granted. Which of the clocks is best, and whether to trust its time,
//! stay the follower's to decide, by the same rules as by multicast.
//!
//! **A grant is a promise, not a sign of life.** A clock that was started
//! again knows nothing of what it granted. So a service that falls silent
//! for as long as the follower itself would wait (its Announce receipt
//! time-out; eight Sync intervals and at least 2 s; four Delay_Reqs
//! unanswered) is taken as no longer granted, and everything is asked of
//! that address again at once.
//!
//! **What it can't know.** The way to another subnet leads through
//! routers, whose queues delay the two directions differently. A clock
//! locked over them is off by half that difference, and nothing in PTP
//! shows it. Followed by address, a clock is timed by software stamps.

use std::net::{IpAddr, Ipv4Addr};

use anyway_stream_proto::ptp::signaling::{self, Tlv};
use anyway_stream_proto::ptp::{self, Header, PortIdentity};

use crate::follower::{self, IntervalRanges, PtpProfile};

pub mod serve;

pub(crate) use serve::{Due, Grantor};
pub use serve::{UnicastClients, UnicastServing, MAX_CLIENTS, MAX_LISTED};

/// The most clock addresses a [`UnicastTable`] holds.
pub const MAX_LEADERS: usize = 8;

/// Seconds asked for in a request unless configured: 300, as IEEE
/// 1588-2019 A.9.4.2 suggests.
pub const DEFAULT_DURATION_S: u32 = 300;
/// The durations that may be asked for: 10 s to 1000 s (A.9.4.2).
pub const DURATION_RANGE_S: std::ops::RangeInclusive<u32> = 10..=1000;

const S: i64 = 1_000_000_000;

/// The wait after each request without an answer, then every 16 s, for
/// good.
const UNANSWERED_NS: [i64; 5] = [S, 2 * S, 4 * S, 8 * S, 16 * S];
/// The longest of these waits while no clock is followed: whoever comes
/// back is found soon.
const UNANSWERED_ALONE_NS: i64 = 4 * S;
/// The wait after a refusal while a clock is followed, and while none is: a
/// standby clock refuses until it leads, and is needed the moment it does.
const REFUSED_NS: i64 = 16 * S;
const REFUSED_ALONE_NS: i64 = 2 * S;
/// Delay_Reqs sent in a row without an answer after which that grant is
/// taken as lost.
const UNANSWERED_DELAY_REQS: u32 = 5;
/// A cancel is sent this often at most, this far apart, until it is
/// acknowledged (16.1.1 leaves the number to the implementation).
const CANCELS: u8 = 3;
const CANCEL_GAP_NS: i64 = S;
/// The longest a grant is believed: a day.
const MAX_GRANT_S: u32 = 86_400;
/// TLVs of one message acted on.
const MAX_TLVS: usize = 4;
/// How long an address at which a service failed gives way to another
/// address of the same clock.
const FAILED_NS: i64 = 60 * S;
/// Requests for one service in a row without an answer after which it has
/// failed.
const UNANSWERED_REQUESTS: u32 = 3;
/// The longest from a Delay_Req to its Delay_Resp of a clock whose time can
/// be taken: the longest path delay taken, both ways.
const LONGEST_ROUND_NS: i64 = 20_000_000;
/// The same of one that was given up as too far: with a margin, so that one
/// at the limit does not come and go.
const NEARER_ROUND_NS: i64 = 18_000_000;
/// Longer rounds in a row that say the way is too long.
const LONG_ROUNDS: u32 = 3;
/// How long a message with a known clock's identity from another address is
/// told of.
const ELSEWHERE_NS: i64 = 60 * S;

/// The address of one clock. It holds either family; only IPv4 is taken so
/// far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnicastAddress(IpAddr);

/// Why an address, or a table of them, was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnicastAddressError {
    /// An IPv6 address: not built yet.
    Ipv6(IpAddr),
    /// Not the address of one machine: a group, a broadcast, or none.
    NotOneMachine(IpAddr),
    /// More than the table holds.
    TooMany {
        /// How many were given.
        given: usize,
        /// The most it holds.
        most: usize,
    },
    /// The same address twice.
    Twice(IpAddr),
}

impl std::fmt::Display for UnicastAddressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnicastAddressError::Ipv6(ip) => {
                write!(
                    f,
                    "{ip}: PTP runs over IPv4 only so far; give an IPv4 address"
                )
            }
            UnicastAddressError::NotOneMachine(ip) => {
                write!(f, "{ip} is not the address of one machine")
            }
            UnicastAddressError::TooMany { given, most } => {
                write!(f, "{given} addresses, and at most {most} are taken")
            }
            UnicastAddressError::Twice(ip) => write!(f, "{ip} is given twice"),
        }
    }
}

impl std::error::Error for UnicastAddressError {}

impl UnicastAddress {
    /// The clock at `ip`; refused when that is not one machine's address,
    /// or IPv6.
    pub fn new(ip: IpAddr) -> Result<Self, UnicastAddressError> {
        match ip {
            IpAddr::V6(_) => Err(UnicastAddressError::Ipv6(ip)),
            IpAddr::V4(v4) if v4.is_multicast() || v4.is_broadcast() || v4.is_unspecified() => {
                Err(UnicastAddressError::NotOneMachine(ip))
            }
            IpAddr::V4(_) => Ok(UnicastAddress(ip)),
        }
    }

    /// The address.
    pub fn ip(&self) -> IpAddr {
        self.0
    }
}

/// Where a message to one address goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Destination {
    address: UnicastAddress,
    routed: bool,
}

impl Destination {
    /// An address a person gave, wherever it is.
    pub(crate) fn given(address: UnicastAddress) -> Self {
        Destination {
            address,
            routed: true,
        }
    }

    /// The address of a machine on this link, given by nobody but itself.
    pub(crate) fn neighbour(address: UnicastAddress) -> Self {
        Destination {
            address,
            routed: false,
        }
    }

    /// Its address.
    pub fn ip(&self) -> IpAddr {
        self.address.0
    }

    /// The time to live it is to leave with: 64 to an address a person
    /// gave, and 1 to every other, so that nothing somebody else makes this
    /// machine send goes beyond its link.
    pub fn ttl(&self) -> u32 {
        if self.routed {
            64
        } else {
            1
        }
    }
}

/// The clocks to follow by address, up to [`MAX_LEADERS`]
/// (`unicastTimeTransmitterTable`, IEEE 1588-2019 17.4). Empty, the default, leaves
/// the clock on the PTP groups.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct UnicastTable([Option<UnicastAddress>; MAX_LEADERS]);

impl UnicastTable {
    /// These clocks. Their order means nothing: the best clock is followed,
    /// as by multicast.
    pub fn new(addresses: &[IpAddr]) -> Result<Self, UnicastAddressError> {
        let mut table = UnicastTable::default();
        fill(&mut table.0, addresses)?;
        Ok(table)
    }

    /// The addresses, in the order given.
    pub fn iter(&self) -> impl Iterator<Item = UnicastAddress> + '_ {
        self.0.iter().copied().flatten()
    }

    /// Whether there is none: the clock is on the PTP groups.
    pub fn is_empty(&self) -> bool {
        self.0[0].is_none()
    }

    /// Whether `ip` is one of them.
    pub fn contains(&self, ip: IpAddr) -> bool {
        self.iter().any(|address| address.0 == ip)
    }
}

/// Puts `addresses` into the empty places of a table, each checked.
fn fill(
    places: &mut [Option<UnicastAddress>],
    addresses: &[IpAddr],
) -> Result<(), UnicastAddressError> {
    if addresses.len() > places.len() {
        return Err(UnicastAddressError::TooMany {
            given: addresses.len(),
            most: places.len(),
        });
    }
    for (n, &ip) in addresses.iter().enumerate() {
        let address = UnicastAddress::new(ip)?;
        if places.contains(&Some(address)) {
            return Err(UnicastAddressError::Twice(ip));
        }
        places[n] = Some(address);
    }
    Ok(())
}

impl std::fmt::Debug for UnicastTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter().map(|a| a.0)).finish()
    }
}

/// Whether and how a [`crate::ptp_service::PtpService`] follows by address
/// ([`crate::ptp_service::PtpConfig::unicast`]). Off by default; more
/// fields may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnicastConfig {
    /// The clocks to follow. With any, the clock is a follower only (the
    /// service refuses a `serve` other than
    /// [`crate::ptp_service::Serve::Never`]): machines that took their time
    /// from this one by multicast get none from it any more.
    pub leaders: UnicastTable,
    /// For how many seconds messages are asked for at a time
    /// ([`DURATION_RANGE_S`]); asked again at half of it.
    pub duration_s: u32,
    /// Serve by address too: while this clock leads, machines that ask for
    /// its messages get them ([`serve`]). Its multicast messages go on
    /// beside them, unchanged. Not together with
    /// [`UnicastConfig::leaders`].
    pub serve: bool,
    /// Machines beyond the interface's own subnets that are served too.
    /// Others there get no answer.
    pub clients: UnicastClients,
}

impl Default for UnicastConfig {
    fn default() -> Self {
        UnicastConfig {
            leaders: UnicastTable::default(),
            duration_s: DEFAULT_DURATION_S,
            serve: false,
            clients: UnicastClients::default(),
        }
    }
}

/// What one address is doing for this clock now ([`UnicastLeader`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnicastState {
    /// Asked, and no answer in this long.
    NoAnswer {
        /// Since the first request without an answer, in seconds.
        for_s: u32,
    },
    /// It answers, and refuses: a clock that does not lead now, or one that
    /// serves no more clients.
    Refuses,
    /// It granted messages, and withdrew them.
    Withdrew,
    /// It granted a service, and nothing of it comes.
    Silent(Service),
    /// It grants, but at an interval the profile does not allow (as a power
    /// of two of seconds), so the grant was given back.
    WrongInterval(i8),
    /// Its Announces come; another clock is followed, or it is not one to
    /// follow.
    Announces {
        /// Whether another clock is followed meanwhile.
        second_choice: bool,
    },
    /// Another address of the table is the same clock, and is used.
    SameClockAs(IpAddr),
    /// The way to it takes over the 10 ms this clock takes; another clock,
    /// or another address of it, is used.
    TooFar,
    /// This clock follows it.
    Followed {
        /// For how many seconds more its Syncs are granted, unless asked
        /// again (they are, at half the time).
        granted_s: Option<u32>,
        /// Its path delay is over the 10 ms this clock takes, so no time is
        /// taken from it.
        too_far: bool,
        /// Seconds since its path delay was last measured, when it no
        /// longer answers Delay_Reqs: its time is taken on the path delay
        /// it had, until that is 128 s old or its Syncs show that the way
        /// or its time changed.
        unmeasured_s: Option<u32>,
    },
}

/// What is asked of a clock (IEEE 1588-2019 16.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Service {
    /// Its Announces.
    Announce,
    /// Its Syncs and Follow_Ups.
    Sync,
    /// Its answers to this clock's Delay_Reqs.
    DelayResp,
}

const SERVICES: [Service; 3] = [Service::Announce, Service::Sync, Service::DelayResp];

impl Service {
    /// The messageType that stands for it in a TLV.
    pub(crate) fn message_type(self) -> u8 {
        match self {
            Service::Announce => ptp::ANNOUNCE,
            Service::Sync => ptp::SYNC,
            Service::DelayResp => ptp::DELAY_RESP,
        }
    }

    pub(crate) fn of(message_type: u8) -> Option<Service> {
        SERVICES
            .into_iter()
            .find(|service| service.message_type() == message_type)
    }

    fn name(self) -> &'static str {
        match self {
            Service::Announce => "Announce",
            Service::Sync => "Sync",
            Service::DelayResp => "Delay_Resp",
        }
    }
}

/// One address of the table, for a host to show
/// ([`crate::ptp_service::PtpService::unicast_status`]). Its text
/// (`Display`) is one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnicastLeader {
    /// The address, as given.
    pub address: UnicastAddress,
    /// The port that answered from it last.
    pub identity: Option<PortIdentity>,
    /// What it is doing for this clock.
    pub state: UnicastState,
    /// Another address messages with this clock's identity came from in the
    /// last minute. They are not heard: time is taken from the addresses
    /// given only. A transparent clock that puts its own address in shows
    /// here, and so does somebody pretending to be this clock.
    pub elsewhere: Option<IpAddr>,
}

const TOO_FAR: &str = "the way to it takes over 10 ms, too long to take its time over";

impl std::fmt::Display for UnicastLeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: ", self.address.0)?;
        match self.state {
            UnicastState::NoAnswer { for_s } => write!(f, "asked, no answer for {for_s} s")?,
            UnicastState::Refuses => f.write_str("refuses; asked again")?,
            UnicastState::Withdrew => f.write_str("withdrew its time; asked again")?,
            UnicastState::Silent(Service::DelayResp) => {
                f.write_str("granted, but Delay_Reqs get no answer")?
            }
            UnicastState::Silent(service) => {
                write!(f, "granted, but no {} comes", service.name())?;
                if service == Service::Sync {
                    f.write_str(" (a firewall on UDP port 319?)")?;
                }
            }
            UnicastState::WrongInterval(log) => write!(
                f,
                "grants an interval of 2^{log} s, which the profile does not allow"
            )?,
            UnicastState::Announces {
                second_choice: true,
            } => f.write_str("answers, second choice")?,
            UnicastState::Announces {
                second_choice: false,
            } => f.write_str("answers, not followed")?,
            UnicastState::SameClockAs(ip) => write!(f, "the same clock as {ip}, which is used")?,
            UnicastState::TooFar => f.write_str(TOO_FAR)?,
            UnicastState::Followed {
                granted_s,
                too_far,
                unmeasured_s,
            } => {
                f.write_str("followed")?;
                if let Some(granted_s) = granted_s {
                    write!(f, ", granted for {granted_s} s more")?;
                }
                if too_far {
                    write!(f, "; {TOO_FAR}")?;
                }
                if let Some(s) = unmeasured_s {
                    write!(
                        f,
                        "; Delay_Reqs get no answer, its path delay is {s} s old and is \
                         used until it is 128 s old (UDP port 319 towards it?)"
                    )?;
                }
            }
        }
        if let Some(ip) = self.elsewhere {
            write!(
                f,
                "; messages in its name come from {ip} and are not heard, as only the \
                 addresses given are"
            )?;
        }
        Ok(())
    }
}

/// A clock that follows by address, for a host to show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnicastStatus {
    /// Each address of the table, in its order.
    pub leaders: [Option<UnicastLeader>; MAX_LEADERS],
    /// Messages from an address not in the table, not heard.
    pub from_strangers: u64,
    /// Messages from an address in the table that it had not granted, or
    /// under another identity than it gave, not heard.
    pub not_granted: u64,
    /// Requests sent.
    pub requests: u64,
    /// Grants taken.
    pub grants: u64,
    /// Refusals.
    pub refusals: u64,
    /// Services that were granted and fell silent.
    pub silences: u64,
}

#[derive(Debug, Clone, Copy)]
struct Grant {
    log: i8,
    until_ns: i64,
    /// Requests sent to renew it.
    renewals: u8,
}

/// One service, as asked of one address.
#[derive(Debug, Clone, Copy, Default)]
struct Contract {
    wanted: bool,
    grant: Option<Grant>,
    /// When it is asked for next; `None` while it is not wanted.
    ask_at: Option<i64>,
    /// A request is out that was not answered. A grant nobody asked for is
    /// not taken.
    open: bool,
    /// Requests in a row without an answer, and since when.
    unanswered: u32,
    unanswered_since: Option<i64>,
    refused: bool,
    withdrawn: bool,
    wrong_interval: Option<i8>,
    /// When something of it last came, or it was first granted.
    heard_ns: i64,
    /// Whether anything came since it was granted afresh.
    came: bool,
    /// Times in a row it was granted and nothing came.
    silent: u32,
    /// Delay_Reqs without an answer, in a row.
    delay_reqs: u32,
    /// Cancels still to send, and when the next goes.
    cancels: u8,
    cancel_at: i64,
}

impl Contract {
    /// The grant is gone, whatever the reason.
    fn drop_grant(&mut self) {
        self.grant = None;
        self.came = false;
        self.delay_reqs = 0;
        self.open = false;
    }

    /// No longer wanted: given back.
    fn give_back(&mut self, now_ns: i64) {
        if self.grant.is_some() || self.open {
            self.cancels = CANCELS;
            self.cancel_at = now_ns;
        }
        self.drop_grant();
    }
}

struct Entry {
    address: UnicastAddress,
    identity: Option<PortIdentity>,
    contracts: [Contract; 3],
    /// sequenceId of the last Signaling message to it, and of the last
    /// Delay_Req: a pool for each type and address (7.3.7).
    signaling_sequence: u16,
    delay_sequence: u16,
    elsewhere: Option<(IpAddr, i64)>,
    /// Of several addresses of one clock, the one in use.
    speaks: bool,
    /// What kept it from being used last: the service (`None` for the way),
    /// how, and when it was last so. It goes once that service comes.
    failure: Option<(Option<Service>, UnicastState, i64)>,
    /// That was under [`FAILED_NS`] ago.
    failed: bool,
    trial: Trial,
}

/// Whether a clock waiting to be followed answers Delay_Reqs, and how soon:
/// tried before the one that gives the time now is left for it.
#[derive(Debug, Clone, Copy, Default)]
struct Trial {
    /// The last Delay_Req: its sequenceId, and when it left.
    sent: Option<(u16, i64)>,
    next_ns: i64,
    long_rounds: u32,
    passed: bool,
}

impl Entry {
    /// Its Announces come: it may speak for its clock.
    fn announces(&self) -> bool {
        self.contracts[0].grant.is_some() && self.contracts[0].came
    }

    /// The service asked of it that it does not give, and how.
    fn fails(&self) -> Option<(Service, UnicastState)> {
        SERVICES.into_iter().find_map(|service| {
            let contract = &self.contracts[service as usize];
            if !contract.wanted {
                return None;
            }
            let state = if contract.withdrawn {
                UnicastState::Withdrew
            } else if contract.refused && contract.grant.is_none() {
                UnicastState::Refuses
            } else if let Some(log) = contract.wrong_interval {
                UnicastState::WrongInterval(log)
            } else if contract.silent > 0 {
                UnicastState::Silent(service)
            } else if contract.unanswered >= UNANSWERED_REQUESTS {
                UnicastState::NoAnswer { for_s: 0 }
            } else {
                return None;
            };
            Some((service, state))
        })
    }

    /// A Delay_Resp came at `now_ns`: what it says of a clock on trial.
    fn tried(&mut self, sequence: u16, now_ns: i64) {
        let Some((_, at)) = self.trial.sent.filter(|sent| sent.0 == sequence) else {
            return;
        };
        self.trial.sent = None;
        let was_too_far = self
            .failure
            .is_some_and(|(_, state, _)| state == UnicastState::TooFar);
        let most_ns = if was_too_far {
            NEARER_ROUND_NS
        } else {
            LONGEST_ROUND_NS
        };
        if now_ns.saturating_sub(at) > most_ns {
            self.trial.long_rounds += 1;
            return;
        }
        self.trial.passed = true;
        if was_too_far {
            self.failure = None;
            self.failed = false;
        }
    }
}

/// What the table's clocks are asked, and which of their messages count:
/// see the module's documentation.
pub(crate) struct Asker {
    own: PortIdentity,
    domain: u8,
    ranges: Option<IntervalRanges>,
    profile: PtpProfile,
    receipt: Option<u8>,
    /// The intervals asked for, by service.
    logs: [i8; 3],
    duration_s: u32,
    entries: Vec<Entry>,
    /// The entry the last Delay_Req went to.
    asking: Option<usize>,
    /// The subnets of the interface's own addresses, for management.
    subnets: Vec<(Ipv4Addr, Ipv4Addr)>,
    /// The clock followed and the entry that spoke for it, as of the last
    /// [`Asker::poll`].
    followed: Option<(PortIdentity, usize)>,
    rng: u64,
    /// Everything was given back ([`Asker::leave`]).
    left: bool,
    counts: UnicastStatus,
}

/// What the follower is doing, for [`Asker::poll`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Followed {
    /// The port followed.
    pub(crate) leader: Option<PortIdentity>,
    /// The port waiting to take over.
    pub(crate) waiting: Option<PortIdentity>,
    /// Whether its time is given.
    pub(crate) locked: bool,
    /// How long ago its path delay was measured, while one is held that
    /// counts.
    pub(crate) delay_age_ns: Option<i64>,
    /// The way to it is too long.
    pub(crate) too_long: bool,
}

/// What [`Asker::poll`] gives.
#[derive(Debug, Default)]
pub(crate) struct Polled {
    /// To send on the general port.
    pub(crate) general: Vec<(UnicastAddress, Vec<u8>)>,
    /// To send on the event port: Delay_Reqs that only try a clock.
    pub(crate) trials: Vec<(UnicastAddress, Vec<u8>)>,
    /// The clock followed is followed by another of its addresses now.
    pub(crate) other_way: bool,
    /// No time can be taken from the clock followed.
    pub(crate) gives_none: bool,
    /// None could be taken from the one waiting to take over.
    pub(crate) waiting_gives_none: bool,
}

/// What came of a Signaling message ([`Asker::signaling`]).
#[derive(Debug, Default)]
pub(crate) struct Answer {
    /// To send back.
    pub(crate) reply: Option<(UnicastAddress, Vec<u8>)>,
    /// The clock that withdrew its time.
    pub(crate) withdrew: Option<PortIdentity>,
}

impl Asker {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        table: &UnicastTable,
        own: PortIdentity,
        domain: u8,
        profile: PtpProfile,
        receipt: Option<u8>,
        logs: [i8; 3],
        duration_s: u32,
        seed: u64,
    ) -> Self {
        let mut asker = Asker {
            own,
            domain,
            ranges: profile.interval_ranges(),
            profile,
            receipt,
            logs,
            duration_s,
            entries: table
                .iter()
                .map(|address| Entry {
                    address,
                    identity: None,
                    contracts: [Contract::default(); 3],
                    signaling_sequence: 0,
                    delay_sequence: 0,
                    elsewhere: None,
                    speaks: false,
                    failure: None,
                    failed: false,
                    trial: Trial::default(),
                })
                .collect(),
            asking: None,
            subnets: Vec::new(),
            followed: None,
            rng: seed,
            left: false,
            counts: UnicastStatus::default(),
        };
        for n in 0..asker.entries.len() {
            // Two starts do not number their messages alike.
            let random = asker.random(1 << 32);
            asker.entries[n].signaling_sequence = random as u16;
            asker.entries[n].delay_sequence = (random >> 16) as u16;
        }
        asker
    }

    /// 0 to just under `n`.
    fn random(&mut self, n: i64) -> i64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.rng;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        ((u128::from(x) * n.max(0) as u128) >> 64) as i64
    }

    /// `ns`, 20 % either way, so that many followers of a clock that comes
    /// back do not ask in step.
    fn jittered(&mut self, ns: i64) -> i64 {
        ns - ns / 5 + self.random(2 * ns / 5 + 1)
    }

    fn entry_at(&self, from: IpAddr) -> Option<usize> {
        self.entries.iter().position(|e| e.address.0 == from)
    }

    /// The entry that speaks for `port`. Of several addresses of one clock
    /// that is the one in use for as long as its Announces come and nothing
    /// asked of it fails, so that two do not take turns; then the first of
    /// which that is so; then, all having failed, one whose Announces come.
    fn entry_for(&self, port: PortIdentity) -> Option<usize> {
        let rank = |e: &Entry| (e.announces() && !e.failed, e.announces(), e.speaks);
        let entries = self.entries.iter().enumerate();
        entries
            .filter(|(_, e)| e.identity == Some(port))
            // The first of the highest.
            .rev()
            .max_by_key(|(_, e)| rank(e))
            .map(|(n, _)| n)
    }

    /// The other entry that is the same clock as `n` and speaks for it.
    fn speaker_instead_of(&self, n: usize) -> Option<usize> {
        let speaker = self.entry_for(self.entries[n].identity?)?;
        (speaker != n && self.entries[speaker].announces()).then_some(speaker)
    }

    /// How long `service`, granted at `log`, may be silent.
    fn silence_ns(&self, service: Service, log: i8) -> i64 {
        match service {
            Service::Announce => follower::receipt_timeout_ns(self.profile, self.receipt, log),
            Service::Sync => follower::sync_timeout_ns(log),
            // Told by the Delay_Reqs that got no answer.
            Service::DelayResp => i64::MAX,
        }
    }

    /// Everything is asked afresh: after a sleep, or on another address.
    pub(crate) fn start_again(&mut self, now_ns: i64) {
        for entry in &mut self.entries {
            entry.failure = None;
            entry.failed = false;
            entry.trial = Trial::default();
            for contract in &mut entry.contracts {
                *contract = Contract {
                    wanted: contract.wanted,
                    ask_at: contract.wanted.then_some(now_ns),
                    ..Contract::default()
                };
            }
        }
    }

    pub(crate) fn set_subnets(&mut self, subnets: Vec<(Ipv4Addr, Ipv4Addr)>) {
        self.subnets = subnets;
    }

    /// Whether a management request from `from` may be answered: from the
    /// table, or from the interface's own subnets. Nobody else gets an
    /// answer, so a forged source beyond the link draws nothing.
    pub(crate) fn may_answer(&self, from: Ipv4Addr) -> bool {
        self.entry_at(IpAddr::V4(from)).is_some() || on_subnets(&self.subnets, from)
    }

    /// The message with `header` from `from`: the interval granted, to be
    /// written into it, when it is one to hear; `None` when it is not.
    /// Unicast messages state no interval of their own (IEEE 1588-2019
    /// Table 42), or the wrong one.
    pub(crate) fn hear(
        &mut self,
        header: &Header,
        from: Option<IpAddr>,
        now_ns: i64,
    ) -> Option<i8> {
        let service = match header.message_type {
            ptp::FOLLOW_UP => Service::Sync,
            other => Service::of(other)?,
        };
        let found = from.and_then(|from| self.entry_at(from));
        let Some(n) = found else {
            self.counts.from_strangers += 1;
            if let (Some(from), Some(entry)) = (
                from,
                self.entries
                    .iter_mut()
                    .find(|e| e.identity == Some(header.source)),
            ) {
                entry.elsewhere = Some((from, now_ns));
            }
            return None;
        };
        let entry = &mut self.entries[n];
        let contract = &mut entry.contracts[service as usize];
        let granted = contract
            .grant
            .filter(|grant| entry.identity == Some(header.source) && now_ns < grant.until_ns);
        let Some(grant) = granted else {
            self.counts.not_granted += 1;
            return None;
        };
        // A Follow_Up alone is no sign that the event port is heard.
        if header.message_type != ptp::FOLLOW_UP {
            contract.heard_ns = now_ns;
            contract.came = true;
            contract.silent = 0;
            contract.delay_reqs = 0;
            if entry
                .failure
                .is_some_and(|(failed, ..)| failed == Some(service))
            {
                entry.failure = None;
                entry.failed = false;
            }
            if service == Service::DelayResp {
                entry.tried(header.sequence_id, now_ns);
            }
        }
        if self.speaker_instead_of(n).is_some() {
            return None;
        }
        Some(grant.log)
    }

    /// Reads a Signaling message from `from`: grants, refusals, cancels and
    /// acknowledgements of the clocks in the table.
    pub(crate) fn signaling(
        &mut self,
        message: &signaling::Signaling<'_>,
        from: Option<IpAddr>,
        now_ns: i64,
    ) -> Answer {
        let mut answer = Answer::default();
        let source = message.header.source;
        let Some(n) = from.and_then(|from| self.entry_at(from)) else {
            self.counts.from_strangers += 1;
            return answer;
        };
        if !signaling::is_for(message.target, self.own) || source.clock == self.own.clock {
            return answer;
        }
        let mut acknowledged = Vec::new();
        for tlv in message.tlvs().take(MAX_TLVS).flatten() {
            match tlv {
                Tlv::Grant {
                    message_type,
                    log_interval,
                    duration_s,
                    ..
                } => {
                    if let Some(service) = Service::of(message_type) {
                        self.granted(n, service, source, log_interval, duration_s, now_ns);
                    }
                }
                Tlv::Cancel {
                    message_type,
                    maintain_grant,
                    ..
                } if self.entries[n].identity == Some(source) => {
                    let withdrawn = Service::of(message_type)
                        .is_some_and(|service| self.withdrawn(n, service, maintain_grant));
                    if withdrawn && message_type != ptp::DELAY_RESP {
                        answer.withdrew = Some(source);
                    }
                    let active = Service::of(message_type).is_some_and(|service| {
                        self.entries[n].contracts[service as usize].grant.is_some()
                    });
                    acknowledged.push(Tlv::AcknowledgeCancel {
                        message_type,
                        // This clock grants nothing to the clocks it
                        // follows (16.1.3.1).
                        maintain_request: false,
                        maintain_grant: maintain_grant && active,
                    });
                }
                Tlv::AcknowledgeCancel {
                    message_type,
                    maintain_request: false,
                    ..
                } if self.entries[n].identity == Some(source) => {
                    if let Some(service) = Service::of(message_type) {
                        self.entries[n].contracts[service as usize].cancels = 0;
                    }
                }
                _ => {}
            }
        }
        if !acknowledged.is_empty() {
            answer.reply = self
                .signal(n, source, &acknowledged)
                .map(|bytes| (self.entries[n].address, bytes));
        }
        answer
    }

    fn granted(
        &mut self,
        n: usize,
        service: Service,
        source: PortIdentity,
        log: i8,
        duration_s: u32,
        now_ns: i64,
    ) {
        if !self.entries[n].contracts[service as usize].open {
            self.counts.not_granted += 1;
            return;
        }
        let allowed = allowed(&self.ranges, service, log);
        let entry = &mut self.entries[n];
        if entry.identity != Some(source) {
            // Another clock at this address: what the last one granted went
            // with it.
            if entry.identity.is_some() {
                for contract in &mut entry.contracts {
                    contract.drop_grant();
                    contract.cancels = 0;
                    contract.came = false;
                    contract.ask_at = contract.wanted.then_some(now_ns);
                }
            }
            entry.identity = Some(source);
        }
        let contract = &mut entry.contracts[service as usize];
        contract.open = false;
        contract.unanswered = 0;
        contract.unanswered_since = None;
        contract.withdrawn = false;
        contract.wrong_interval = None;
        contract.refused = duration_s == 0;
        if duration_s == 0 {
            self.counts.refusals += 1;
            // A renewal refused leaves what is granted until it runs out.
            if contract.grant.is_none() {
                // The wait is set by `poll`, which knows whether another
                // clock is followed.
                contract.ask_at = None;
            }
            return;
        }
        if !allowed {
            contract.wrong_interval = Some(log);
            contract.grant = None;
            contract.cancels = CANCELS;
            contract.cancel_at = now_ns;
            contract.ask_at = None;
            return;
        }
        self.counts.grants += 1;
        contract.cancels = 0;
        if contract.grant.is_none() {
            contract.heard_ns = now_ns;
            contract.came = false;
            contract.delay_reqs = 0;
        }
        let duration_ns = i64::from(duration_s.min(MAX_GRANT_S)) * S;
        contract.grant = Some(Grant {
            log,
            until_ns: now_ns + duration_ns,
            renewals: 0,
        });
        contract.ask_at = Some(now_ns + duration_ns / 2);
    }

    /// The clock at entry `n` cancels: whether something granted is gone.
    fn withdrawn(&mut self, n: usize, service: Service, maintained: bool) -> bool {
        let contract = &mut self.entries[n].contracts[service as usize];
        if maintained || contract.grant.is_none() {
            return false;
        }
        contract.drop_grant();
        contract.withdrawn = true;
        contract.refused = false;
        contract.ask_at = None;
        true
    }

    fn signal(&mut self, n: usize, target: PortIdentity, tlvs: &[Tlv<'_>]) -> Option<Vec<u8>> {
        let entry = &mut self.entries[n];
        entry.signaling_sequence = entry.signaling_sequence.wrapping_add(1);
        let header = Header {
            message_type: ptp::SIGNALING,
            domain: self.domain,
            flags: ptp::FLAG_UNICAST,
            correction: 0,
            source: self.own,
            sequence_id: entry.signaling_sequence,
            log_interval: signaling_interval(),
        };
        signaling::write(&header, target, tlvs)
    }

    /// What is due to be sent, each with its address, and what the follower
    /// is to do. Call every few milliseconds, with what the follower is
    /// doing.
    pub(crate) fn poll(&mut self, now_ns: i64, now: Followed) -> Polled {
        let mut due = Polled::default();
        if self.left {
            return due;
        }
        for n in 0..self.entries.len() {
            self.want(n, now_ns, now);
            self.watch(n, now_ns, now.locked);
            if let Some(bytes) = self.requests(n, now_ns, now.locked) {
                due.general.push((self.entries[n].address, bytes));
            }
            if let Some(bytes) = self.cancels(n, now_ns) {
                due.general.push((self.entries[n].address, bytes));
            }
        }
        self.judge(now_ns, now, &mut due);
        self.speak(now, &mut due);
        if let Some(n) = now.waiting.and_then(|port| self.entry_for(port)) {
            if let Some(bytes) = self.try_out(n, now_ns) {
                due.trials.push((self.entries[n].address, bytes));
            }
        }
        due
    }

    /// Notes which addresses fail, and whether a time can be taken from the
    /// clock followed and the one waiting.
    fn judge(&mut self, now_ns: i64, now: Followed, due: &mut Polled) {
        for entry in &mut self.entries {
            if let Some((service, state)) = entry.fails() {
                entry.failure = Some((Some(service), state, now_ns));
            }
        }
        let followed = now.leader.and_then(|port| self.entry_for(port));
        let waiting = now.waiting.and_then(|port| self.entry_for(port));
        if let Some(n) = followed.filter(|_| now.delay_age_ns.is_some()) {
            let entry = &mut self.entries[n];
            entry.failure = entry
                .failure
                .filter(|(_, state, _)| *state != UnicastState::TooFar);
        }
        let too_far = [
            followed.filter(|_| now.too_long),
            waiting.filter(|&n| self.entries[n].trial.long_rounds >= LONG_ROUNDS),
        ];
        for n in too_far.into_iter().flatten() {
            let entry = &mut self.entries[n];
            entry.failure = Some((None, UnicastState::TooFar, now_ns));
            entry.trial.long_rounds = 0;
        }
        for entry in &mut self.entries {
            entry.failed = entry
                .failure
                .is_some_and(|(.., at)| now_ns.saturating_sub(at) < FAILED_NS);
        }
        // Announce and Sync are the follower's own to miss.
        let no_delay = |n: usize| {
            let entry = &self.entries[n];
            entry.failed
                && entry.failure.is_some_and(|(service, state, at)| {
                    at == now_ns
                        && (service == Some(Service::DelayResp) || state == UnicastState::TooFar)
                })
        };
        due.gives_none = now.delay_age_ns.is_none() && followed.is_some_and(no_delay);
        due.waiting_gives_none = waiting.is_some_and(no_delay);
    }

    /// Settles which address speaks for each clock.
    fn speak(&mut self, now: Followed, due: &mut Polled) {
        let speakers: Vec<bool> = (0..self.entries.len())
            .map(|n| {
                self.entries[n]
                    .identity
                    .is_some_and(|port| self.entry_for(port) == Some(n))
            })
            .collect();
        for (entry, speaks) in self.entries.iter_mut().zip(speakers) {
            entry.speaks = speaks;
        }
        let followed = now
            .leader
            .and_then(|port| Some((port, self.entry_for(port)?)));
        if let (Some((before, from)), Some((port, n))) = (self.followed, followed) {
            due.other_way = before == port && from != n;
            // Another address of the clock is tried before another clock.
            due.gives_none &= !due.other_way;
        }
        self.followed = followed;
    }

    /// Whether the clock waiting to take over is known to answer Delay_Reqs
    /// in time.
    pub(crate) fn passed(&self, port: PortIdentity) -> bool {
        self.entry_for(port)
            .is_some_and(|n| self.entries[n].trial.passed)
    }

    /// The next Delay_Req to the clock waiting to take over, at the interval
    /// it granted, until one is answered in time.
    fn try_out(&mut self, n: usize, now_ns: i64) -> Option<Vec<u8>> {
        let entry = &self.entries[n];
        let grant = entry.contracts[Service::DelayResp as usize].grant?;
        if entry.trial.passed || now_ns < entry.trial.next_ns {
            return None;
        }
        // Not under a second: it is one clock's word for a few seconds.
        let wait = self.jittered(crate::ordinary_clock::log_interval_ns(grant.log).max(S));
        let entry = &mut self.entries[n];
        entry.delay_sequence = entry.delay_sequence.wrapping_add(1);
        entry.contracts[Service::DelayResp as usize].delay_reqs += 1;
        entry.trial.sent = Some((entry.delay_sequence, now_ns));
        entry.trial.next_ns = now_ns + wait;
        let header = Header {
            message_type: ptp::DELAY_REQ,
            domain: self.domain,
            flags: ptp::FLAG_UNICAST,
            correction: 0,
            source: self.own,
            sequence_id: entry.delay_sequence,
            log_interval: 0x7f,
        };
        ptp::write(&header, &ptp::Message::DelayReq { origin_ns: 0 })
    }

    /// Announce is wanted of every clock; Sync and Delay_Resp of the one
    /// followed and the one waiting to take over.
    fn want(&mut self, n: usize, now_ns: i64, now: Followed) {
        let chosen = [now.leader, now.waiting]
            .into_iter()
            .flatten()
            .any(|port| self.entry_for(port) == Some(n));
        for service in SERVICES {
            let wanted = service == Service::Announce || chosen;
            if service == Service::DelayResp && !wanted {
                self.entries[n].trial = Trial::default();
            }
            let contract = &mut self.entries[n].contracts[service as usize];
            if wanted && !contract.wanted {
                contract.wanted = true;
                contract.ask_at = Some(now_ns);
                contract.unanswered = 0;
                contract.unanswered_since = None;
                contract.silent = 0;
            } else if !wanted && contract.wanted {
                contract.give_back(now_ns);
                contract.wanted = false;
                contract.ask_at = None;
                contract.refused = false;
                contract.withdrawn = false;
                contract.wrong_interval = None;
            }
        }
    }

    /// Grants that ran out or fell silent, and the waits after a refusal:
    /// short ones unless a time is given (`following`).
    fn watch(&mut self, n: usize, now_ns: i64, following: bool) {
        let mut fell_silent = false;
        for service in SERVICES {
            let contract = self.entries[n].contracts[service as usize];
            if !contract.wanted {
                continue;
            }
            let Some(grant) = contract.grant else {
                let refused =
                    contract.refused || contract.withdrawn || contract.wrong_interval.is_some();
                if refused && contract.ask_at.is_none() {
                    let wait = self.jittered(if following {
                        REFUSED_NS
                    } else {
                        REFUSED_ALONE_NS
                    });
                    self.entries[n].contracts[service as usize].ask_at = Some(now_ns + wait);
                } else if refused && !following {
                    // The clock followed is gone: a refusing one is asked
                    // again soon, whatever wait it was given.
                    let soon = now_ns + REFUSED_ALONE_NS * 6 / 5;
                    if contract.ask_at.is_some_and(|at| at > soon) {
                        let wait = self.jittered(REFUSED_ALONE_NS);
                        self.entries[n].contracts[service as usize].ask_at = Some(now_ns + wait);
                    }
                }
                continue;
            };
            let quiet = now_ns.saturating_sub(contract.heard_ns)
                > self.silence_ns(service, grant.log)
                || contract.delay_reqs >= UNANSWERED_DELAY_REQS;
            let over = now_ns >= grant.until_ns;
            if !quiet && !over {
                continue;
            }
            // Asked again at once; and, should it be granted and stay
            // silent time after time, after 1, 2, 4, 8 and 16 s.
            let wait = match contract.silent {
                0 => 0,
                times => {
                    let step = (times as usize - 1).min(UNANSWERED_NS.len() - 1);
                    self.jittered(UNANSWERED_NS[step])
                }
            };
            let contract = &mut self.entries[n].contracts[service as usize];
            contract.drop_grant();
            contract.unanswered = 0;
            contract.unanswered_since = None;
            if quiet {
                contract.silent = contract.silent.saturating_add(1);
                contract.ask_at = Some(now_ns + wait);
                self.counts.silences += 1;
                fell_silent |= contract.silent == 1;
            } else {
                contract.ask_at = Some(now_ns);
            }
        }
        if fell_silent {
            // Most often it was started again, and knows of no grant.
            for contract in &mut self.entries[n].contracts {
                if let Some(grant) = contract.grant.as_mut() {
                    grant.renewals = 0;
                    contract.ask_at = Some(now_ns);
                }
            }
        }
    }

    /// The services due to be asked for, in one message.
    fn requests(&mut self, n: usize, now_ns: i64, following: bool) -> Option<Vec<u8>> {
        let mut tlvs = Vec::new();
        // By name to the clock whose Announces come. Otherwise a request that
        // went unanswered once is for whichever clock is at the address now.
        let current = self.entries[n].announces();
        let mut named = true;
        for service in SERVICES {
            let contract = self.entries[n].contracts[service as usize];
            if !contract.ask_at.is_some_and(|at| at <= now_ns) {
                continue;
            }
            tlvs.push(Tlv::Request {
                message_type: service.message_type(),
                log_interval: self.logs[service as usize],
                duration_s: self.duration_s,
            });
            let step = (contract.unanswered as usize).min(UNANSWERED_NS.len() - 1);
            let most = if following {
                i64::MAX
            } else {
                UNANSWERED_ALONE_NS
            };
            let wait = self.jittered(UNANSWERED_NS[step].min(most));
            let contract = &mut self.entries[n].contracts[service as usize];
            contract.open = true;
            contract.cancels = 0;
            contract.ask_at = Some(match contract.grant.as_mut() {
                Some(grant) => {
                    named &= grant.renewals == 0;
                    grant.renewals = grant.renewals.saturating_add(1);
                    // At half the grant, at 3/4 and at 7/8, so that two may
                    // be lost; at its end it is asked for as if new.
                    let left = grant.until_ns - now_ns;
                    match grant.renewals {
                        1 | 2 => now_ns + left / 2,
                        _ => grant.until_ns,
                    }
                    .max(now_ns + S)
                }
                None => {
                    named &= contract.unanswered == 0;
                    contract.unanswered = contract.unanswered.saturating_add(1);
                    contract.unanswered_since.get_or_insert(now_ns);
                    now_ns + wait
                }
            });
        }
        if tlvs.is_empty() {
            return None;
        }
        self.counts.requests += 1;
        let target = self.entries[n]
            .identity
            .filter(|_| named || current)
            .unwrap_or(PortIdentity::ALL);
        self.signal(n, target, &tlvs)
    }

    fn cancels(&mut self, n: usize, now_ns: i64) -> Option<Vec<u8>> {
        let mut tlvs = Vec::new();
        for service in SERVICES {
            let contract = &mut self.entries[n].contracts[service as usize];
            if contract.cancels > 0 && contract.cancel_at <= now_ns {
                contract.cancels -= 1;
                contract.cancel_at = now_ns + CANCEL_GAP_NS;
                tlvs.push(cancel(service));
            }
        }
        if tlvs.is_empty() {
            return None;
        }
        let target = self.entries[n].identity.unwrap_or(PortIdentity::ALL);
        self.signal(n, target, &tlvs)
    }

    /// The last message to each clock that granted something: this clock
    /// goes, and waits for no acknowledgement.
    pub(crate) fn leave(&mut self) -> Vec<(UnicastAddress, Vec<u8>)> {
        self.left = true;
        let mut out = Vec::new();
        for n in 0..self.entries.len() {
            let tlvs: Vec<Tlv<'_>> = SERVICES
                .into_iter()
                .filter(|&service| {
                    let contract = &mut self.entries[n].contracts[service as usize];
                    let had = contract.grant.is_some() || contract.open || contract.cancels > 0;
                    contract.drop_grant();
                    contract.cancels = 0;
                    contract.ask_at = None;
                    had
                })
                .map(cancel)
                .collect();
            let Some(identity) = self.entries[n].identity.filter(|_| !tlvs.is_empty()) else {
                continue;
            };
            if let Some(bytes) = self.signal(n, identity, &tlvs) {
                out.push((self.entries[n].address, bytes));
            }
        }
        out
    }

    /// The interval at which `leader` answers Delay_Reqs, while it has
    /// granted to: without that none is sent (IEEE 1588-2019 16.1.1).
    pub(crate) fn delay_req_log(&self, leader: PortIdentity, now_ns: i64) -> Option<i8> {
        let entry = &self.entries[self.entry_for(leader)?];
        entry.contracts[Service::DelayResp as usize]
            .grant
            .filter(|grant| now_ns < grant.until_ns)
            .map(|grant| grant.log)
    }

    /// Where a Delay_Req to `leader` goes, once sent: noted as waiting for
    /// its answer.
    pub(crate) fn delay_req_goes(&mut self, leader: PortIdentity) -> Option<UnicastAddress> {
        let n = self.entry_for(leader)?;
        let contract = &mut self.entries[n].contracts[Service::DelayResp as usize];
        contract.grant?;
        contract.delay_reqs += 1;
        Some(self.entries[n].address)
    }

    /// Before a Delay_Req to `leader`, `last` being the sequenceId of the
    /// follower's last: the one to go on from, when it was to another
    /// address (7.3.7).
    pub(crate) fn delay_sequence(&mut self, leader: PortIdentity, last: u16) -> Option<u16> {
        let n = self.entry_for(leader)?;
        if self.asking == Some(n) {
            return None;
        }
        if let Some(before) = self.asking.replace(n) {
            self.entries[before].delay_sequence = last;
        }
        Some(self.entries[n].delay_sequence)
    }

    /// When [`Asker::poll`] next has something to send.
    pub(crate) fn next_due_ns(&self) -> Option<i64> {
        self.entries
            .iter()
            .flat_map(|entry| &entry.contracts)
            .flat_map(|c| [c.ask_at, (c.cancels > 0).then_some(c.cancel_at)])
            .flatten()
            .min()
    }

    pub(crate) fn status(&self, now_ns: i64, now: Followed) -> UnicastStatus {
        let mut status = self.counts;
        let entries = self.entries.iter().enumerate();
        for (slot, (n, entry)) in status.leaders.iter_mut().zip(entries) {
            *slot = Some(UnicastLeader {
                address: entry.address,
                identity: entry.identity,
                state: self.state(n, now_ns, now),
                elsewhere: entry
                    .elsewhere
                    .filter(|(_, at)| now_ns.saturating_sub(*at) < ELSEWHERE_NS)
                    .map(|(ip, _)| ip),
            });
        }
        status
    }

    fn state(&self, n: usize, now_ns: i64, now: Followed) -> UnicastState {
        let entry = &self.entries[n];
        let [announce, sync, delay] = &entry.contracts;
        let followed = now
            .leader
            .is_some_and(|leader| self.entry_for(leader) == Some(n));
        // What keeps it from being used comes first.
        for (service, contract) in SERVICES.into_iter().zip([announce, sync, delay]) {
            if !contract.wanted {
                continue;
            }
            // One request on its way is no news.
            if let (true, Some(since)) = (contract.unanswered > 1, contract.unanswered_since) {
                let for_s = (now_ns.saturating_sub(since) / S).clamp(0, i64::from(u32::MAX));
                return UnicastState::NoAnswer {
                    for_s: for_s as u32,
                };
            }
            // While the path delay it had is used, its time is taken.
            if service == Service::DelayResp && followed && now.locked {
                continue;
            }
            if let Some((_, state)) = entry.fails().filter(|(fails, _)| *fails == service) {
                return state;
            }
        }
        let seconds = |ns: i64| (ns / S).clamp(0, i64::from(u32::MAX)) as u32;
        if followed {
            let fails = entry
                .fails()
                .is_some_and(|(service, _)| service == Service::DelayResp);
            return UnicastState::Followed {
                granted_s: sync.grant.map(|grant| seconds(grant.until_ns - now_ns)),
                too_far: now.too_long,
                unmeasured_s: now.delay_age_ns.filter(|_| fails).map(seconds),
            };
        }
        if let Some((.., state, _)) = entry.failure {
            return state;
        }
        if let Some(speaker) = self.speaker_instead_of(n) {
            return UnicastState::SameClockAs(self.entries[speaker].address.0);
        }
        if entry.announces() {
            return UnicastState::Announces {
                second_choice: now.leader.is_some(),
            };
        }
        UnicastState::NoAnswer { for_s: 0 }
    }
}

/// Whether the profile allows `service` at an interval of 2^`log` s.
fn allowed(ranges: &Option<IntervalRanges>, service: Service, log: i8) -> bool {
    let Some(ranges) = ranges else {
        return true;
    };
    match service {
        Service::Announce => ranges.log_announce_interval.contains(&log),
        Service::Sync => ranges.log_sync_interval.contains(&log),
        Service::DelayResp => ranges.log_min_delay_req_interval.contains(&log),
    }
}

/// A cancel by the clock that asked: it neither wants the messages any more
/// nor grants any (both flags 0).
fn cancel(service: Service) -> Tlv<'static> {
    Tlv::Cancel {
        message_type: service.message_type(),
        maintain_request: false,
        maintain_grant: false,
    }
}

fn signaling_interval() -> i8 {
    ptp::management::LOG_INTERVAL_NONE
}

/// Whether `ip` is on one of these subnets (address, netmask); a netmask of
/// 0.0.0.0 says nothing of the link and holds nobody.
pub(crate) fn on_subnets(subnets: &[(Ipv4Addr, Ipv4Addr)], ip: Ipv4Addr) -> bool {
    subnets
        .iter()
        .filter(|(_, mask)| !mask.is_unspecified())
        .any(|&(address, mask)| {
            let mask = u32::from(mask);
            u32::from(address) & mask == u32::from(ip) & mask
        })
}
