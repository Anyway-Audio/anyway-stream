// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! PTP as a capture shows it: each domain's leader, its clock quality,
//! its message rates, changes of leader, steps of its time, and the
//! capture clock's offset from it.
//!
//! The capture point stands where a follower would. A Sync seen at
//! capture time `t2` with origin time `t1` gives `t2 − t1`: the capture
//! clock's offset from the leader's time plus the delay from the leader.
//! A Delay_Req seen at `t3` whose Delay_Resp gives `t4` gives `t4 − t3`:
//! the delay to the leader less that offset (IEEE 1588-2019 clause 11.3).
//! The smallest of each, over the capture, are the packets least delayed;
//! half their sum is the path delay from the capture point to the leader,
//! half their difference the capture clock's offset.

use alloc::collections::{BTreeMap, VecDeque};
#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::net::IpAddr;

use anyway_stream_proto::ptp::{self, quality, Announce, ClockIdentity, Message, PortIdentity};
use serde::{Deserialize, Serialize};

use crate::frame::Datagram;
use crate::stats::{Acc, Counted, Spread, Tally};
use crate::verdict::{Level, Verdict};

/// A leader's time is said to have stepped when its offset from the
/// capture clock moves this far from one Sync to the next: Anyway
/// Stream's own bound between slewing and stepping (1 ms).
pub const STEP_NS: i64 = 1_000_000;
/// The window message rates are compared over, and the ratio of the
/// measured Sync rate to the stated one beyond which it is excess
/// traffic: Anyway Route's `ptp_excess_traffic` alert.
pub const RATE_WINDOW_NS: i64 = 10_000_000_000;
/// See [`RATE_WINDOW_NS`].
pub const EXCESS_RATIO: f64 = 1.5;
/// Changes of leader within this span that make thrashing: Anyway
/// Route's `leader_thrashing` alert (3 in 10 minutes).
pub const THRASHING_SPAN_NS: i64 = 600_000_000_000;
/// See [`THRASHING_SPAN_NS`].
pub const THRASHING_CHANGES: usize = 3;
/// Changes and steps kept one by one; the counts cover them all.
const EVENTS_MAX: usize = 256;
/// The newest delay exchanges the capture clock's offset is taken from.
const EXCHANGES: usize = 16;
/// The intervals a port must show before the share of them within 30 %
/// of the stated interval is judged (IEEE 1588-2019 9.5.8 and 9.5.9.2
/// ask for "a minimum number" and give none: this one is the tool's).
pub const INTERVALS_MIN: u64 = 10;
/// Ports and requesters kept for one domain.
const PORTS_MAX: usize = 1024;

const FLAG_UTC_OFFSET_VALID: u16 = 0x0004;
const FLAG_PTP_TIMESCALE: u16 = 0x0008;
const FLAG_TIME_TRACEABLE: u16 = 0x0010;
const FLAG_FREQUENCY_TRACEABLE: u16 = 0x0020;
const SIGNALING: u8 = 0xc;
const LOG_INTERVAL_NONE: i8 = 0x7f;
const DSCP_EF: u32 = 46;

/// How many of each message a domain showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
#[allow(missing_docs)]
pub struct MessageCounts {
    pub announce: u64,
    pub sync: u64,
    pub follow_up: u64,
    pub delay_req: u64,
    pub delay_resp: u64,
    pub pdelay_req: u64,
    pub pdelay_resp: u64,
    pub pdelay_resp_follow_up: u64,
    pub signaling: u64,
    pub management: u64,
    pub other: u64,
}

/// What a port's Announce says of its grandmaster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AnnounceReport {
    /// The grandmaster's clock identity.
    pub grandmaster: String,
    /// `grandmasterPriority1`.
    pub priority1: u8,
    /// `grandmasterPriority2`.
    pub priority2: u8,
    /// `grandmasterClockClass`.
    pub clock_class: u8,
    /// What that class means.
    pub clock_class_text: String,
    /// `grandmasterClockAccuracy`.
    pub clock_accuracy: u8,
    /// What that accuracy means.
    pub clock_accuracy_text: String,
    /// `grandmasterClockVariance` (`offsetScaledLogVariance`).
    pub variance: u16,
    /// `stepsRemoved`.
    pub steps_removed: u16,
    /// `timeSource`.
    pub time_source: u8,
    /// `currentUtcOffset`, in seconds.
    pub utc_offset: i16,
    /// The `currentUtcOffsetValid` flag.
    pub utc_offset_valid: bool,
    /// The `ptpTimescale` flag.
    pub ptp_timescale: bool,
    /// The `timeTraceable` flag.
    pub time_traceable: bool,
    /// The `frequencyTraceable` flag.
    pub frequency_traceable: bool,
}

/// One port that announced itself or sent Sync.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PortReport {
    /// Its port identity: the clock identity, a dash, the port number.
    pub port: String,
    /// The IP addresses its messages came from.
    pub addresses: Vec<IpAddr>,
    /// Its last Announce.
    pub announce: Option<AnnounceReport>,
    /// Announces seen.
    pub announces: u64,
    /// The `logMessageInterval` of its Announces.
    pub log_announce_interval: Option<i8>,
    /// The time between its Announces.
    pub announce_intervals: Spread,
    /// Syncs seen.
    pub syncs: u64,
    /// The `logMessageInterval` of its Syncs.
    pub log_sync_interval: Option<i8>,
    /// The time between its Syncs.
    pub sync_intervals: Spread,
    /// Whether its Syncs are two-step (their times in Follow_Ups).
    pub two_step: bool,
    /// The `logMessageInterval` of its Delay_Resps: the least interval
    /// it lets a follower ask at.
    pub log_min_delay_req_interval: Option<i8>,
    /// The largest ratio, over windows of 10 s, of its Sync rate to the
    /// rate its Syncs state.
    pub sync_rate_ratio_max: Option<f64>,
    /// The capture time of each of its Syncs less the time the Sync
    /// carries: the capture clock's offset from this port's time plus
    /// the delay from it.
    pub capture_minus_origin: Spread,
}

