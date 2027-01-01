// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! PTP as heard, without taking part: which clocks speak on which
//! domain, which of them leads, whether two share one identity, which
//! version they write, how their time compares with this machine's, and
//! whether their event messages arrive marked for priority (DSCP).
//!
//! Nothing is sent: no Delay_Req, so no path delay is measured, and the
//! offset given is the leader's time against this machine's clock with
//! the path delay still in it (a LAN's is well under a millisecond).
//!
//! The leader named is the one Anyway's own follower would follow: every
//! datagram heard is also given to an [`anyway_stream::follower::Follower`]
//! per domain, which is only listened to (never asked for a Delay_Req).
//! So the doctor applies the same rules as the engine: a clock is
//! followed once qualified (two Announces within four of its intervals),
//! messages of another majorSdoId or from an alternate timeTransmitter are not
//! used, and a better leader waiting takes over at its first Sync.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use anyway_stream::follower::Follower;
use anyway_stream::proto::ptp::{self, Announce, ClockIdentity, Message, PortIdentity, PtpError};
use anyway_stream::ptp_condition::{wrong_date, EthernetHeard, EthernetLook, Reason};

use super::report::{Check, Status};

/// The DSCP AES67 asks PTP event messages to be marked with (EF).
pub(crate) const DSCP_CLOCK: u8 = anyway_stream::net::DSCP_CLOCK;

/// The `flagField` bits of an Announce that matter here
/// (IEEE 1588-2019 Table 37: the second octet).
const FLAG_UTC_OFFSET_VALID: u16 = 0x0004;
const FLAG_PTP_TIMESCALE: u16 = 0x0008;
const FLAG_TIME_TRACEABLE: u16 = 0x0010;

/// The most samples of the leader's time kept per clock.
const MAX_OFFSETS: usize = 64;
/// The most two-step Syncs waiting for their Follow_Up.
const MAX_PENDING: usize = 64;
/// The most clocks kept; more are counted, not kept.
const MAX_CLOCKS: usize = 256;

/// What one clock (one sending port identity's clock) was heard to send.
#[derive(Clone, Debug, Default)]
pub(crate) struct Clock {
    /// The addresses its messages came from (a clock with two ports, on
    /// two network cards, sends from two).
    pub(crate) addresses: BTreeSet<Ipv4Addr>,
    /// The addresses each of its port numbers sent from: one port
    /// identity from two addresses means two devices use this identity.
    pub(crate) ports: BTreeMap<u16, BTreeSet<Ipv4Addr>>,
    /// Its last Announce, and how many.
    pub(crate) announce: Option<(Announce, u16)>,
    pub(crate) announces: u32,
    pub(crate) syncs: u32,
    pub(crate) delay_reqs: u32,
    /// The minorVersionPTP values its messages carry.
    pub(crate) minor_versions: BTreeSet<u8>,
    /// The DSCP of its event messages (Sync, Delay_Req), where readable.
    pub(crate) event_dscp: BTreeSet<u8>,
    /// The leader's time minus this machine's clock (as TAI) at arrival,
    /// in nanoseconds, path delay included.
    pub(crate) offsets_ns: Vec<i64>,
    /// When it last sent an Announce, and when it first did, in this
    /// run's nanoseconds.
    pub(crate) first_announce_ns: Option<i64>,
    pub(crate) last_announce_ns: Option<i64>,
}

/// The port identity the doctor's followers listen as: port number 0,
/// which no PTP port has (IEEE 1588-2019 7.5.2.3), so no message heard is
/// taken for its own.
const OBSERVER: PortIdentity = PortIdentity {
    clock: ClockIdentity([0; 8]),
    port: 0,
};

/// One follower per domain heard, only listened to: the engine's own
/// choice of leader ([`Heard::leader`]).
#[derive(Default)]
pub(crate) struct Selection(BTreeMap<u8, Follower>);

impl std::fmt::Debug for Selection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// Everything heard, by domain and clock.
#[derive(Debug, Default)]
pub(crate) struct Heard {
    pub(crate) clocks: BTreeMap<(u8, ClockIdentity), Clock>,
    /// The follower's view of each domain.
    selection: Selection,
    /// Two-step Syncs by (domain, clock, sequence): arrival as TAI and
    /// their correction.
    pending: Vec<((u8, ClockIdentity, u16), i64, i64)>,
    pub(crate) unreadable: u32,
    /// Messages of PTP version 1, which Dante devices use among themselves.
    pub(crate) version_1: u32,
    /// What came straight over Ethernet, and whether that was looked for.
    pub(crate) ethernet: EthernetHeard,
    pub(crate) ethernet_look: EthernetLook,
    pub(crate) not_kept: u32,
}