/// A change of the port followed, or of the grandmaster it announces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LeaderChange {
    /// When, on the capture's clock.
    pub at_ns: i64,
    /// The port that sends Sync from here on.
    pub port: String,
    /// The grandmaster it announces, if it has announced one.
    pub grandmaster: Option<String>,
}

/// A step of the leader's time against the capture clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TimeStep {
    /// When, on the capture's clock.
    pub at_ns: i64,
    /// By how much the leader's time moved forward (negative: back).
    pub by_ns: i64,
}

/// Which delay mechanism a domain's messages show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DelayMechanism {
    /// Delay_Req and Delay_Resp (end to end).
    EndToEnd,
    /// Pdelay_Req and its answers (peer to peer).
    PeerToPeer,
    /// Both kinds of message.
    Both,
    /// Neither was seen.
    NoneSeen,
}

/// How the capture clock's offset from PTP time was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OffsetMethod {
    /// From Syncs alone: it holds the delay from the leader to the
    /// capture point, so it is too large by that much.
    SyncOnly,
    /// From Syncs and from Delay_Req and Delay_Resp pairs, the path
    /// delay taken out (taking the two directions as equal).
    SyncAndDelay,
}

/// Which PTP profile a domain's values fit.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ProfileGuess {
    /// The best fit, or "unknown".
    pub name: String,
    /// Every profile whose ranges hold the values seen.
    pub fits: Vec<String>,
    /// The values the guess was made from.
    pub from: String,
}

/// One PTP domain as the capture shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PtpDomainReport {
    /// The domain number.
    pub domain: u8,
    /// When its first message was seen, on the capture's clock.
    pub first_ns: i64,
    /// When its last message was seen.
    pub last_ns: i64,
    /// Its messages, counted by type.
    pub messages: MessageCounts,
    /// The delay mechanism its messages show.
    pub delay_mechanism: DelayMechanism,
    /// The profile its values fit.
    pub profile: ProfileGuess,
    /// The port sending Sync at the end of the capture.
    pub leader: Option<String>,
    /// The grandmaster that port announces.
    pub grandmaster: Option<String>,
    /// Every port that announced itself or sent Sync.
    pub ports: Vec<PortReport>,
    /// How many times the leader or its grandmaster changed.
    pub leader_change_count: u64,
    /// Those changes, the first 256 of them.
    pub leader_changes: Vec<LeaderChange>,
    /// Syncs from a port other than the leader while the leader went on
    /// sending.
    pub competing_syncs: u64,
    /// How many times the leader's time stepped against the capture clock.
    pub time_step_count: u64,
    /// Those steps, the first 256 of them.
    pub time_steps: Vec<TimeStep>,
    /// The capture clock less the leader's time, in nanoseconds.
    pub capture_minus_ptp_ns: Option<i64>,
    /// How that offset was found.
    pub offset_method: Option<OffsetMethod>,
    /// The path delay from the capture point to the leader, taking both
    /// directions as equal.
    pub path_delay_ns: Option<i64>,
    /// The link delay the peer delay messages give, measured at the
    /// capture point.
    pub peer_delay: Option<Spread>,
    /// Delay_Reqs that no Delay_Resp answered.
    pub delay_requests_unanswered: u64,
    /// The DSCPs of the event messages (Sync, Delay_Req and the peer
    /// delay messages).
    pub dscp_event: Vec<Counted>,
    /// The DSCPs of the general messages.
    pub dscp_general: Vec<Counted>,
    /// What was held against a clause.
    pub verdicts: Vec<Verdict>,
}

#[derive(Debug, Clone, Default)]
struct Port {
    order: usize,
    addresses: Vec<IpAddr>,
    announce: Option<(Announce, u16)>,
    announces: u64,
    log_announce: Option<i8>,
    last_announce_ns: Option<i64>,
    announce_intervals: Acc,
    syncs: u64,
    log_sync: Option<i8>,
    last_sync_ns: Option<i64>,
    sync_intervals: Acc,
    two_step: bool,
    /// The last Sync still waiting for its Follow_Up: its sequenceId,
    /// when it was seen, and its correction.
    waiting: Option<(u16, i64, i64)>,
    log_min_delay_req: Option<i8>,
    window: Option<(i64, u64)>,
    ratio_max: Option<f64>,
    origin: Acc,
    last_origin: Option<i64>,
    response: Acc,
    /// The newest delay exchanges it answered, each held against its
    /// last Sync before the answer: the path delay and the capture
    /// clock's offset that pair gives.
    exchanges: VecDeque<(i64, i64)>,
    /// The least path delay any exchange gave.
    path_min: Option<i64>,
    /// Announce and Sync intervals, and how many were within 30 % of the
    /// interval stated.
    announce_stated: (u64, u64),
    sync_stated: (u64, u64),
}

impl Port {
    fn from(&mut self, address: IpAddr) {
        if !self.addresses.contains(&address) && self.addresses.len() < 8 {
            self.addresses.push(address);
        }
    }
}

/// A Pdelay_Req: its sequenceId, when it was seen, and its Pdelay_Resp
/// while the Follow_Up is awaited (when seen, t2, correction).
type PeerRequest = (u16, i64, Option<(i64, i64, i64)>);

#[derive(Debug, Clone, Default)]
struct Domain {
    first_ns: i64,
    last_ns: i64,
    messages: MessageCounts,
    ports: PortMap<Port>,
    leader: Option<PortIdentity>,
    grandmaster: Option<ClockIdentity>,
    /// A port other than the leader that has begun to send Sync, and
    /// how many it has sent since the leader's last.
    rival: Option<(PortIdentity, u32)>,
    changes: Vec<LeaderChange>,
    change_times: Vec<i64>,
    change_count: u64,
    competing: u64,
    steps: Vec<TimeStep>,
    step_count: u64,
    /// Each requester's Delay_Req still unanswered: its sequenceId and
    /// when it was seen.
    requests: PortMap<(u16, i64)>,
    unanswered: u64,
    /// Each requester's Pdelay_Req (sequenceId, when seen), and its
    /// Pdelay_Resp while the Follow_Up is awaited (when seen, t2,
    /// correction).
    peer_requests: PortMap<PeerRequest>,
    peer_delay: Acc,
    dscp_event: Tally,
    dscp_general: Tally,
}

/// A map keyed by port identity, in the order of the identities (the
/// clock identity, then the port number).
#[derive(Debug, Clone)]
struct PortMap<V>(BTreeMap<(ClockIdentity, u16), V>);

impl<V> Default for PortMap<V> {
    fn default() -> Self {
        PortMap(BTreeMap::new())
    }
}