impl Heard {
    /// Takes one datagram that came from `from`, arriving when this
    /// machine's clock read `arrival_tai_ns` (TAI) and `run_ns` into the
    /// run, with the DSCP it carried when the system says.
    pub(crate) fn record(
        &mut self,
        from: Ipv4Addr,
        buf: &[u8],
        arrival_tai_ns: i64,
        run_ns: i64,
        dscp: Option<u8>,
    ) {
        let (header, message) = match ptp::parse(buf) {
            Ok(parsed) => parsed,
            Err(PtpError::UnsupportedVersion(1)) => {
                self.version_1 += 1;
                return;
            }
            Err(_) => {
                self.unreadable += 1;
                return;
            }
        };
        let minor = buf[1] >> 4;
        // The follower is given every message, kept or not, at this
        // run's time (only differences matter to it).
        self.selection
            .0
            .entry(header.domain)
            .or_insert_with(|| Follower::new(header.domain, OBSERVER))
            .handle_message(buf, run_ns);
        let key = (header.domain, header.source.clock);
        if !self.clocks.contains_key(&key) && self.clocks.len() >= MAX_CLOCKS {
            self.not_kept += 1;
            return;
        }
        let clock = self.clocks.entry(key).or_default();
        clock.addresses.insert(from);
        if clock.ports.len() < 16 || clock.ports.contains_key(&header.source.port) {
            clock
                .ports
                .entry(header.source.port)
                .or_default()
                .insert(from);
        }
        clock.minor_versions.insert(minor);
        let event = matches!(message, Message::Sync { .. } | Message::DelayReq { .. });
        if let (true, Some(dscp)) = (event, dscp) {
            clock.event_dscp.insert(dscp);
        }
        match message {
            Message::Announce(announce) => {
                clock.announce = Some((announce, header.flags));
                clock.announces += 1;
                clock.first_announce_ns.get_or_insert(run_ns);
                clock.last_announce_ns = Some(run_ns);
            }
            Message::Sync { origin_ns } => {
                clock.syncs += 1;
                if header.two_step() {
                    if self.pending.len() >= MAX_PENDING {
                        self.pending.remove(0);
                    }
                    self.pending.push((
                        (header.domain, header.source.clock, header.sequence_id),
                        arrival_tai_ns,
                        header.correction_ns(),
                    ));
                } else if clock.offsets_ns.len() < MAX_OFFSETS {
                    clock
                        .offsets_ns
                        .push(origin_ns + header.correction_ns() - arrival_tai_ns);
                }
            }
            Message::FollowUp { precise_origin_ns } => {
                let wanted = (header.domain, header.source.clock, header.sequence_id);
                if let Some(at) = self.pending.iter().position(|(k, _, _)| *k == wanted) {
                    let (_, arrival, sync_correction) = self.pending.remove(at);
                    if clock.offsets_ns.len() < MAX_OFFSETS {
                        clock.offsets_ns.push(
                            precise_origin_ns + sync_correction + header.correction_ns() - arrival,
                        );
                    }
                }
            }
            Message::DelayReq { .. } => clock.delay_reqs += 1,
            _ => {}
        }
    }

    /// The clocks on `domain` that sent Announces naming a grandmaster
    /// within reach (stepsRemoved under 255), best first by the
    /// comparison of IEEE 1588-2019 9.3.4 between grandmasters. For the
    /// list only: the leader is [`Heard::leader`], the follower's choice,
    /// which also asks that a leader qualify.
    pub(crate) fn leaders(&self, domain: u8) -> Vec<(ClockIdentity, &Clock, Announce, u16)> {
        let mut out: Vec<_> = self
            .clocks
            .iter()
            .filter(|((d, _), _)| *d == domain)
            .filter_map(|((_, id), clock)| {
                let (announce, flags) = clock.announce?;
                (announce.steps_removed < 255).then_some((*id, clock, announce, flags))
            })
            .collect();
        out.sort_by_key(|(_, _, announce, _)| announce.rank());
        out
    }

    /// Every domain a PTP message was heard on, whoever sent it.
    pub(crate) fn domains(&self) -> BTreeSet<u8> {
        self.selection.0.keys().copied().collect()
    }

    fn domains_with_leaders(&self) -> BTreeSet<u8> {
        self.clocks
            .iter()
            .filter(|(_, c)| c.announce.is_some())
            .map(|((d, _), _)| *d)
            .collect()
    }

    /// The leader on `domain`: the clock Anyway's follower follows after
    /// all that was heard, and its last Announce. `None` when it follows
    /// none: no Announce heard there, or none from a clock that
    /// qualified.
    pub(crate) fn leader(&self, domain: u8) -> Option<(ClockIdentity, Announce)> {
        let status = self.selection.0.get(&domain)?.status();
        Some((status.leader?.clock, status.announce?))
    }
}

impl Heard {
    /// Why nobody leads although something is heard: what a running clock
    /// says of the same (`anyway ptp status`).
    fn beside(&self, domain: u8, seconds: u64) -> Option<Reason> {
        let mut clocks = self.clocks.iter();
        let sends = clocks.find(|((d, _), c)| *d == domain && c.syncs > 2 && c.announces == 0);
        if let Some(((_, clock), _)) = sends {
            return Some(Reason::SyncNoAnnounce {
                clock: *clock,
                seconds: seconds as u32,
            });
        }
        if self.version_1 > 0 {
            Some(Reason::OnlyVersion1)
        } else if self.ethernet.ptp_ns.is_some() {
            Some(Reason::OnlyEthernet)
        } else {
            self.ethernet.gptp_ns.map(|_| Reason::OnlyGptp)
        }
    }
}

fn version_words(minor: &BTreeSet<u8>) -> String {
    let all: Vec<String> = minor.iter().map(|m| format!("2.{m}")).collect();
    format!("PTP {}", all.join(" and "))
}