impl<V> PortMap<V> {
    fn key(port: &PortIdentity) -> (ClockIdentity, u16) {
        (port.clock, port.port)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn contains_key(&self, port: &PortIdentity) -> bool {
        self.0.contains_key(&Self::key(port))
    }

    fn get(&self, port: &PortIdentity) -> Option<&V> {
        self.0.get(&Self::key(port))
    }

    fn get_mut(&mut self, port: &PortIdentity) -> Option<&mut V> {
        self.0.get_mut(&Self::key(port))
    }

    fn insert(&mut self, port: PortIdentity, value: V) -> Option<V> {
        self.0.insert(Self::key(&port), value)
    }

    fn remove(&mut self, port: &PortIdentity) -> Option<V> {
        self.0.remove(&Self::key(port))
    }

    fn get_or_insert_with(&mut self, port: PortIdentity, value: impl FnOnce() -> V) -> &mut V {
        self.0.entry(Self::key(&port)).or_insert_with(value)
    }

    fn iter(&self) -> impl Iterator<Item = (PortIdentity, &V)> {
        self.0.iter().map(|((clock, port), value)| {
            (
                PortIdentity {
                    clock: *clock,
                    port: *port,
                },
                value,
            )
        })
    }
}

fn port_text(port: &PortIdentity) -> String {
    format!("{}-{}", port.clock, port.port)
}

/// Counts an interval in `(all, within)`: within 30 % of the interval
/// its message states, or not.
fn count_stated(counts: &mut (u64, u64), interval: i64, log: i8) {
    if let Some(stated) = interval_ns(log) {
        counts.0 += 1;
        counts.1 += u64::from((0.7..=1.3).contains(&(interval as f64 / stated)));
    }
}

fn interval_ns(log: i8) -> Option<f64> {
    // 2^log seconds, exactly: 1e9 times or over a power of two.
    (log != LOG_INTERVAL_NONE && (-10..=10).contains(&log)).then(|| {
        let power = f64::from(1u32 << log.unsigned_abs());
        if log >= 0 {
            1e9 * power
        } else {
            1e9 / power
        }
    })
}

/// What a session description's reference clock is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeaderView {
    pub(crate) grandmaster: ClockIdentity,
    pub(crate) ptp_timescale: bool,
    pub(crate) time_traceable: bool,
    pub(crate) clock_accuracy: u8,
    pub(crate) utc_offset: Option<i16>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Ptp {
    domains: BTreeMap<u8, Domain>,
    pub(crate) unreadable: u64,
}

impl Ptp {
    pub(crate) fn datagram(&mut self, datagram: &Datagram<'_>) {
        let Ok((header, message)) = ptp::parse(datagram.payload) else {
            self.unreadable += 1;
            return;
        };
        let now = datagram.time_ns;
        let domain = self.domains.entry(header.domain).or_insert_with(|| Domain {
            first_ns: now,
            ..Domain::default()
        });
        domain.last_ns = now;
        if let Some(dscp) = datagram.dscp {
            if header.message_type < 8 {
                domain.dscp_event.add(u32::from(dscp));
            } else {
                domain.dscp_general.add(u32::from(dscp));
            }
        }
        let sender = header.source;
        let known = domain.ports.len();
        let port = |domain: &mut Domain| -> Option<PortIdentity> {
            if !domain.ports.contains_key(&sender) && known >= PORTS_MAX {
                return None;
            }
            let p = domain.ports.get_or_insert_with(sender, || Port {
                order: known,
                ..Port::default()
            });
            p.from(datagram.source);
            Some(sender)
        };
        match message {
            Message::Announce(announce) => {
                domain.messages.announce += 1;
                if port(domain).is_some() {
                    let p = domain.ports.get_mut(&sender).expect("just entered");
                    p.announces += 1;
                    p.announce = Some((announce, header.flags));
                    p.log_announce = Some(header.log_interval);
                    if let Some(last) = p.last_announce_ns.replace(now) {
                        p.announce_intervals.add(now - last);
                        count_stated(&mut p.announce_stated, now - last, header.log_interval);
                    }
                    if domain.leader == Some(sender)
                        && domain.grandmaster != Some(announce.grandmaster)
                    {
                        let first = domain.grandmaster.is_none();
                        domain.grandmaster = Some(announce.grandmaster);
                        if !first {
                            domain.changed(now, sender);
                        }
                    }
                }
            }
            Message::Sync { origin_ns } => {
                domain.messages.sync += 1;
                if port(domain).is_some() {
                    domain.sync(now, sender);
                    let p = domain.ports.get_mut(&sender).expect("just entered");
                    p.syncs += 1;
                    p.log_sync = Some(header.log_interval);
                    p.two_step = header.two_step();
                    if let Some(last) = p.last_sync_ns.replace(now) {
                        p.sync_intervals.add(now - last);
                        count_stated(&mut p.sync_stated, now - last, header.log_interval);
                    }
                    if let Some(stated) = interval_ns(header.log_interval) {
                        let (start, count) = p.window.get_or_insert((now, 0));
                        if now - *start >= RATE_WINDOW_NS {
                            let ratio = *count as f64 * stated / (now - *start) as f64;
                            p.ratio_max = Some(p.ratio_max.map_or(ratio, |m| m.max(ratio)));
                            p.window = Some((now, 1));
                        } else {
                            *count += 1;
                        }
                    }
                    if header.two_step() {
                        p.waiting = Some((header.sequence_id, now, header.correction_ns()));
                    } else {
                        let offset = now
                            .saturating_sub(origin_ns)
                            .saturating_sub(header.correction_ns());
                        domain.origin(sender, now, offset);
                    }
                }
            }
            Message::FollowUp { precise_origin_ns } => {
                domain.messages.follow_up += 1;
                let waiting = domain.ports.get_mut(&sender).and_then(|p| {
                    p.waiting
                        .take_if(|(sequence, _, _)| *sequence == header.sequence_id)
                });
                if let Some((_, seen, correction)) = waiting {
                    let offset = seen
                        .saturating_sub(precise_origin_ns)
                        .saturating_sub(correction)
                        .saturating_sub(header.correction_ns());
                    domain.origin(sender, seen, offset);
                }
            }
            Message::DelayReq { .. } => {
                domain.messages.delay_req += 1;
                let room =
                    domain.requests.len() < PORTS_MAX || domain.requests.contains_key(&sender);
                if room
                    && domain
                        .requests
                        .insert(sender, (header.sequence_id, now))
                        .is_some()
                {
                    domain.unanswered += 1;
                }
            }
            Message::DelayResp {
                receive_ns,
                requesting,
            } => {
                domain.messages.delay_resp += 1;
                let asked = domain
                    .requests
                    .get(&requesting)
                    .copied()
                    .filter(|(sequence, _)| *sequence == header.sequence_id);
                if let Some((_, seen)) = asked {
                    domain.requests.remove(&requesting);
                    if port(domain).is_some() {
                        let p = domain.ports.get_mut(&sender).expect("just entered");
                        let back = receive_ns
                            .saturating_sub(header.correction_ns())
                            .saturating_sub(seen);
                        p.response.add(back);
                        // With the Sync just before it: the two are a
                        // Sync interval apart at most, so a capture
                        // clock that drifts against the leader moves
                        // between them by next to nothing.
                        if let Some(out) = p.last_origin {
                            let path = out / 2 + back / 2;
                            if p.exchanges.len() == EXCHANGES {
                                p.exchanges.pop_front();
                            }
                            p.exchanges.push_back((path, out / 2 - back / 2));
                            p.path_min = Some(p.path_min.map_or(path, |m| m.min(path)));
                        }
                    }
                }
                if let Some(p) = domain.ports.get_mut(&sender) {
                    p.log_min_delay_req = Some(header.log_interval);
                }
            }
            Message::PdelayReq { .. } => {
                domain.messages.pdelay_req += 1;
                if domain.peer_requests.len() < PORTS_MAX
                    || domain.peer_requests.contains_key(&sender)
                {
                    domain
                        .peer_requests
                        .insert(sender, (header.sequence_id, now, None));
                }
            }
            Message::PdelayResp {
                request_receipt_ns,
                requesting,
            } => {
                domain.messages.pdelay_resp += 1;
                if let Some((sequence, asked, answer)) = domain.peer_requests.get_mut(&requesting) {
                    if *sequence == header.sequence_id {
                        if header.two_step() {
                            *answer = Some((now, request_receipt_ns, header.correction_ns()));
                        } else {
                            // One step: the turnaround is in the correction.
                            let delay = (now - *asked).saturating_sub(header.correction_ns()) / 2;
                            domain.peer_delay.add(delay);
                            domain.peer_requests.remove(&requesting);
                        }
                    }
                }
            }
            Message::PdelayRespFollowUp {
                response_origin_ns,
                requesting,
            } => {
                domain.messages.pdelay_resp_follow_up += 1;
                let whole = domain
                    .peer_requests
                    .get(&requesting)
                    .filter(|(sequence, _, _)| *sequence == header.sequence_id)
                    .and_then(|(_, asked, answer)| answer.map(|a| (*asked, a)));
                if let Some((asked, (answered, receipt, correction))) = whole {
                    let turnaround = response_origin_ns.saturating_sub(receipt);
                    let delay = (answered - asked)
                        .saturating_sub(turnaround)
                        .saturating_sub(correction)
                        .saturating_sub(header.correction_ns())
                        / 2;
                    domain.peer_delay.add(delay);
                    domain.peer_requests.remove(&requesting);
                }
            }
            _ => match header.message_type {
                SIGNALING => domain.messages.signaling += 1,
                ptp::MANAGEMENT => domain.messages.management += 1,
                _ => domain.messages.other += 1,
            },
        }
    }

    /// The leader of `domain` at the end of the capture, as far as its
    /// Announce tells.
    pub(crate) fn leader(&self, domain: u8) -> Option<LeaderView> {
        let d = self.domains.get(&domain)?;
        let (announce, flags) = d.ports.get(&d.leader?)?.announce?;
        Some(LeaderView {
            grandmaster: announce.grandmaster,
            ptp_timescale: flags & FLAG_PTP_TIMESCALE != 0,
            time_traceable: flags & FLAG_TIME_TRACEABLE != 0,
            clock_accuracy: announce.clock_accuracy,
            utc_offset: (flags & FLAG_UTC_OFFSET_VALID != 0).then_some(announce.utc_offset),
        })
    }

    /// The capture clock less the leader's time in `domain`.
    pub(crate) fn offset(&self, domain: u8) -> Option<(i64, OffsetMethod)> {
        self.domains.get(&domain)?.offset().map(|(o, m, _)| (o, m))
    }

    /// The domains seen, the one with the most Syncs first.
    pub(crate) fn domains(&self) -> Vec<u8> {
        let mut all: Vec<(u8, u64)> = self
            .domains
            .iter()
            .map(|(n, d)| (*n, d.messages.sync))
            .collect();
        all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        all.into_iter().map(|(n, _)| n).collect()
    }

    pub(crate) fn reports(&self) -> Vec<PtpDomainReport> {
        let mut numbers: Vec<u8> = self.domains.keys().copied().collect();
        numbers.sort_unstable();
        numbers
            .into_iter()
            .map(|n| self.domains[&n].report(n))
            .collect()
    }
}

impl Domain {
    fn changed(&mut self, now: i64, port: PortIdentity) {
        self.change_count += 1;
        if self.change_times.len() < EVENTS_MAX {
            self.change_times.push(now);
        }
        if self.changes.len() < EVENTS_MAX {
            self.changes.push(LeaderChange {
                at_ns: now,
                port: port_text(&port),
                grandmaster: self.grandmaster.map(|g| g.to_string()),
            });
        }
    }

    /// A Sync came from `sender`: the leader's, a rival's, or the one
    /// that makes a rival the leader (its second with none from the
    /// leader between).
    fn sync(&mut self, now: i64, sender: PortIdentity) {
        match self.leader {
            None => {
                self.leader = Some(sender);
                self.grandmaster = self.announced(sender);
            }
            Some(leader) if leader == sender => {
                if let Some((_, sent)) = self.rival.take() {
                    self.competing += u64::from(sent);
                }
            }
            Some(_) => match &mut self.rival {
                Some((rival, sent)) if *rival == sender => {
                    *sent += 1;
                    self.rival = None;
                    self.leader = Some(sender);
                    self.grandmaster = self.announced(sender);
                    self.changed(now, sender);
                }
                _ => self.rival = Some((sender, 1)),
            },
        }
    }

    fn announced(&self, port: PortIdentity) -> Option<ClockIdentity> {
        self.ports
            .get(&port)
            .and_then(|p| p.announce)
            .map(|(a, _)| a.grandmaster)
    }

    /// A Sync of `sender`, seen at `seen`, whose time is `offset` behind
    /// the capture clock.
    fn origin(&mut self, sender: PortIdentity, seen: i64, offset: i64) {
        let leads = self.leader == Some(sender);
        let Some(p) = self.ports.get_mut(&sender) else {
            return;
        };
        p.origin.add(offset);
        if let Some(last) = p.last_origin.replace(offset) {
            let moved = offset.saturating_sub(last);
            if leads && moved.saturating_abs() > STEP_NS {
                self.step_count += 1;
                if self.steps.len() < EVENTS_MAX {
                    // The offset is capture less leader: it falls when
                    // the leader's time moves forward.
                    self.steps.push(TimeStep {
                        at_ns: seen,
                        by_ns: moved.saturating_neg(),
                    });
                }
            }
        }
    }

    /// The capture clock less the leader's time, how it was found, and
    /// the path delay when Delay_Resps gave one.
    fn offset(&self) -> Option<(i64, OffsetMethod, Option<i64>)> {
        let leader = self.ports.get(&self.leader?)?;
        // The least delayed of the newest exchanges: its offset is the
        // capture clock's now, and the least path delay of all is the
        // path's.
        let newest = leader.exchanges.iter().rev().min_by_key(|(path, _)| *path);
        Some(match (newest, leader.path_min) {
            (Some((_, offset)), Some(path)) => (*offset, OffsetMethod::SyncAndDelay, Some(path)),
            _ => (leader.origin.min()?, OffsetMethod::SyncOnly, None),
        })
    }