fn addresses_words(addresses: &BTreeSet<Ipv4Addr>) -> String {
    let all: Vec<String> = addresses.iter().map(|a| a.to_string()).collect();
    all.join(", ")
}

/// The middle of the offsets heard, if any.
pub(crate) fn median(values: &[i64]) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    Some(sorted[sorted.len() / 2])
}

/// A signed time in the unit that reads best.
pub(crate) fn time_words(ns: i64) -> String {
    let sign = if ns < 0 { "-" } else { "+" };
    let abs = ns.unsigned_abs();
    if abs >= 1_000_000_000 {
        format!("{sign}{:.1} s", abs as f64 / 1e9)
    } else if abs >= 1_000_000 {
        format!("{sign}{:.1} ms", abs as f64 / 1e6)
    } else {
        format!("{sign}{:.0} µs", abs as f64 / 1e3)
    }
}

/// Why PTP could not be listened to at all, when it could not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NotHeard {
    /// The system refused the ports (below 1024, without the permission).
    Permission(String),
    /// Another program holds a port and does not share it.
    Held(String),
    /// Another failure.
    Other(String),
}

/// The checks `ptp`, `ptp-identity` and `dscp` from what was heard (or
/// why nothing could be).
pub(crate) fn checks(
    heard: Result<&Heard, &NotHeard>,
    domain: u8,
    seconds: u64,
    dscp_readable: bool,
) -> Vec<Check> {
    let heard = match heard {
        Ok(heard) => heard,
        Err(why) => {
            let (summary, fix) = match why {
                NotHeard::Permission(error) => (
                    format!(
                        "could not listen to PTP: the system refused ports 319 and 320 ({error})"
                    ),
                    Some(if cfg!(target_os = "linux") {
                        "see the `permissions` check (setcap)".to_string()
                    } else {
                        "see the `permissions` check".to_string()
                    }),
                ),
                NotHeard::Held(error) => (
                    format!(
                        "could not listen to PTP: another program holds port 319 or 320 and does \
                         not share it ({error})"
                    ),
                    Some(
                        "another PTP program runs on this machine (ptp4l or a vendor's \
                         service): only one should take part in PTP; if you mean to run \
                         Anyway's PTP here, stop the other, or else follow its time"
                            .to_string(),
                    ),
                ),
                NotHeard::Other(error) => (format!("could not listen to PTP ({error})"), None),
            };
            let mut check = Check::new("ptp", Status::Skip, summary);
            check.fix = fix;
            return vec![
                check,
                Check::new(
                    "ptp-identity",
                    Status::Skip,
                    "not checked: PTP could not be heard",
                ),
                Check::new(
                    "dscp",
                    Status::Skip,
                    "not checked from PTP: PTP could not be heard",
                ),
            ];
        }
    };
    vec![
        leader_check(heard, domain, seconds),
        identity_check(heard, seconds),
        dscp_check(heard, domain, dscp_readable),
    ]
}

fn clock_line(id: ClockIdentity, clock: &Clock) -> String {
    let mut line = format!("{id} from {}", addresses_words(&clock.addresses));
    match clock.announce {
        Some((a, _)) => {
            let _ = std::fmt::Write::write_fmt(
                &mut line,
                format_args!(
                    ": announces grandmaster {} (priority1 {}, class {}, accuracy 0x{:02X}, \
                     variance 0x{:04X}, priority2 {}, {} step(s) away)",
                    a.grandmaster,
                    a.priority1,
                    a.clock_class,
                    a.clock_accuracy,
                    a.variance,
                    a.priority2,
                    a.steps_removed
                ),
            );
        }
        None if clock.delay_reqs > 0 => line.push_str(": follows (sends Delay_Req)"),
        None => line.push_str(": no Announce heard"),
    }
    line.push_str(&format!(", {}", version_words(&clock.minor_versions)));
    line
}

fn leader_check(heard: &Heard, domain: u8, seconds: u64) -> Check {
    let others: Vec<u8> = heard
        .domains_with_leaders()
        .into_iter()
        .filter(|d| *d != domain)
        .collect();
    let leaders = heard.leaders(domain);
    let mut details: Vec<String> = Vec::new();
    for ((d, id), clock) in &heard.clocks {
        details.push(format!("domain {d}: {}", clock_line(*id, clock)));
    }
    let leader = heard
        .leader(domain)
        .and_then(|(id, announce)| Some((id, heard.clocks.get(&(domain, id))?, announce)));
    let Some((leader_id, leader, announce)) = leader else {
        if !leaders.is_empty() {
            return Check::new(
                "ptp",
                Status::Warn,
                format!(
                    "domain {domain}: {} clock(s) announced, but none as a follower takes a \
                     leader in {seconds} s",
                    leaders.len()
                ),
            )
            .details(details)
            .fix(
                "a follower takes a leader once two of its Announces arrive within four of its \
                 announce intervals, and not from an alternate timeTransmitter or another majorSdoId: \
                 listen longer (--seconds), or check that the leader announces steadily",
            );
        }
        if others.is_empty() {
            if let Some(reason) = heard.beside(domain, seconds) {
                return Check::new("ptp", Status::Warn, reason.sentence())
                    .details(details)
                    .fix(reason.next_step());
            }
            if heard.ethernet_look == EthernetLook::NotPermitted {
                let reason = Reason::EthernetNotLooked;
                details.push(format!("{} {}", reason.sentence(), reason.next_step()));
            }
            return Check::new(
                "ptp",
                Status::Warn,
                format!("no PTP leader heard on any domain in {seconds} s"),
            )
            .details(details)
            .fix(
                "nothing is serving time here: turn on PTP (AES67 mode) on a device, or let \
                 Anyway serve (it does on a wired link when no better clock is heard); check \
                 that this interface is on the audio network and the firewall lets in UDP 319 \
                 and 320",
            );
        }
        let list: Vec<String> = others.iter().map(|d| d.to_string()).collect();
        return Check::new(
            "ptp",
            Status::Fail,
            format!(
                "no PTP leader on domain {domain}, but leaders on domain {}",
                list.join(", ")
            ),
        )
        .details(details)
        .fix(format!(
            "use the devices' domain: pass --domain {} (or set the devices to domain {domain})",
            others[0]
        ));
    };
    let mut summary = format!(
        "domain {domain}: {} leads (priority1 {}, class {}), {}, from {}",
        announce.grandmaster,
        announce.priority1,
        announce.clock_class,
        version_words(&leader.minor_versions),
        addresses_words(&leader.addresses)
    );
    if announce.grandmaster != leader_id {
        summary.push_str(&format!(", passed on by {leader_id}"));
    }
    let followers = heard
        .clocks
        .iter()
        .filter(|((d, _), c)| *d == domain && c.delay_reqs > 0)
        .count();
    if followers > 0 {
        summary.push_str(&format!("; {followers} follower(s) heard"));
    }
    // Two clocks each announcing itself as grandmaster through the whole
    // listen: they do not hear each other, or one ignores the other.
    let selfish: Vec<&(ClockIdentity, &Clock, Announce, u16)> = leaders
        .iter()
        .filter(|(id, c, a, _)| a.grandmaster == *id && a.steps_removed == 0 && c.announces >= 2)
        .collect();
    let mut status = Status::Ok;
    let mut fix = None;
    if selfish.len() >= 2 {
        status = Status::Warn;
        let names: Vec<String> = selfish.iter().map(|(id, ..)| id.to_string()).collect();
        summary = format!(
            "domain {domain}: {} clocks all act as grandmaster ({}); {} should lead",
            selfish.len(),
            names.join(", "),
            announce.grandmaster
        );
        fix = Some(
            "leaders that keep announcing do not hear each other (another VLAN, a firewall, a \
             switch that drops PTP) or ignore each other (PTP version or profile); see \
             TROUBLESHOOTING.md, \"PTP does not lock\""
                .to_string(),
        );
    }
    if !others.is_empty() {
        let list: Vec<String> = others.iter().map(|d| d.to_string()).collect();
        details.push(format!("leaders also on domain {}", list.join(", ")));
    }
    let mut check = Check::new("ptp", status, summary).details(details);
    check.fix = fix;
    check
}

/// What to say of a TAI − UTC the leader states as valid, when it is not
/// this machine's. A machine with no source of its own (macOS, Windows, or
/// Linux with no time service and no leap second list) compares with the
/// figure since 2017, and says so.
fn wrong_utc_offset(said: i16, here: anyway_stream::net::TaiOffset) -> Option<String> {
    (said != here.seconds).then(|| {
        let known = if here.known {
            format!("this machine's leap second data say {} s", here.seconds)
        } else {
            format!(
                "it has been {} s since 2017, as far as this version knows (this machine has \
                 no leap second data)",
                here.seconds
            )
        };
        format!("the leader states TAI − UTC as {said} s, marked valid; {known}")
    })
}

fn identity_check(heard: &Heard, seconds: u64) -> Check {
    let mut shared: Vec<String> = Vec::new();
    let mut multi_port: Vec<String> = Vec::new();
    for ((d, id), c) in &heard.clocks {
        let before = shared.len();
        for (port, addresses) in &c.ports {
            if addresses.len() > 1 {
                shared.push(format!(
                    "{id} port {port} on domain {d} from {}",
                    addresses_words(addresses)
                ));
            }
        }
        if shared.len() == before && c.addresses.len() > 1 {
            multi_port.push(format!(
                "{id} on domain {d}: {} ports from {} (one clock with several ports)",
                c.ports.len(),
                addresses_words(&c.addresses)
            ));
        }
    }
    let count = heard.clocks.len();
    if shared.is_empty() {
        return Check::new(
            "ptp-identity",
            Status::Ok,
            if count == 0 {
                format!("no PTP clock heard in {seconds} s, so none shares an identity")
            } else {
                format!("{count} PTP clock(s) heard, each port identity from one address")
            },
        )
        .details(multi_port);
    }
    Check::new(
        "ptp-identity",
        Status::Fail,
        format!(
            "{} PTP port identit(ies) sent from more than one address",
            shared.len()
        ),
    )
    .details(shared)
    .fix(
        "two machines use one clock identity (a cloned system or card image, or the same \
         --clock-id): give each its own; PTP cannot tell them apart",
    )
}