    fn report(&self, number: u8) -> PtpDomainReport {
        let mut ports: Vec<(PortIdentity, &Port)> = self.ports.iter().collect();
        ports.sort_by_key(|(_, p)| p.order);
        let ports: Vec<PortReport> = ports
            .into_iter()
            .filter(|(_, p)| p.announces > 0 || p.syncs > 0)
            .map(|(id, p)| PortReport {
                port: port_text(&id),
                addresses: p.addresses.clone(),
                announce: p.announce.map(|(a, flags)| AnnounceReport {
                    grandmaster: a.grandmaster.to_string(),
                    priority1: a.priority1,
                    priority2: a.priority2,
                    clock_class: a.clock_class,
                    clock_class_text: quality::class_text(a.clock_class).to_string(),
                    clock_accuracy: a.clock_accuracy,
                    clock_accuracy_text: quality::accuracy_text(a.clock_accuracy),
                    variance: a.variance,
                    steps_removed: a.steps_removed,
                    time_source: a.time_source,
                    utc_offset: a.utc_offset,
                    utc_offset_valid: flags & FLAG_UTC_OFFSET_VALID != 0,
                    ptp_timescale: flags & FLAG_PTP_TIMESCALE != 0,
                    time_traceable: flags & FLAG_TIME_TRACEABLE != 0,
                    frequency_traceable: flags & FLAG_FREQUENCY_TRACEABLE != 0,
                }),
                announces: p.announces,
                log_announce_interval: p.log_announce,
                announce_intervals: p.announce_intervals.spread(),
                syncs: p.syncs,
                log_sync_interval: p.log_sync,
                sync_intervals: p.sync_intervals.spread(),
                two_step: p.two_step,
                log_min_delay_req_interval: p.log_min_delay_req,
                sync_rate_ratio_max: p.ratio_max,
                capture_minus_origin: p.origin.spread(),
            })
            .collect();
        let m = &self.messages;
        let end_to_end = m.delay_req + m.delay_resp > 0;
        let peer = m.pdelay_req + m.pdelay_resp > 0;
        let delay_mechanism = match (end_to_end, peer) {
            (true, true) => DelayMechanism::Both,
            (true, false) => DelayMechanism::EndToEnd,
            (false, true) => DelayMechanism::PeerToPeer,
            (false, false) => DelayMechanism::NoneSeen,
        };
        // A request in the capture's last second may be answered after it.
        let unanswered = self.unanswered
            + self
                .requests
                .iter()
                .filter(|(_, (_, seen))| self.last_ns - seen > 1_000_000_000)
                .count() as u64;
        let leader = self.leader.and_then(|l| self.ports.get(&l));
        let offset = self.offset();
        let mut report = PtpDomainReport {
            domain: number,
            first_ns: self.first_ns,
            last_ns: self.last_ns,
            messages: self.messages,
            delay_mechanism,
            profile: guess_profile(
                number,
                leader.and_then(|p| p.log_announce),
                leader.and_then(|p| p.log_sync),
                leader.and_then(|p| p.log_min_delay_req),
            ),
            leader: self.leader.as_ref().map(port_text),
            grandmaster: self.grandmaster.map(|g| g.to_string()),
            ports,
            leader_change_count: self.change_count,
            leader_changes: self.changes.clone(),
            competing_syncs: self.competing + self.rival.map_or(0, |(_, sent)| u64::from(sent)),
            time_step_count: self.step_count,
            time_steps: self.steps.clone(),
            capture_minus_ptp_ns: offset.map(|(o, _, _)| o),
            offset_method: offset.map(|(_, m, _)| m),
            path_delay_ns: offset.and_then(|(_, _, d)| d),
            peer_delay: (self.peer_delay.count() > 0).then(|| self.peer_delay.spread()),
            delay_requests_unanswered: unanswered,
            dscp_event: self.dscp_event.counts(),
            dscp_general: self.dscp_general.counts(),
            verdicts: Vec::new(),
        };
        report.verdicts = crate::verdict::mark_own(self.verdicts(&report));
        report
    }