fn dscp_check(heard: &Heard, domain: u8, dscp_readable: bool) -> Check {
    if !dscp_readable {
        return Check::new(
            "dscp",
            Status::Skip,
            "not checked: this system does not give a received packet's DSCP to programs",
        );
    }
    let Some((id, _)) = heard.leader(domain) else {
        return Check::new(
            "dscp",
            Status::Skip,
            format!("not checked from PTP: no leader heard on domain {domain}"),
        );
    };
    let clock = &heard.clocks[&(domain, id)];
    let seen: Vec<String> = clock.event_dscp.iter().map(|d| d.to_string()).collect();
    if clock.event_dscp.is_empty() {
        return Check::new(
            "dscp",
            Status::Skip,
            format!("not checked from PTP: no Sync from {id} was heard"),
        );
    }
    if clock.event_dscp.iter().all(|d| *d == DSCP_CLOCK) {
        return Check::new(
            "dscp",
            Status::Ok,
            format!(
                "the leader's Syncs arrive marked DSCP {DSCP_CLOCK} (EF): its marks survive the \
                 path to here"
            ),
        );
    }
    if !clock.event_dscp.contains(&0) {
        return Check::new(
            "dscp",
            Status::Ok,
            format!(
                "the leader's Syncs arrive marked DSCP {}, which differs from AES67's \
                 {DSCP_CLOCK} (EF) but is marked: a switch that trusts DSCP prioritises it",
                seen.join(", ")
            ),
        );
    }
    Check::new(
        "dscp",
        Status::Warn,
        format!(
            "the leader's Syncs arrive marked DSCP {} where AES67 asks for {DSCP_CLOCK} (EF)",
            seen.join(", ")
        ),
    )
    .detail(
        "either the leader does not mark them or a switch on the way rewrites the mark; this \
         machine cannot tell which",
    )
    .fix(
        "if the leader marks EF, set the switch to trust DSCP (its QoS or AES67 profile); a \
         switch that does not prioritise PTP adds jitter under load",
    )
}