    fn verdicts(&self, r: &PtpDomainReport) -> Vec<Verdict> {
        let mut out = Vec::new();
        let leader = self.leader.and_then(|l| self.ports.get(&l));
        let leader_report = r
            .leader
            .as_ref()
            .and_then(|l| r.ports.iter().find(|p| &p.port == l));

        out.push(Verdict::new(
            "ptp_profile",
            Level::Info,
            &[
                "AES67-2023 A.2.2",
                "SMPTE ST 2059-2:2021 6.5.2",
                "IEEE 1588-2019 I.3.2",
            ],
            format!("Profile guess: {} ({}).", r.profile.name, r.profile.from),
        ));

        match leader_report.and_then(|p| p.announce.as_ref().map(|a| (p, a))) {
            Some((p, a)) => out.push(Verdict::new(
                "ptp_leader",
                Level::Info,
                &["IEEE 1588-2019 7.6.2", "IEEE 1588-2019 13.5"],
                format!(
                    "Leader {} announces grandmaster {}: class {} ({}), accuracy {}, priority {}/{}, {} step(s) removed, {} timescale, time {}traceable.",
                    p.port,
                    a.grandmaster,
                    a.clock_class,
                    a.clock_class_text,
                    a.clock_accuracy_text,
                    a.priority1,
                    a.priority2,
                    a.steps_removed,
                    if a.ptp_timescale { "PTP" } else { "arbitrary" },
                    if a.time_traceable { "" } else { "not " },
                ),
            )),
            None => out.push(Verdict::new(
                "ptp_leader",
                if r.leader.is_some() {
                    Level::Warn
                } else {
                    Level::NotMeasured
                },
                &["IEEE 1588-2019 9.5.8"],
                match &r.leader {
                    Some(l) => format!("Port {l} sends Sync, but no Announce from it was seen."),
                    None => "No Sync was seen: the domain has no leader in this capture.".into(),
                },
            )),
        }

        for (check, clause, name, intervals, log, counted) in [
            (
                "ptp_announce_interval",
                "IEEE 1588-2019 9.5.8",
                "Announce",
                leader.map(|p| p.announce_intervals.spread()),
                leader.and_then(|p| p.log_announce),
                leader.map(|p| p.announce_stated),
            ),
            (
                "ptp_sync_interval",
                "IEEE 1588-2019 9.5.9.2",
                "Sync",
                leader.map(|p| p.sync_intervals.spread()),
                leader.and_then(|p| p.log_sync),
                leader.map(|p| p.sync_stated),
            ),
        ] {
            let stated = log.and_then(interval_ns);
            match (intervals, stated) {
                (Some(s), Some(stated)) if s.count >= 2 => {
                    let ratio = s.mean_ns / stated;
                    let mean_within = (0.7..=1.3).contains(&ratio);
                    // The share of the intervals within 30 %: each held
                    // against the interval its own message stated.
                    let (all, within) = counted.unwrap_or((0, 0));
                    let share = (all >= INTERVALS_MIN).then(|| within as f64 * 100.0 / all as f64);
                    let share_within = share.is_none_or(|p| p >= 90.0);
                    let long = s.max_ns as f64 > 2.0 * stated;
                    let level = if !mean_within || !share_within {
                        Level::Fail
                    } else if long {
                        Level::Warn
                    } else {
                        Level::Pass
                    };
                    out.push(Verdict::new(
                        check,
                        level,
                        &[clause],
                        format!(
                            "{name} every {} on average; its messages state {} (logMessageInterval {}). The mean shall be within 30 % of it{}; {}{}.",
                            ms(s.mean_ns),
                            ms(stated),
                            log.unwrap_or(0),
                            if mean_within { "" } else { ", and is not" },
                            match share {
                                Some(p) => format!(
                                    "{p:.0} % of {all} intervals are within 30 % of it, and 90 % shall be"
                                ),
                                None => format!(
                                    "the share of intervals within 30 % (90 % shall be) is not judged on fewer than {INTERVALS_MIN}, a number this tool chose"
                                ),
                            },
                            if long {
                                format!(
                                    "; the longest, {}, is over twice the stated interval, which it should not be",
                                    ms(s.max_ns as f64)
                                )
                            } else {
                                String::new()
                            },
                        ),
                    ));
                }
                _ => out.push(Verdict::new(
                    check,
                    Level::NotMeasured,
                    &[clause],
                    format!("Fewer than 3 {name} messages from the leader, or no stated interval."),
                )),
            }
        }

        match leader.and_then(|p| p.ratio_max) {
            Some(ratio) => out.push(Verdict::new(
                "ptp_excess_traffic",
                if ratio > EXCESS_RATIO {
                    Level::Warn
                } else {
                    Level::Pass
                },
                &["IEEE 1588-2019 9.5.9.2"],
                format!(
                    "Over windows of 10 s the leader's Syncs came at up to {ratio:.2} times the rate they state; over 1.5 times is called excess traffic. The bound is this tool's own, the one of Anyway Route's ptp_excess_traffic alert."
                ),
            )),
            None => out.push(Verdict::new(
                "ptp_excess_traffic",
                Level::NotMeasured,
                &["IEEE 1588-2019 9.5.9.2"],
                "Needs 10 s of the leader's Syncs with a stated interval.".into(),
            )),
        }

        let asked = r.messages.delay_req;
        out.push(if asked == 0 {
            Verdict::new(
                "ptp_delay_responses",
                Level::NotMeasured,
                &["SMPTE ER 1009:2023 5.6"],
                "No Delay_Req was seen.".into(),
            )
        } else {
            Verdict::new(
                "ptp_delay_responses",
                if r.delay_requests_unanswered == 0 {
                    Level::Pass
                } else {
                    Level::Warn
                },
                &["SMPTE ER 1009:2023 5.6", "IEEE 1588-2019 11.3"],
                format!(
                    "{} of {asked} Delay_Req had no Delay_Resp in the capture.",
                    r.delay_requests_unanswered
                ),
            )
        });

        let thrashing = self
            .change_times
            .windows(THRASHING_CHANGES)
            .any(|w| w[THRASHING_CHANGES - 1] - w[0] <= THRASHING_SPAN_NS);
        out.push(Verdict::new(
            "ptp_leader_changes",
            match (r.leader_change_count, thrashing) {
                (0, _) => Level::Pass,
                (_, false) => Level::Warn,
                (_, true) => Level::Fail,
            },
            &["SMPTE ER 1009:2023 5.11", "IEEE 1588-2019 9.3"],
            format!(
                "The leader or its grandmaster changed {} time(s){}.",
                r.leader_change_count,
                if thrashing {
                    ": 3 or more within 10 minutes is called thrashing, a bound of this tool's own (the one of Anyway Route's leader_thrashing alert)"
                } else {
                    ""
                }
            ),
        ));

        let contested: Vec<&PortReport> =
            r.ports.iter().filter(|p| p.addresses.len() > 1).collect();
        out.push(Verdict::new(
            "ptp_master_contested",
            if !contested.is_empty() {
                Level::Fail
            } else if r.competing_syncs > 0 {
                Level::Warn
            } else {
                Level::Pass
            },
            &["SMPTE ER 1009:2023 5.2"],
            if let Some(p) = contested.first() {
                format!(
                    "Port identity {} was used from {} IP addresses: more than one host sends in its name.",
                    p.port,
                    p.addresses.len()
                )
            } else if r.competing_syncs > 0 {
                format!(
                    "{} Sync(s) came from a port other than the leader while the leader went on sending (two masters, or a capture point that sees two network segments).",
                    r.competing_syncs
                )
            } else {
                "Each port identity came from one address, and one port at a time sent Sync.".into()
            },
        ));

        out.push(Verdict::new(
            "ptp_time_steps",
            if r.time_step_count == 0 {
                Level::Pass
            } else {
                Level::Warn
            },
            &["SMPTE ER 1009:2023 5.12", "SMPTE ER 1009:2023 5.13"],
            format!(
                "The leader's time moved by more than 1 ms against the capture clock between two Syncs {} time(s){} (a step of the capture clock reads the same). The 1 ms is this tool's own bound.",
                r.time_step_count,
                r.time_steps
                    .first()
                    .map(|s| format!(", the first by {}", ms(s.by_ns as f64)))
                    .unwrap_or_default()
            ),
        ));

        out.push(match (r.path_delay_ns, &r.peer_delay) {
            (Some(delay), _) => Verdict::new(
                "ptp_path_delay",
                Level::Info,
                &["IEEE 1588-2019 11.3"],
                format!(
                    "Path delay from the capture point to the leader: {} (least-delayed Sync and Delay_Req, the two directions taken as equal).",
                    ms(delay as f64)
                ),
            ),
            (None, Some(peer)) => Verdict::new(
                "ptp_path_delay",
                Level::Info,
                &["IEEE 1588-2019 11.4"],
                format!(
                    "Peer delay at the capture point: {} on average over {} exchange(s).",
                    ms(peer.mean_ns),
                    peer.count
                ),
            ),
            (None, None) => Verdict::new(
                "ptp_path_delay",
                Level::NotMeasured,
                &["IEEE 1588-2019 11.3", "IEEE 1588-2019 11.4"],
                "No Delay_Req with its Delay_Resp, and no peer delay exchange, was seen.".into(),
            ),
        });

        out.push(match self.dscp_event.mode() {
            None => Verdict::new(
                "ptp_dscp",
                Level::NotMeasured,
                &["AES67-2023 6.2"],
                "No event message with its IP header was seen.".into(),
            ),
            Some(mode) => {
                let others = self.dscp_event.total_not(DSCP_EF);
                Verdict::new(
                    "ptp_dscp",
                    if others == 0 { Level::Pass } else { Level::Warn },
                    &["AES67-2023 6.2"],
                    format!(
                        "PTP event messages carry DSCP {mode}{}; AES67's default for the clock class is 46 (EF).",
                        if others > 0 && mode == DSCP_EF {
                            format!(" mostly, {others} carry another")
                        } else {
                            String::new()
                        }
                    ),
                )
            }
        });
        out
    }
}

pub(crate) fn ms(ns: f64) -> String {
    let abs = ns.abs();
    if abs >= 1e9 {
        format!("{:.3} s", ns / 1e9)
    } else if abs >= 1e6 {
        format!("{:.3} ms", ns / 1e6)
    } else if abs >= 1e3 {
        format!("{:.1} µs", ns / 1e3)
    } else {
        format!("{ns:.0} ns")
    }
}

struct Profile {
    name: &'static str,
    domain: u8,
    announce: (i8, i8, i8),
    sync: (i8, i8, i8),
    /// The least delay request interval's range; `None` when it is
    /// stated against the Sync interval (that to that plus 5).
    delay: Option<(i8, i8, i8)>,
}

/// Each profile's default and range of each interval (low, default,
/// high): AES67-2023 A.2.2, SMPTE ST 2059-2:2021 6.5.2 and 6.5.3, IEEE
/// 1588-2019 I.3.2.
const PROFILES: [Profile; 3] = [
    Profile {
        name: "AES67 media profile",
        domain: 0,
        announce: (0, 1, 4),
        sync: (-4, -3, 1),
        delay: Some((-3, 0, 5)),
    },
    Profile {
        name: "SMPTE ST 2059-2",
        domain: 127,
        announce: (-3, 0, 1),
        sync: (-7, -3, -1),
        delay: None,
    },
    Profile {
        name: "IEEE 1588 default (delay request-response)",
        domain: 0,
        announce: (0, 1, 4),
        sync: (-1, 0, 1),
        delay: Some((0, 0, 5)),
    },
];

/// Names the profile whose ranges hold the intervals seen, and whose
/// defaults most of them are.
pub fn guess_profile(
    domain: u8,
    log_announce: Option<i8>,
    log_sync: Option<i8>,
    log_min_delay_req: Option<i8>,
) -> ProfileGuess {
    let show = |v: Option<i8>| v.map_or("not seen".to_string(), |v| v.to_string());
    let from = format!(
        "domain {domain}, logAnnounceInterval {}, logSyncInterval {}, logMinDelayReqInterval {}",
        show(log_announce),
        show(log_sync),
        show(log_min_delay_req)
    );
    let log_min_delay_req = log_min_delay_req.filter(|v| *v != LOG_INTERVAL_NONE);
    if log_announce.is_none() && log_sync.is_none() {
        return ProfileGuess {
            name: "unknown".into(),
            fits: Vec::new(),
            from,
        };
    }
    let mut fits: Vec<(&str, u32)> = Vec::new();
    for p in &PROFILES {
        let delay = p.delay.or(log_sync.map(|s| (s, s, s.saturating_add(5))));
        let mut score = u32::from(p.domain == domain);
        let mut inside = true;
        for (seen, range) in [
            (log_announce, Some(p.announce)),
            (log_sync, Some(p.sync)),
            (log_min_delay_req, delay),
        ] {
            if let (Some(v), Some((low, default, high))) = (seen, range) {
                inside &= (low..=high).contains(&v);
                score += u32::from(v == default);
            }
        }
        if inside {
            fits.push((p.name, score));
        }
    }
    let best = fits.iter().map(|(_, s)| *s).max();
    let named: Vec<&str> = fits
        .iter()
        .filter(|(_, s)| Some(*s) == best)
        .map(|(n, _)| *n)
        .collect();
    ProfileGuess {
        name: if named.is_empty() {
            "unknown".into()
        } else {
            named.join(" or ")
        },
        fits: fits.iter().map(|(n, _)| n.to_string()).collect(),
        from,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_of_each_profile_name_it() {
        assert_eq!(
            guess_profile(0, Some(1), Some(-3), Some(0)).name,
            "AES67 media profile"
        );
        assert_eq!(
            guess_profile(127, Some(0), Some(-3), Some(-3)).name,
            "SMPTE ST 2059-2"
        );
        assert_eq!(
            guess_profile(0, Some(1), Some(0), Some(0)).name,
            "IEEE 1588 default (delay request-response)"
        );
    }

    #[test]
    fn values_in_two_profiles_ranges_fit_both_and_out_of_all_fit_none() {
        let both = guess_profile(5, Some(0), Some(-2), None);
        assert_eq!(both.fits, vec!["AES67 media profile", "SMPTE ST 2059-2"]);
        let none = guess_profile(0, Some(6), Some(3), None);
        assert_eq!(none.name, "unknown");
        assert!(none.fits.is_empty());
        assert_eq!(guess_profile(0, None, None, None).name, "unknown");
    }
}