/// The `time` check's part from PTP: the leader's time against this
/// machine's clock, its UTC offset, and whether the two can be compared.
pub(crate) fn time_lines(
    heard: Option<&Heard>,
    domain: u8,
    system_synchronised: Option<bool>,
) -> (Status, Vec<String>, Option<String>) {
    let Some(heard) = heard else {
        return (Status::Ok, Vec::new(), None);
    };
    let Some((id, announce)) = heard.leader(domain) else {
        return (Status::Ok, Vec::new(), None);
    };
    let clock = &heard.clocks[&(domain, id)];
    let flags = clock.announce.map(|(_, f)| f).unwrap_or(0);
    let mut lines = Vec::new();
    let mut status = Status::Ok;
    let mut fix = None;
    let here = anyway_stream::net::tai_offset();
    let said = (flags & FLAG_UTC_OFFSET_VALID != 0).then_some(announce.utc_offset);
    if let Some(line) = said.and_then(|said| wrong_utc_offset(said, here)) {
        status = Status::Warn;
        lines.push(line);
        fix = Some("correct the grandmaster's UTC offset (or its time source)".to_string());
    }
    let Some(offset) = median(&clock.offsets_ns) else {
        lines.push("no Sync from the leader was heard, so its time was not compared".into());
        return (status, lines, fix);
    };
    let timescale = if flags & FLAG_PTP_TIMESCALE != 0 {
        "PTP timescale"
    } else {
        "arbitrary timescale"
    };
    let traceable = flags & FLAG_TIME_TRACEABLE != 0;
    lines.push(format!(
        "the leader's time is {} from this machine's clock read as TAI ({} samples, path delay \
         not removed; {timescale}{})",
        time_words(offset),
        clock.offsets_ns.len(),
        if traceable {
            ", says it is traceable"
        } else {
            ""
        }
    ));
    let by_ns = (system_synchronised == Some(true)).then_some(offset);
    let theirs = super::tai_now_ns().saturating_add(offset);
    let date = wrong_date(theirs, by_ns, traceable);
    let date = date.filter(|reason| !matches!(reason, Reason::LeaderOff { .. }));
    lines.extend(date.as_ref().map(Reason::sentence));
    if traceable
        && flags & FLAG_PTP_TIMESCALE != 0
        && system_synchronised == Some(true)
        && offset.unsigned_abs() > 1_000_000_000
    {
        status = Status::Warn;
        lines.push(
            "both say they keep true time, yet they are more than a second apart: one of them \
             is wrong"
                .into(),
        );
        fix = Some(date.map_or_else(
            || {
                "check the grandmaster's time source, and this machine's time service; audio does \
                 not need the two to agree, but recordings' timestamps and ST 2059 alignment do"
                    .into()
            },
            |reason| reason.next_step(),
        ));
    }
    (status, lines, fix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream::proto::ptp::{Header, PortIdentity, ANNOUNCE, FLAG_TWO_STEP};

    fn id(last: u8) -> ClockIdentity {
        ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, last])
    }

    fn header(domain: u8, clock: ClockIdentity, seq: u16, flags: u16) -> Header {
        Header {
            message_type: ANNOUNCE,
            domain,
            flags,
            correction: 0,
            source: PortIdentity { clock, port: 1 },
            sequence_id: seq,
            log_interval: 1,
        }
    }

    fn announce(gm: ClockIdentity, priority1: u8) -> Message {
        Message::Announce(Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1,
            clock_class: 248,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 128,
            grandmaster: gm,
            steps_removed: 0,
            time_source: 0xa0,
        })
    }

    /// A message as bytes, with `minor` as its minorVersionPTP.
    fn bytes(header: Header, message: Message, minor: u8) -> Vec<u8> {
        let mut out = ptp::write(&header, &message).unwrap();
        out[1] = (minor << 4) | 2;
        out
    }

    fn from(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(192, 0, 2, last)
    }

    /// The Announce `message` under `header` twice, a second apart, with
    /// sequenceIds 1000 apart: enough for a follower to take its sender
    /// (two Announces within four of its intervals).
    fn twice(heard: &mut Heard, from: Ipv4Addr, header: Header, message: Message, minor: u8) {
        for k in 0..2u16 {
            let mut header = header;
            header.sequence_id = header.sequence_id.wrapping_add(1000 * k);
            let run_ns = i64::from(k) * 1_000_000_000;
            heard.record(from, &bytes(header, message, minor), 0, run_ns, None);
        }
    }

    /// Something is heard and nobody leads: said as a running clock says it.
    #[test]
    fn what_cannot_be_followed_is_named_as_a_running_clock_names_it() {
        let checked = |heard: &Heard| {
            let check = leader_check(heard, 0, 12);
            assert_eq!(check.status, Status::Warn);
            (check.summary, check.fix.unwrap(), check.details)
        };
        let said = |reason: Reason| (reason.sentence(), reason.next_step());
        let mut heard = Heard::default();
        // PTP version 1: the first two octets are 0 and 1.
        let old = [&[0u8, 1, 0, 1][..], &[0; 120]].concat();
        heard.record(from(1), &old, 0, 0, None);
        assert_eq!((heard.version_1, heard.unreadable), (1, 0));
        let (summary, fix, _) = checked(&heard);
        assert_eq!((summary, fix), said(Reason::OnlyVersion1));
        heard.version_1 = 0;
        heard.ethernet.gptp_ns = Some(1);
        let (summary, fix, _) = checked(&heard);
        assert_eq!((summary, fix), said(Reason::OnlyGptp));
        heard.ethernet.ptp_ns = Some(1);
        assert_eq!(checked(&heard).0, Reason::OnlyEthernet.sentence());
        // Not looked for: known to be not known.
        heard.ethernet = EthernetHeard::default();
        heard.ethernet_look = EthernetLook::NotPermitted;
        let (summary, _, details) = checked(&heard);
        assert!(summary.contains("no PTP leader heard"));
        assert!(details[0].starts_with(&Reason::EthernetNotLooked.sentence()));
        // Syncs of a clock that never announces.
        for k in 0..5u16 {
            let mut sync = header(0, id(1), k, 0);
            sync.message_type = ptp::SYNC;
            let sync = bytes(sync, Message::Sync { origin_ns: 0 }, 0);
            heard.record(from(1), &sync, 0, i64::from(k) * 125_000_000, None);
        }
        let reason = Reason::SyncNoAnnounce {
            clock: id(1),
            seconds: 12,
        };
        assert_eq!(checked(&heard).0, reason.sentence());
    }

    #[test]
    fn the_leader_is_the_one_the_follower_would_follow() {
        // The drift D12 of the one-base audit: the doctor ranked every
        // Announce heard, where the follower takes only a qualified one,
        // of majorSdoId 0, not from an alternate timeTransmitter.
        let mut heard = Heard::default();
        twice(
            &mut heard,
            from(1),
            header(0, id(1), 1, 0),
            announce(id(1), 249),
            1,
        );
        // Better, but heard once: not qualified.
        heard.record(
            from(2),
            &bytes(header(0, id(2), 1, 0), announce(id(2), 100), 1),
            0,
            0,
            None,
        );
        // Better, twice, but of majorSdoId 1.
        for k in 0..2u16 {
            let mut other_sdo = bytes(header(0, id(3), 1 + k, 0), announce(id(3), 100), 1);
            other_sdo[0] |= 0x10;
            heard.record(from(3), &other_sdo, 0, i64::from(k) * 1_000_000_000, None);
        }
        // Better, twice, but an alternate timeTransmitter.
        twice(
            &mut heard,
            from(4),
            header(0, id(4), 1, 0x0100),
            announce(id(4), 100),
            1,
        );
        assert_eq!(heard.leader(0).map(|(id, _)| id), Some(id(1)));
        // The list still ranks every Announce heard.
        assert_eq!(heard.leaders(0)[0].2.priority1, 100);
        // Each announced twice as grandmaster: the warning names the one
        // the follower takes.
        let checks = checks(Ok(&heard), 0, 5, true);
        assert!(
            checks[0]
                .summary
                .contains(&format!("{} should lead", id(1))),
            "{:?}",
            checks[0]
        );
        // Once the better one qualifies, it leads.
        heard.record(
            from(2),
            &bytes(header(0, id(2), 2, 0), announce(id(2), 100), 1),
            0,
            1_000_000_000,
            None,
        );
        assert_eq!(heard.leader(0).map(|(id, _)| id), Some(id(2)));
    }

    #[test]
    fn announces_none_qualified_is_a_warning() {
        let mut heard = Heard::default();
        heard.record(
            from(1),
            &bytes(header(0, id(1), 1, 0), announce(id(1), 249), 1),
            0,
            0,
            None,
        );
        assert_eq!(heard.leader(0), None);
        let checks = checks(Ok(&heard), 0, 5, true);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(
            checks[0]
                .summary
                .contains("none as a follower takes a leader"),
            "{:?}",
            checks[0]
        );
    }

    #[test]
    fn the_best_announce_leads_and_versions_are_named() {
        let mut heard = Heard::default();
        heard.record(
            from(1),
            &bytes(header(0, id(1), 1, 0), announce(id(1), 249), 1),
            0,
            0,
            None,
        );
        twice(
            &mut heard,
            from(2),
            header(0, id(2), 1, 0),
            announce(id(2), 128),
            0,
        );
        let (leader, _) = heard.leader(0).unwrap();
        assert_eq!(leader, id(2));
        let checks = checks(Ok(&heard), 0, 5, true);
        assert_eq!(checks[0].id, "ptp");
        assert_eq!(checks[0].status, Status::Ok);
        assert!(checks[0]
            .summary
            .contains(&format!("{} leads (priority1 128", id(2))));
        assert!(checks[0].summary.contains("PTP 2.0"));
        assert!(checks[0].details.iter().any(|l| l.contains("PTP 2.1")));
    }

    #[test]
    fn two_leaders_announcing_throughout_is_a_warning() {
        let mut heard = Heard::default();
        for seq in 0..2 {
            heard.record(
                from(1),
                &bytes(header(0, id(1), seq, 0), announce(id(1), 249), 1),
                0,
                0,
                None,
            );
            heard.record(
                from(2),
                &bytes(header(0, id(2), seq, 0), announce(id(2), 250), 1),
                0,
                0,
                None,
            );
        }
        let checks = checks(Ok(&heard), 0, 5, true);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(checks[0]
            .summary
            .contains("2 clocks all act as grandmaster"));
    }

    #[test]
    fn leaders_only_on_another_domain_fail_and_name_it() {
        let mut heard = Heard::default();
        twice(
            &mut heard,
            from(1),
            header(1, id(1), 1, 0),
            announce(id(1), 249),
            1,
        );
        let checks = checks(Ok(&heard), 0, 5, true);
        assert_eq!(checks[0].status, Status::Fail);
        assert!(checks[0].summary.contains("leaders on domain 1"));
        assert!(checks[0].fix.as_deref().unwrap().contains("--domain 1"));
    }

    #[test]
    fn nothing_heard_is_a_warning() {
        let heard = Heard::default();
        let checks = checks(Ok(&heard), 0, 5, true);
        assert_eq!(checks[0].status, Status::Warn);
        assert_eq!(checks[1].status, Status::Ok);
        assert_eq!(checks[2].status, Status::Skip);
    }

    #[test]
    fn one_identity_from_two_addresses_fails() {
        let mut heard = Heard::default();
        let req = Message::DelayReq { origin_ns: 0 };
        let mut h = header(0, id(7), 1, 0);
        h.message_type = ptp::DELAY_REQ;
        heard.record(from(5), &bytes(h, req, 1), 0, 0, None);
        heard.record(from(6), &bytes(h, req, 1), 0, 0, None);
        let checks = checks(Ok(&heard), 0, 5, true);
        assert_eq!(checks[1].id, "ptp-identity");
        assert_eq!(checks[1].status, Status::Fail);
        assert!(checks[1].details[0].contains("port 1 on domain 0 from 192.0.2.5, 192.0.2.6"));
    }

    #[test]
    fn one_clock_with_two_ports_on_two_addresses_is_fine() {
        let mut heard = Heard::default();
        let req = Message::DelayReq { origin_ns: 0 };
        let mut one = header(0, id(7), 1, 0);
        one.message_type = ptp::DELAY_REQ;
        let mut two = one;
        two.source.port = 2;
        heard.record(from(5), &bytes(one, req, 1), 0, 0, None);
        heard.record(from(6), &bytes(two, req, 1), 0, 0, None);
        let checks = checks(Ok(&heard), 0, 5, true);
        assert_eq!(checks[1].status, Status::Ok, "{:?}", checks[1]);
        assert!(checks[1].details[0].contains("2 ports"));
    }

    #[test]
    fn the_leaders_marks_are_read() {
        let mut heard = Heard::default();
        twice(
            &mut heard,
            from(1),
            header(0, id(1), 1, 0),
            announce(id(1), 249),
            1,
        );
        let mut sync = header(0, id(1), 2, 0);
        sync.message_type = ptp::SYNC;
        let msg = Message::Sync { origin_ns: 1_000 };
        heard.record(from(1), &bytes(sync, msg, 1), 0, 0, Some(46));
        assert_eq!(checks(Ok(&heard), 0, 5, true)[2].status, Status::Ok);
        heard.record(from(1), &bytes(sync, msg, 1), 0, 0, Some(0));
        let dscp = &checks(Ok(&heard), 0, 5, true)[2];
        assert_eq!(dscp.status, Status::Warn);
        assert!(dscp.summary.contains("DSCP 0, 46"));
        assert_eq!(checks(Ok(&heard), 0, 5, false)[2].status, Status::Skip);
    }

    #[test]
    fn another_mark_than_ef_is_not_a_warning() {
        let mut heard = Heard::default();
        twice(
            &mut heard,
            from(1),
            header(0, id(1), 1, 0),
            announce(id(1), 249),
            1,
        );
        let mut sync = header(0, id(1), 2, 0);
        sync.message_type = ptp::SYNC;
        heard.record(
            from(1),
            &bytes(sync, Message::Sync { origin_ns: 1 }, 1),
            0,
            0,
            Some(48),
        );
        let dscp = &checks(Ok(&heard), 0, 5, true)[2];
        assert_eq!(dscp.status, Status::Ok);
        assert!(dscp.summary.contains("differs from AES67's 46"));
    }

    #[test]
    fn the_leaders_time_is_compared_one_step_and_two_step() {
        let mut heard = Heard::default();
        let flags = FLAG_PTP_TIMESCALE | FLAG_UTC_OFFSET_VALID;
        twice(
            &mut heard,
            from(1),
            header(0, id(1), 1, flags),
            announce(id(1), 249),
            1,
        );
        // One-step: origin 10 s, arrival 9.999 s: the leader is 1 ms ahead.
        let mut sync = header(0, id(1), 2, 0);
        sync.message_type = ptp::SYNC;
        heard.record(
            from(1),
            &bytes(
                sync,
                Message::Sync {
                    origin_ns: 10_000_000_000,
                },
                1,
            ),
            9_999_000_000,
            0,
            None,
        );
        // Two-step: arrival 20 s, precise origin 20.001 s.
        let mut two = header(0, id(1), 3, FLAG_TWO_STEP);
        two.message_type = ptp::SYNC;
        heard.record(
            from(1),
            &bytes(two, Message::Sync { origin_ns: 0 }, 1),
            20_000_000_000,
            0,
            None,
        );
        let mut fu = header(0, id(1), 3, 0);
        fu.message_type = ptp::FOLLOW_UP;
        heard.record(
            from(1),
            &bytes(
                fu,
                Message::FollowUp {
                    precise_origin_ns: 20_001_000_000,
                },
                1,
            ),
            20_000_500_000,
            0,
            None,
        );
        let clock = &heard.clocks[&(0, id(1))];
        assert_eq!(clock.offsets_ns, vec![1_000_000, 1_000_000]);
        let (status, lines, _) = time_lines(Some(&heard), 0, Some(true));
        assert_eq!(status, Status::Ok);
        assert!(lines[0].contains("+1.0 ms"), "{lines:?}");
    }

    #[test]
    fn a_traceable_leader_a_second_off_a_synchronised_clock_warns() {
        let mut heard = Heard::default();
        let flags = FLAG_PTP_TIMESCALE | FLAG_TIME_TRACEABLE;
        twice(
            &mut heard,
            from(1),
            header(0, id(1), 1, flags),
            announce(id(1), 128),
            1,
        );
        let mut sync = header(0, id(1), 2, 0);
        sync.message_type = ptp::SYNC;
        heard.record(
            from(1),
            &bytes(
                sync,
                Message::Sync {
                    origin_ns: 5_000_000_000,
                },
                1,
            ),
            1_000_000_000,
            0,
            None,
        );
        assert_eq!(time_lines(Some(&heard), 0, Some(true)).0, Status::Warn);
        assert_eq!(time_lines(Some(&heard), 0, Some(false)).0, Status::Ok);
    }

    #[test]
    fn a_wrong_utc_offset_marked_valid_warns() {
        let mut heard = Heard::default();
        let Message::Announce(mut a) = announce(id(1), 128) else {
            unreachable!()
        };
        a.utc_offset = 0;
        twice(
            &mut heard,
            from(1),
            header(0, id(1), 1, FLAG_UTC_OFFSET_VALID),
            Message::Announce(a),
            1,
        );
        let (status, lines, _) = time_lines(Some(&heard), 0, None);
        assert_eq!(status, Status::Warn);
        assert!(lines[0].contains("TAI − UTC as 0 s"));
    }

    /// On every system, not only one that knows TAI − UTC (this failed on
    /// Windows, where nothing says it, and the leader went unquestioned).
    #[test]
    fn a_wrong_utc_offset_is_said_with_or_without_leap_second_data() {
        let here = |known| anyway_stream::net::TaiOffset { seconds: 37, known };
        for known in [true, false] {
            assert_eq!(wrong_utc_offset(37, here(known)), None);
            let line = wrong_utc_offset(0, here(known)).expect("said");
            assert_eq!(line.contains("has no leap second data"), !known, "{line}");
        }
    }

    #[test]
    fn not_heard_says_why() {
        let why = NotHeard::Held("address in use".into());
        let checks = checks(Err(&why), 0, 5, true);
        assert_eq!(checks[0].status, Status::Skip);
        assert!(checks[0].summary.contains("holds port 319 or 320"));
        assert!(checks.iter().all(|c| c.status == Status::Skip));
    }

    #[test]
    fn garbage_is_counted_not_kept() {
        let mut heard = Heard::default();
        heard.record(from(1), &[0u8; 10], 0, 0, None);
        assert_eq!(heard.unreadable, 1);
        assert!(heard.clocks.is_empty());
    }

    #[test]
    fn times_read_in_their_unit() {
        assert_eq!(time_words(1_500), "+2 µs");
        assert_eq!(time_words(-2_500_000), "-2.5 ms");
        assert_eq!(time_words(3_000_000_000), "+3.0 s");
    }
}
