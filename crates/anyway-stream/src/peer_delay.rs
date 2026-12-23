// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The peer-to-peer delay mechanism of an ordinary clock (IEEE 1588-2008
//! 11.4; 1588-2019 11.4): the port measures the delay of its link to the
//! port at the other end, its peer, by Pdelay_Req, Pdelay_Resp and
//! Pdelay_Resp_Follow_Up, and answers the peer's own requests, whether it
//! is following, serving or listening (2019 11.4.1).
//!
//! What it does, by clause (IEEE 1588-2019 unless said):
//! - Requests (`PeerDelay::poll`) go every 2^logMinPdelayReqInterval
//!   seconds exactly (9.5.13.2: the mean interval is not under 0.9 of
//!   it), with correctionField 0 and originTimestamp 0 (11.4.2 a), on
//!   the clock's domain, to the peer delay group (224.0.0.107, Annex C;
//!   1588-2008 Annex D), and on whether any answer came or not (11.4.3 a).
//! - Answers are two-step, option B of 11.4.2 c 7): the Pdelay_Resp
//!   carries t2 in requestReceiptTimestamp and correctionField 0, and its
//!   Pdelay_Resp_Follow_Up t3 in responseOriginTimestamp and the
//!   request's correctionField; sequenceId, domainNumber and the
//!   requester's port identity are copied from the request. t2 and t3 are
//!   times on the clock's timescale (11.4.1: an ordinary clock's is its
//!   domain's): the time it gives, or its own when it gives none, the
//!   same map for both. No fractional nanosecond is carried (whole
//!   nanoseconds only), so none is moved into the correction fields.
//! - From an answer (`PeerDelay::handle_resp` and
//!   `PeerDelay::handle_follow_up`, in either order, as they come on
//!   two sockets): `meanLinkDelay` by 11.4.2 d 3) for a one-step answer
//!   and d 4) for a two-step one, the responder's turnaround (its t3 − t2
//!   with both correction fields) brought onto this clock's rate by the
//!   `neighborRateRatio` as 16.10.2 defines it (the responder's
//!   timestamping clock's frequency over this one's, measured by NOTE 7's
//!   equation 7 over successive answers). Equation 7 needs t3, which only
//!   an option B two-step answer gives; for any other answer, and until
//!   two answers a second or more apart have come, the ratio is taken to
//!   be one. Applying the ratio goes beyond 11.4.2, which (without option
//!   16.10) does not: it changes the result by at most the turnaround
//!   times |ratio - 1|, halved (50 ns for 1 ms at 100 ppm), and is what an
//!   ordinary clock syntonized to nothing should do. No asymmetry is
//!   configured (`delayAsymmetry` 0, 11.4.2 a 3 and d 2).
//! - A request answered by more than one port (11.4.3 c): option 2, an
//!   implementation-specific measure. A complete answer is used only when
//!   its response window ends (or the next request goes), so a second
//!   port's answer anywhere in the window keeps the round from use, in
//!   whatever order the answers came. The filter is emptied, and no
//!   answer is used until 16 requests (the filter's size) in a
//!   row have each been answered by one port, the count starting again
//!   when that port changes, and a change within 64 request intervals of
//!   a second responder starting a hold again; a second port heard only
//!   by its Pdelay_Resp_Follow_Up counts too; all counted
//!   ([`PeerDelayStatus::multiple_responders`],
//!   [`PeerDelayStatus::rounds_held`]). The port does not enter FAULTY,
//!   and the follower goes on with the last link delay it took.
//! - The link delay given (portDS.meanLinkDelay, 8.2.15.3.3, and to the
//!   follower for currentDS.meanDelay, 11.4.2 f) is the smallest of the
//!   last 16 measurements within 128 s, as the request-response delay is,
//!   since queueing only adds delay; a negative one, a timestamp's error,
//!   is taken as 0. 1588 sets no filter: 11.4.2 computes one exchange, and
//!   1588-2019's informative A.5.3.3 and A.7 leave averaging to the
//!   implementation.
//! - The other mechanism's messages (a Delay_Req on a port of this mode,
//!   or a Pdelay_Req on a request-response port) are not answered, and
//!   are counted ([`PeerDelayStatus::other_mechanism`]): a port is
//!   configured for one (8.2.15.4.4), issues Pdelay_Req only when
//!   configured for peer-to-peer (9.5.13.1), and only one mechanism is
//!   allowed on a link (1588-2008 J.3.3 and J.4.3, AES67-2023 A.2.3,
//!   notes).
//!
//! Like the rest of the clock, this owns no sockets and reads no clock.

use std::collections::VecDeque;

use anyway_stream_proto::ptp::{self, Header, Message, PortIdentity};

use crate::clock::ClockModel;
use crate::ordinary_clock::Bucket;

/// How a port measures its path delay (portDS.delayMechanism, IEEE
/// 1588-2019 8.2.15.4.4, Table 21).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum DelayMechanism {
    /// The delay request-response mechanism (E2E, 11.3): Delay_Req to the
    /// master, Delay_Resp back. AES67's media profile's default (AES67-2023
    /// A.2.3) and IEEE 1588-2008 J.3's.
    #[default]
    E2E,
    /// The peer-to-peer delay mechanism (P2P, 11.4): Pdelay_Req to the
    /// link's peer, Pdelay_Resp and Pdelay_Resp_Follow_Up back, on the peer
    /// delay group 224.0.0.107. IEEE 1588-2008 J.4's default; AES67-2023
    /// A.2.3 asks that it be implemented too.
    P2P,
}

impl DelayMechanism {
    /// Its delayMechanism value (Table 21): 1 for E2E, 2 for P2P.
    pub fn code(self) -> u8 {
        match self {
            DelayMechanism::E2E => ptp::management::DELAY_MECHANISM_E2E,
            DelayMechanism::P2P => ptp::management::DELAY_MECHANISM_P2P,
        }
    }

    /// "E2E" or "P2P", for messages.
    pub fn name(self) -> &'static str {
        match self {
            DelayMechanism::E2E => "E2E",
            DelayMechanism::P2P => "P2P",
        }
    }
}

/// portDS.logMinPdelayReqInterval when none is given: 0, a request a
/// second (IEEE 1588-2008 J.4.2; AES67-2023 A.2.2, Table A.1).
pub const DEFAULT_LOG_MIN_PDELAY_REQ_INTERVAL: i8 = 0;
/// The logMinPdelayReqInterval range offered: 0 to 5, one a second to one
/// in 32 s (J.4.2; Table A.1), but under ST 2059-2
/// ([`crate::follower::PtpProfile::pdelay_req_range`]). A value outside it is refused
/// ([`crate::ptp_service::PtpService::start_with`]).
pub const LOG_MIN_PDELAY_REQ_INTERVAL_RANGE: std::ops::RangeInclusive<i8> = 0..=5;

/// An answer is used only if it comes within this long of its request;
/// and a complete answer is used only once this long has passed since its
/// request (or the next request goes), so that a second port's answer to
/// the same request, whenever it comes in the window, keeps it from use.
const RESPONSE_WINDOW_NS: i64 = 1_000_000_000;
/// After a request answered by more than one port, this many requests in
/// a row must each be answered by one port only before any answer is used
/// again: the size of the link delay filter ([`DELAY_WINDOW`]), so that
/// the filter is filled again only once a whole window of requests has
/// seen one responder, and a second responder heard now and then (behind
/// a bridge that is not PTP-aware, 11.4.3) cannot slip its link's delays
/// in between.
const CLEAN_ROUNDS_AFTER_MULTIPLE: u32 = 16;
/// How long, in request intervals, a request answered by more than one
/// port is remembered: a change of the port answering alone within it
/// starts a hold again, since it is likely the other responder heard
/// alone, not a new peer. Four holds long, so a second responder heard at
/// least that often (behind a bridge that is not PTP-aware, answering now
/// and then) never gets its link's delay in.
const MULTIPLE_REMEMBERED_INTERVALS: i64 = 4 * CLEAN_ROUNDS_AFTER_MULTIPLE as i64;
/// Link delays kept for the filter, and how long.
const DELAY_WINDOW: usize = 16;
const DELAY_KEPT_NS: i64 = 128_000_000_000;
/// The largest link delay used: 10 ms, as for the request-response delay
/// (`follower::MAX_PATH_DELAY_NS`); one under -1 ms is refused too, one
/// between that and 0 taken as 0.
const MAX_LINK_DELAY_NS: i64 = 10_000_000;
const MIN_LINK_DELAY_NS: i64 = -1_000_000;
/// Answers (t3, t4) kept for the rate ratio, and the least span of t4
/// over which it is measured.
const RATE_PAIRS: usize = 16;
const RATE_MIN_SPAN_NS: i64 = 1_000_000_000;
const RATE_GAP_NS: i64 = 125_000_000;
/// A ratio further than this from 1 (1000 ppm) is not a clock's: the
/// pairs are dropped and the ratio taken as 1 again.
const RATE_LIMIT: f64 = 1e-3;
/// Answers to others' requests waiting for their Pdelay_Resp to leave, at
/// most; and the rate they are given at: 256 a second, 64 at once, for
/// every requester together (on a link there is one peer; more come only
/// through a bridge that is not PTP-aware, 11.4.3).
const ANSWERS_WAITING: usize = 16;
const ANSWER_RATE: i64 = 256;
const ANSWER_BURST: i64 = 64;

/// What the peer delay mechanism has measured and counted, in
/// [`crate::ordinary_clock::ClockStatus::peer_delay`]; more fields may
/// come.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct PeerDelayStatus {
    /// The mechanism the port uses. With [`DelayMechanism::E2E`] the
    /// rest is zero but [`PeerDelayStatus::other_mechanism`].
    pub mechanism: DelayMechanism,
    /// portDS.logMinPdelayReqInterval: requests go every 2^this seconds.
    pub log_min_pdelay_req_interval: i8,
    /// The link delay to the peer, ns, once measured (the smallest of the
    /// last 16 within 128 s). `None` while answers are held or a new peer
    /// is not measured yet; portDS.meanLinkDelay then gives the delay the
    /// follower still uses.
    pub mean_link_delay_ns: Option<i64>,
    /// The last link delay measured, as it came out, before the filter:
    /// below zero when the stamps' errors were larger than the link's
    /// delay (it is then used as 0).
    pub last_link_delay_ns: Option<i64>,
    /// Link delays that came out below zero, down to −1 ms, and were used
    /// as 0. A few are the noise of software stamps on a short link; many
    /// say that stamps on one side are late or early.
    pub negative_link_delays: u64,
    /// `neighborRateRatio`, when measured: the peer's clock rate over this
    /// one's. `None` while it is taken as 1.
    pub neighbor_rate_ratio: Option<f64>,
    /// The port that answered last.
    pub peer: Option<PortIdentity>,
    /// Pdelay_Reqs sent.
    pub requests_sent: u64,
    /// Answers whose link delay was used.
    pub responses_used: u64,
    /// Requests with no complete answer within 1 s (no Pdelay_Resp, or a
    /// two-step one with no Pdelay_Resp_Follow_Up).
    pub responses_missing: u64,
    /// Answers not used: late, not matching their request, or a link
    /// delay over 10 ms or under -1 ms.
    pub responses_refused: u64,
    /// Requests answered by more than one port (11.4.3 c), not used.
    /// Each also empties the link delay filter and holds answers back
    /// ([`PeerDelayStatus::clean_rounds_needed`]).
    pub multiple_responders: u64,
    /// Complete answers from one port not used because a request was
    /// answered by more than one port within the last 16 answered.
    pub rounds_held: u64,
    /// Requests still to be answered by one port only, in a row, before
    /// an answer is used again: 16 after a second responder, 0 otherwise.
    pub clean_rounds_needed: u32,
    /// Others' Pdelay_Reqs answered.
    pub requests_answered: u64,
    /// Others' Pdelay_Reqs not answered for their rate (past 256 a second,
    /// 64 at once).
    pub requests_refused: u64,
    /// Messages of the other mechanism heard and ignored: Delay_Reqs on a
    /// P2P port, Pdelay messages on an E2E port. A rising count says a
    /// device on the link uses the other mechanism, which cannot work
    /// across one link.
    pub other_mechanism: u64,
}

/// A Pdelay_Resp as it came.
#[derive(Debug, Clone, Copy)]
struct Response {
    from: PortIdentity,
    t4: i64,
    two_step: bool,
    request_receipt_ns: i64,
    /// correctionField, scaled by 2^16.
    correction: i64,
}

/// A Pdelay_Resp_Follow_Up as it came.
#[derive(Debug, Clone, Copy)]
struct FollowUp {
    from: PortIdentity,
    response_origin_ns: i64,
    correction: i64,
}

/// One request of this port's and what has come back for it.
#[derive(Debug, Clone, Copy)]
struct Round {
    sequence: u16,
    /// When it was handed to be sent (local).
    asked_ns: i64,
    /// When it left (t1, local), once reported.
    t1: Option<i64>,
    response: Option<Response>,
    follow_up: Option<FollowUp>,
    /// A second port answered.
    multiple: bool,
    /// All the answer needs is here, waiting for the response window to
    /// end before it is used ([`PeerDelay::settle`]).
    ready: bool,
    /// Used, held, or refused (a second port's answer included): nothing
    /// more is done with it.
    done: bool,
}

/// An answer to another port's request, waiting for its Pdelay_Resp to
/// leave so that its follow-up can say when.
#[derive(Debug, Clone, Copy)]
struct Answer {
    sequence: u16,
    requester: PortIdentity,
    /// The request's correctionField, for the follow-up.
    correction: i64,
    /// The map t2 was read through, used for t3 too.
    timescale: ClockModel,
    at_ns: i64,
}

/// The peer delay mechanism of one port.
#[derive(Debug)]
pub(crate) struct PeerDelay {
    mechanism: DelayMechanism,
    log_interval: i8,
    domain: u8,
    identity: PortIdentity,
    next_request_ns: Option<i64>,
    sequence: u16,
    round: Option<Round>,
    delays: VecDeque<(i64, i64)>,
    link_delay_ns: Option<i64>,
    last_link_delay_ns: Option<i64>,
    /// (t3 on the peer's clock, t4 on this one) of successive answers of
    /// `rate_peer`.
    rate_pairs: VecDeque<(i64, i64)>,
    rate_peer: Option<PortIdentity>,
    neighbor_rate_ratio: Option<f64>,
    peer: Option<PortIdentity>,
    /// The port that last answered a request alone, its answer used or
    /// held.
    last_responder: Option<PortIdentity>,
    /// When (the request's local time) a request was last answered by
    /// more than one port.
    multiple_at: Option<i64>,
    /// The link delays kept were dropped (another link, or one not
    /// known), for the follower to drop its own: taken once.
    forgotten: bool,
    answers: VecDeque<Answer>,
    bucket: Option<Bucket>,
    /// A link delay measured and not yet taken ([`PeerDelay::take_measurement`]).
    measured: Option<(i64, i64)>,
    status: PeerDelayStatus,
}

impl PeerDelay {
    /// This port's identity from now on (after a new clock identity was
    /// taken).
    pub(crate) fn set_identity(&mut self, identity: PortIdentity) {
        self.identity = identity;
    }

    pub(crate) fn new(
        mechanism: DelayMechanism,
        log_interval: i8,
        domain: u8,
        identity: PortIdentity,
    ) -> Self {
        // Held to its profile's range by `ClockConfig`; here only to what
        // the arithmetic takes (ST 2059-2's fastest, IEEE 1588's slowest).
        let log_interval = log_interval.clamp(-7, 5);
        PeerDelay {
            mechanism,
            log_interval,
            domain,
            identity,
            next_request_ns: None,
            sequence: 0,
            round: None,
            delays: VecDeque::with_capacity(DELAY_WINDOW + 1),
            link_delay_ns: None,
            last_link_delay_ns: None,
            rate_pairs: VecDeque::with_capacity(RATE_PAIRS + 1),
            rate_peer: None,
            neighbor_rate_ratio: None,
            peer: None,
            last_responder: None,
            multiple_at: None,
            forgotten: false,
            answers: VecDeque::with_capacity(ANSWERS_WAITING),
            bucket: None,
            measured: None,
            status: PeerDelayStatus {
                mechanism,
                log_min_pdelay_req_interval: log_interval,
                mean_link_delay_ns: None,
                last_link_delay_ns: None,
                negative_link_delays: 0,
                neighbor_rate_ratio: None,
                peer: None,
                requests_sent: 0,
                responses_used: 0,
                responses_missing: 0,
                responses_refused: 0,
                multiple_responders: 0,
                rounds_held: 0,
                clean_rounds_needed: 0,
                requests_answered: 0,
                requests_refused: 0,
                other_mechanism: 0,
            },
        }
    }

    pub(crate) fn mechanism(&self) -> DelayMechanism {
        self.mechanism
    }

    pub(crate) fn log_interval(&self) -> i8 {
        self.log_interval
    }

    fn interval_ns(&self) -> i64 {
        crate::ordinary_clock::log_interval_ns(self.log_interval)
    }

    /// The link delay to give (portDS.meanLinkDelay), once measured.
    pub(crate) fn link_delay_ns(&self) -> Option<i64> {
        self.link_delay_ns
    }

    /// The port that answered last: the peer.
    pub(crate) fn peer(&self) -> Option<PortIdentity> {
        self.peer
    }

    /// The requester of the answer `sequence` waiting to leave.
    pub(crate) fn requester_of(&self, sequence: u16) -> Option<PortIdentity> {
        self.answers
            .iter()
            .rev()
            .find(|a| a.sequence == sequence)
            .map(|a| a.requester)
    }

    pub(crate) fn status(&self) -> PeerDelayStatus {
        PeerDelayStatus {
            mean_link_delay_ns: self.link_delay_ns,
            last_link_delay_ns: self.last_link_delay_ns,
            neighbor_rate_ratio: self.neighbor_rate_ratio,
            peer: self.peer,
            ..self.status
        }
    }

    /// A message of the other mechanism, ignored.
    pub(crate) fn other_mechanism(&mut self) {
        self.status.other_mechanism += 1;
    }

    /// The last link delay measured and its request's departure (local),
    /// once.
    pub(crate) fn take_measurement(&mut self) -> Option<(i64, i64)> {
        self.measured.take()
    }

    /// When the next Pdelay_Req is due, local time.
    pub(crate) fn request_due_ns(&self) -> Option<i64> {
        self.next_request_ns
    }

    /// A Pdelay_Req to send when one is due, with its sequenceId (a P2P
    /// port only). The round before it, if no answer was used, is counted
    /// missing.
    pub(crate) fn poll(&mut self, now_ns: i64) -> Option<(Vec<u8>, u16)> {
        if self.mechanism != DelayMechanism::P2P {
            return None;
        }
        self.settle_due(now_ns);
        if let Some(round) = &self.round {
            if !round.done && now_ns.saturating_sub(round.asked_ns) > RESPONSE_WINDOW_NS {
                self.status.responses_missing += 1;
                self.round = None;
            }
        }
        if self.next_request_ns.is_some_and(|due| now_ns < due) {
            return None;
        }
        // The next request goes: the last one's answer, if complete, is
        // used now.
        self.settle();
        if self.round.as_ref().is_some_and(|r| !r.done) {
            // Still unanswered from the last one: counted as missing now.
            self.status.responses_missing += 1;
        }
        // Exactly the interval: its mean is never under 0.9 of it
        // (9.5.13.2).
        let interval = self.interval_ns();
        self.next_request_ns = Some(match self.next_request_ns {
            // On schedule, not drifting by the poll's lateness, unless a
            // whole interval was missed (a sleep).
            Some(due) if now_ns.saturating_sub(due) < interval => due + interval,
            _ => now_ns + interval,
        });
        self.sequence = self.sequence.wrapping_add(1);
        self.round = Some(Round {
            sequence: self.sequence,
            asked_ns: now_ns,
            t1: None,
            response: None,
            follow_up: None,
            multiple: false,
            ready: false,
            done: false,
        });
        let header = Header {
            message_type: ptp::PDELAY_REQ,
            domain: self.domain,
            flags: 0,
            correction: 0,
            source: self.identity,
            sequence_id: self.sequence,
            log_interval: 0x7f,
        };
        let bytes = ptp::write(&header, &Message::PdelayReq { origin_ns: 0 })?;
        Some((bytes, self.sequence))
    }

    /// Reports when the Pdelay_Req `sequence` left (t1, local).
    pub(crate) fn request_sent(&mut self, sequence: u16, t1: i64) {
        self.status.requests_sent += 1;
        if let Some(round) = self.round.as_mut().filter(|r| r.sequence == sequence) {
            round.t1 = Some(t1);
        }
        self.complete();
    }

    /// The current round, if `header` answers it: this port's request, of
    /// its sequenceId, in time. An answer to another port is ignored; one
    /// to this port that matches no request in time is refused.
    fn round_for(
        &mut self,
        header: &Header,
        requesting: PortIdentity,
        at_ns: i64,
    ) -> Option<&mut Round> {
        if requesting != self.identity {
            return None;
        }
        let fits = self.round.as_ref().is_some_and(|r| {
            r.sequence == header.sequence_id
                && (0..=RESPONSE_WINDOW_NS).contains(&at_ns.saturating_sub(r.asked_ns))
        });
        if !fits {
            self.status.responses_refused += 1;
            return None;
        }
        self.round.as_mut()
    }

    /// A Pdelay_Resp arrived at `t4` (local).
    pub(crate) fn handle_resp(
        &mut self,
        header: &Header,
        request_receipt_ns: i64,
        requesting: PortIdentity,
        t4: i64,
    ) {
        if self.mechanism != DelayMechanism::P2P {
            self.status.other_mechanism += 1;
            return;
        }
        let response = Response {
            from: header.source,
            t4,
            two_step: header.two_step(),
            request_receipt_ns,
            correction: header.correction,
        };
        let Some(round) = self.round_for(header, requesting, t4) else {
            return;
        };
        let other = round.response.is_some_and(|r| r.from != header.source)
            || round.follow_up.is_some_and(|f| f.from != header.source);
        if other {
            self.second_responder();
            return;
        }
        if round.response.is_some() {
            // A copy of the one already here.
            return;
        }
        round.response = Some(response);
        self.complete();
    }

    /// A second port answered the current round: it is not used; the
    /// delays kept go, since which link they were of is not known; and
    /// none is used until one port alone has answered a while.
    fn second_responder(&mut self) {
        let Some(round) = self.round.as_mut() else {
            return;
        };
        if round.multiple {
            return;
        }
        round.multiple = true;
        round.done = true;
        self.multiple_at = Some(round.asked_ns);
        self.status.multiple_responders += 1;
        self.forget_delays();
        self.status.clean_rounds_needed = CLEAN_ROUNDS_AFTER_MULTIPLE;
    }

    fn forget_delays(&mut self) {
        self.delays.clear();
        self.link_delay_ns = None;
        self.forgotten = true;
    }

    /// Whether the link delays kept were dropped since this was last
    /// asked: the follower's own are then of a link not known either.
    pub(crate) fn take_forgotten(&mut self) -> bool {
        std::mem::take(&mut self.forgotten)
    }

    /// A Pdelay_Resp_Follow_Up arrived.
    pub(crate) fn handle_follow_up(
        &mut self,
        header: &Header,
        response_origin_ns: i64,
        requesting: PortIdentity,
        at_ns: i64,
    ) {
        if self.mechanism != DelayMechanism::P2P {
            self.status.other_mechanism += 1;
            return;
        }
        let Some(round) = self.round_for(header, requesting, at_ns) else {
            return;
        };
        let other = round.response.is_some_and(|r| r.from != header.source)
            || round.follow_up.is_some_and(|f| f.from != header.source);
        if other {
            // Another port's, even if its Pdelay_Resp was lost.
            self.second_responder();
            return;
        }
        if round.follow_up.is_some() {
            // A copy.
            return;
        }
        round.follow_up = Some(FollowUp {
            from: header.source,
            response_origin_ns,
            correction: header.correction,
        });
        self.complete();
    }

    /// Marks the round ready once it has all it needs; it is used when
    /// its response window ends ([`PeerDelay::settle`]).
    fn complete(&mut self) {
        let Some(round) = self.round.as_mut() else {
            return;
        };
        if round.done || round.multiple || round.ready {
            return;
        }
        let (Some(_), Some(response)) = (round.t1, round.response) else {
            return;
        };
        if response.two_step && round.follow_up.is_none_or(|f| f.from != response.from) {
            return;
        }
        round.ready = true;
    }

    /// Settles the round if its response window is over at `now_ns`.
    pub(crate) fn settle_due(&mut self, now_ns: i64) {
        let window_over = self
            .round
            .as_ref()
            .is_some_and(|r| now_ns.saturating_sub(r.asked_ns) >= RESPONSE_WINDOW_NS);
        if window_over {
            self.settle();
        }
    }

    /// Uses a ready round, its window over (or the next request going):
    /// computes the link delay, unless a second port answered meanwhile
    /// (then it is already done), or answers are held after one did
    /// ([`CLEAN_ROUNDS_AFTER_MULTIPLE`]).
    fn settle(&mut self) {
        let Some(round) = self.round.as_mut() else {
            return;
        };
        if round.done || round.multiple || !round.ready {
            return;
        }
        let (Some(t1), Some(response)) = (round.t1, round.response) else {
            return;
        };
        // Another port than the last to answer alone: another link. The
        // delays kept were of the old one; and while answers are held
        // after a second responder, the count of rounds with one responder
        // starts again (a second responder heard alone now and then is
        // still a second responder). A change soon after a second
        // responder was heard (MULTIPLE_REMEMBERED_INTERVALS) starts a hold
        // too, the last one over: it is likely that responder alone.
        let asked = round.asked_ns;
        if self
            .last_responder
            .is_some_and(|last| last != response.from)
        {
            let remembered = self
                .interval_ns()
                .saturating_mul(MULTIPLE_REMEMBERED_INTERVALS);
            let recent = self
                .multiple_at
                .is_some_and(|at| asked.saturating_sub(at) <= remembered);
            self.forget_delays();
            if self.status.clean_rounds_needed > 0 || recent {
                self.status.clean_rounds_needed = CLEAN_ROUNDS_AFTER_MULTIPLE;
            }
        }
        self.last_responder = Some(response.from);
        let Some(round) = self.round.as_mut() else {
            return;
        };
        if self.status.clean_rounds_needed > 0 {
            round.done = true;
            self.status.clean_rounds_needed -= 1;
            self.status.rounds_held += 1;
            return;
        }
        // Scaled nanoseconds (2^-16 ns), as the correction fields carry.
        let (turnaround, t3) = if response.two_step {
            let Some(follow_up) = round.follow_up.filter(|f| f.from == response.from) else {
                return;
            };
            let stamps = i128::from(
                follow_up
                    .response_origin_ns
                    .saturating_sub(response.request_receipt_ns),
            ) << 16;
            let turnaround =
                stamps + i128::from(response.correction) + i128::from(follow_up.correction);
            // t3 itself, for the rate ratio, only from option B (both
            // stamps given).
            let t3 = (follow_up.response_origin_ns != 0 && response.request_receipt_ns != 0).then(
                || {
                    follow_up
                        .response_origin_ns
                        .saturating_add(follow_up.correction >> 16)
                },
            );
            (turnaround, t3)
        } else {
            (i128::from(response.correction), None)
        };
        round.done = true;
        let peer = response.from;
        let t4 = response.t4;
        self.peer = Some(peer);
        if let Some(t3) = t3 {
            self.rate_pair(peer, t3, t4);
        } else {
            self.forget_rate();
        }
        let ratio = self.neighbor_rate_ratio.unwrap_or(1.0);
        // The turnaround was timed on the peer's clock: on this one's it
        // is that over the ratio (16.10.2: the peer's frequency over this
        // one's).
        let turnaround_ns = turnaround as f64 / 65_536.0 / ratio;
        let delay = ((t4.saturating_sub(t1)) as f64 - turnaround_ns) / 2.0;
        if !delay.is_finite()
            || !(MIN_LINK_DELAY_NS as f64..=MAX_LINK_DELAY_NS as f64).contains(&delay)
        {
            self.status.responses_refused += 1;
            return;
        }
        let measured = delay.round() as i64;
        self.status.responses_used += 1;
        self.last_link_delay_ns = Some(measured);
        if measured < 0 {
            self.status.negative_link_delays += 1;
        }
        // No link has less than none.
        let delay = measured.max(0);
        self.delays.push_back((t1, delay));
        while self.delays.len() > DELAY_WINDOW
            || self
                .delays
                .front()
                .is_some_and(|&(at, _)| t1.saturating_sub(at) > DELAY_KEPT_NS)
        {
            self.delays.pop_front();
        }
        self.link_delay_ns = self.delays.iter().map(|&(_, d)| d).min();
        self.measured = Some((t1, delay));
    }

    fn forget_rate(&mut self) {
        self.rate_pairs.clear();
        self.rate_peer = None;
        self.neighbor_rate_ratio = None;
    }

    /// One more (t3, t4) of `peer`: the ratio over the pairs kept
    /// (equation 7, with N the pairs kept less one).
    fn rate_pair(&mut self, peer: PortIdentity, t3: i64, t4: i64) {
        let goes_on = self.rate_peer == Some(peer)
            && self
                .rate_pairs
                .back()
                .is_some_and(|&(last3, last4)| t3 > last3 && t4 > last4);
        if !goes_on {
            self.forget_rate();
            self.rate_peer = Some(peer);
        }
        // At more than eight a second the last takes the place of the one
        // before it until they are that far apart, so that the pairs kept
        // always come to span RATE_MIN_SPAN_NS.
        let kept = self.rate_pairs.len();
        if kept >= 2 && self.rate_pairs[kept - 1].1 - self.rate_pairs[kept - 2].1 < RATE_GAP_NS {
            self.rate_pairs.pop_back();
        }
        self.rate_pairs.push_back((t3, t4));
        if self.rate_pairs.len() > RATE_PAIRS {
            self.rate_pairs.pop_front();
        }
        let (Some(&(first3, first4)), Some(&(last3, last4))) =
            (self.rate_pairs.front(), self.rate_pairs.back())
        else {
            return;
        };
        let span = last4 - first4;
        if span < RATE_MIN_SPAN_NS {
            return;
        }
        let ratio = (last3 - first3) as f64 / span as f64;
        if (ratio - 1.0).abs() > RATE_LIMIT {
            // A step of the peer's timescale, not a rate.
            self.forget_rate();
            self.rate_peer = Some(peer);
            self.rate_pairs.push_back((t3, t4));
            return;
        }
        self.neighbor_rate_ratio = Some(ratio);
    }

    /// Answers another port's Pdelay_Req that arrived at `t2` (local): a
    /// two-step Pdelay_Resp (option B), with its sequenceId, or nothing
    /// past the rate. `timescale` maps local time to this clock's time,
    /// for t2 now and t3 when [`PeerDelay::response_sent`] is called.
    pub(crate) fn answer(
        &mut self,
        header: &Header,
        t2: i64,
        timescale: ClockModel,
    ) -> Option<(Vec<u8>, u16)> {
        if self.mechanism != DelayMechanism::P2P {
            self.status.other_mechanism += 1;
            return None;
        }
        let bucket = self
            .bucket
            .get_or_insert_with(|| Bucket::full(ANSWER_BURST, t2));
        if !bucket.ready(ANSWER_RATE, ANSWER_BURST, t2) {
            self.status.requests_refused += 1;
            return None;
        }
        bucket.take();
        while self
            .answers
            .front()
            .is_some_and(|a| t2.saturating_sub(a.at_ns) > RESPONSE_WINDOW_NS)
            || self.answers.len() >= ANSWERS_WAITING
        {
            self.answers.pop_front();
        }
        self.answers.push_back(Answer {
            sequence: header.sequence_id,
            requester: header.source,
            correction: header.correction,
            timescale,
            at_ns: t2,
        });
        let reply = Header {
            message_type: ptp::PDELAY_RESP,
            // Copied from the request (11.4.2 c 6), which is this
            // clock's, as only those are handled.
            domain: header.domain,
            flags: ptp::FLAG_TWO_STEP,
            correction: 0,
            source: self.identity,
            sequence_id: header.sequence_id,
            log_interval: 0x7f,
        };
        let message = Message::PdelayResp {
            request_receipt_ns: timescale.ptp_ns(t2),
            requesting: header.source,
        };
        self.status.requests_answered += 1;
        ptp::write(&reply, &message).map(|bytes| (bytes, header.sequence_id))
    }

    /// The Pdelay_Resp `sequence` left at `t3` (local): its
    /// Pdelay_Resp_Follow_Up.
    pub(crate) fn response_sent(&mut self, sequence: u16, t3: i64) -> Option<Vec<u8>> {
        let index = self.answers.iter().rposition(|a| a.sequence == sequence)?;
        let answer = self.answers.remove(index)?;
        let header = Header {
            message_type: ptp::PDELAY_RESP_FOLLOW_UP,
            domain: self.domain,
            flags: 0,
            correction: answer.correction,
            source: self.identity,
            sequence_id: sequence,
            log_interval: 0x7f,
        };
        let message = Message::PdelayRespFollowUp {
            response_origin_ns: answer.timescale.ptp_ns(t3),
            requesting: answer.requester,
        };
        ptp::write(&header, &message)
    }

    /// After a sleep: what was measured before may be stale, and the next
    /// request goes at once.
    pub(crate) fn resumed(&mut self) {
        self.round = None;
        self.next_request_ns = None;
        self.delays.clear();
        self.link_delay_ns = None;
        self.forget_rate();
        self.answers.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream_proto::ptp::ClockIdentity;

    fn port(last: u8) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        }
    }

    const DOMAIN: u8 = 110;
    const SECOND: i64 = 1_000_000_000;

    fn parse(bytes: &[u8]) -> (Header, Message) {
        ptp::parse(bytes).expect("parses")
    }

    /// Two ports, A requesting and B answering, `delay` apart, B's clock
    /// `ppm` fast and `offset` ahead, B's turnaround `turnaround`: the link
    /// delay A measures.
    fn exchange(
        a: &mut PeerDelay,
        b: &mut PeerDelay,
        at: i64,
        delay: i64,
        ppm: f64,
        turnaround: i64,
    ) -> Option<i64> {
        // B's local clock runs at (1 + ppm) of A's.
        let b_local = |t: i64| (t as f64 * (1.0 + ppm * 1e-6)) as i64;
        let b_time = ClockModel::fixed(0, 7 * SECOND);
        let (request, sequence) = a.poll(at)?;
        a.request_sent(sequence, at);
        let (req_header, _) = parse(&request);
        let t2 = b_local(at + delay);
        let (resp, resp_sequence) = b.answer(&req_header, t2, b_time)?;
        assert_eq!(resp_sequence, sequence);
        let t3_a = at + delay + turnaround;
        let follow = b.response_sent(resp_sequence, b_local(t3_a))?;
        let (h, m) = parse(&resp);
        let Message::PdelayResp {
            request_receipt_ns,
            requesting,
        } = m
        else {
            panic!("{m:?}")
        };
        a.handle_resp(&h, request_receipt_ns, requesting, t3_a + delay);
        let (h, m) = parse(&follow);
        let Message::PdelayRespFollowUp {
            response_origin_ns,
            requesting,
        } = m
        else {
            panic!("{m:?}")
        };
        a.handle_follow_up(&h, response_origin_ns, requesting, t3_a + delay + 10_000);
        // Used once the response window is over.
        assert_eq!(a.take_measurement(), None);
        a.settle_due(at + RESPONSE_WINDOW_NS);
        a.take_measurement().map(|(_, d)| d)
    }

    fn pair() -> (PeerDelay, PeerDelay) {
        (
            PeerDelay::new(DelayMechanism::P2P, 0, DOMAIN, port(1)),
            PeerDelay::new(DelayMechanism::P2P, 0, DOMAIN, port(2)),
        )
    }

    /// IEEE 1588-2019 11.4.2 c) and d) 4): a two-step answer of option B
    /// gives the link delay exactly, whatever the peer's clock reads.
    #[test]
    fn a_two_step_answer_gives_the_link_delay() {
        let (mut a, mut b) = pair();
        let d = exchange(&mut a, &mut b, 100 * SECOND, 1_234, 0.0, 250_000);
        assert_eq!(d, Some(1_234));
        assert_eq!(a.link_delay_ns(), Some(1_234));
        assert_eq!(a.peer(), Some(port(2)));
        let status = a.status();
        assert_eq!(status.requests_sent, 1);
        assert_eq!(status.responses_used, 1);
        assert_eq!(b.status().requests_answered, 1);
    }

    /// The answer copies what 11.4.2 c) says it copies, is two-step, and
    /// its follow-up carries the request's correction.
    #[test]
    fn the_answer_copies_sequence_domain_requester_and_correction() {
        let (_, mut b) = pair();
        let request = Header {
            message_type: ptp::PDELAY_REQ,
            domain: DOMAIN,
            flags: 0,
            correction: 0x1234_5678,
            source: port(9),
            sequence_id: 0xabcd,
            log_interval: 0x7f,
        };
        let timescale = ClockModel::fixed(0, 50 * SECOND);
        let (resp, sequence) = b.answer(&request, 1_000, timescale).unwrap();
        let (h, m) = parse(&resp);
        assert_eq!(h.message_type, ptp::PDELAY_RESP);
        assert_eq!(h.sequence_id, 0xabcd);
        assert_eq!(h.domain, DOMAIN);
        assert!(h.two_step());
        assert_eq!(h.correction, 0);
        assert_eq!(h.source, port(2));
        assert_eq!(h.log_interval, 0x7f);
        assert_eq!(
            m,
            Message::PdelayResp {
                request_receipt_ns: 50 * SECOND + 1_000,
                requesting: port(9)
            }
        );
        let follow = b.response_sent(sequence, 3_000).unwrap();
        let (h, m) = parse(&follow);
        assert_eq!(h.message_type, ptp::PDELAY_RESP_FOLLOW_UP);
        assert_eq!(h.sequence_id, 0xabcd);
        assert_eq!(h.correction, 0x1234_5678);
        assert_eq!(
            m,
            Message::PdelayRespFollowUp {
                response_origin_ns: 50 * SECOND + 3_000,
                requesting: port(9)
            }
        );
        // Sent once only.
        assert!(b.response_sent(sequence, 3_000).is_none());
    }

    /// 11.4.2 d) 3): a one-step answer's turnaround is its correction.
    #[test]
    fn a_one_step_answer_is_read_from_its_correction() {
        let (mut a, _) = pair();
        let (request, sequence) = a.poll(0).unwrap();
        a.request_sent(sequence, 10);
        let (req, _) = parse(&request);
        let header = Header {
            message_type: ptp::PDELAY_RESP,
            flags: 0,
            correction: 40_000 << 16,
            source: port(3),
            ..req
        };
        a.handle_resp(&header, 0, port(1), 10 + 40_000 + 2 * 900);
        a.settle_due(SECOND);
        assert_eq!(a.take_measurement(), Some((10, 900)));
        assert_eq!(a.status().neighbor_rate_ratio, None);
    }

    /// 11.4.2 c) 7) option A: stamps 0, the turnaround in the
    /// follow-up's correction.
    #[test]
    fn an_option_a_answer_is_read_from_its_correction() {
        let (mut a, _) = pair();
        let (request, sequence) = a.poll(0).unwrap();
        let (req, _) = parse(&request);
        let resp = Header {
            message_type: ptp::PDELAY_RESP,
            flags: ptp::FLAG_TWO_STEP,
            correction: 0,
            source: port(3),
            ..req
        };
        let follow = Header {
            message_type: ptp::PDELAY_RESP_FOLLOW_UP,
            flags: 0,
            correction: (30_000 << 16) + 0x8000,
            ..resp
        };
        // The follow-up first, then the response, then t1: any order.
        a.handle_follow_up(&follow, 0, port(1), 60_000);
        a.handle_resp(&resp, 0, port(1), 50_000);
        assert_eq!(a.take_measurement(), None);
        a.request_sent(sequence, 10_000);
        a.settle_due(SECOND);
        // ((50000 - 10000) - 30000.5) / 2 = 4999.75
        assert_eq!(a.take_measurement(), Some((10_000, 5_000)));
    }

    /// 16.10.2 NOTE 7: the ratio from successive answers, and the
    /// turnaround brought onto this clock's rate with it. A peer 100 ppm
    /// fast and a 10 ms turnaround (500 ns of difference halved) are
    /// measured within a nanosecond once the ratio is known.
    #[test]
    fn the_neighbor_rate_ratio_corrects_the_turnaround() {
        let (mut a, mut b) = pair();
        let first = exchange(&mut a, &mut b, 10 * SECOND, 5_000, 100.0, 10_000_000).unwrap();
        // Without a ratio: off by half the turnaround's 100 ppm.
        assert!((first - 4_500).abs() <= 2, "{first}");
        let mut last = 0;
        for n in 1..6 {
            last = exchange(&mut a, &mut b, (10 + n) * SECOND, 5_000, 100.0, 10_000_000).unwrap();
        }
        assert!((last - 5_000).abs() <= 1, "{last}");
        let ratio = a.status().neighbor_rate_ratio.unwrap();
        assert!((ratio - 1.0001).abs() < 1e-8, "{ratio}");
        // The filter keeps the smallest: the first.
        assert_eq!(a.link_delay_ns(), Some(first.min(last)));
    }

    /// 11.4.3 c): a request answered by two ports is not used.
    #[test]
    fn a_request_answered_by_two_ports_is_not_used() {
        let (mut a, _) = pair();
        let (request, sequence) = a.poll(0).unwrap();
        a.request_sent(sequence, 0);
        let (req, _) = parse(&request);
        for from in [3, 4] {
            let header = Header {
                message_type: ptp::PDELAY_RESP,
                flags: ptp::FLAG_TWO_STEP,
                correction: 0,
                source: port(from),
                ..req
            };
            a.handle_resp(&header, 5, port(1), 3_000);
        }
        let follow = Header {
            message_type: ptp::PDELAY_RESP_FOLLOW_UP,
            flags: 0,
            correction: 0,
            source: port(3),
            ..req
        };
        a.handle_follow_up(&follow, 10, port(1), 4_000);
        assert_eq!(a.take_measurement(), None);
        assert_eq!(a.status().multiple_responders, 1);
    }

    /// A Pdelay_Resp to this port's request `req` from `from`: one-step with
    /// the turnaround `correction_ns` in it, or two-step (option B) with
    /// t2 `t2` and a correction of `correction_ns`.
    fn resp_from(req: &Header, from: u8, two_step: bool, correction_ns: i64) -> Header {
        Header {
            message_type: ptp::PDELAY_RESP,
            flags: if two_step { ptp::FLAG_TWO_STEP } else { 0 },
            correction: correction_ns << 16,
            source: port(from),
            ..*req
        }
    }

    fn follow_from(req: &Header, from: u8, correction_ns: i64) -> Header {
        Header {
            message_type: ptp::PDELAY_RESP_FOLLOW_UP,
            flags: 0,
            correction: correction_ns << 16,
            source: port(from),
            ..*req
        }
    }

    /// 11.4.3 c): two one-step responders. The first one's answer is
    /// complete on arrival, but is held to the end of the window, and the
    /// second's within it keeps the round from use.
    #[test]
    fn two_one_step_responders_are_not_used() {
        let (mut a, _) = pair();
        let (request, sequence) = a.poll(0).unwrap();
        a.request_sent(sequence, 0);
        let (req, _) = parse(&request);
        a.handle_resp(&resp_from(&req, 3, false, 10_000), 0, port(1), 12_000);
        a.handle_resp(&resp_from(&req, 4, false, 10_000), 0, port(1), 900_000_000);
        a.settle_due(SECOND);
        assert_eq!(a.take_measurement(), None);
        let status = a.status();
        assert_eq!((status.multiple_responders, status.responses_used), (1, 0));
        assert_eq!(status.responses_missing, 0, "answered, not missing");
        assert_eq!(status.clean_rounds_needed, CLEAN_ROUNDS_AFTER_MULTIPLE);
    }

    /// A two-step answer complete (Pdelay_Resp and its follow-up), then a
    /// second port's Pdelay_Resp to the same request: not used.
    #[test]
    fn a_second_answer_after_the_follow_up_keeps_the_round_from_use() {
        let (mut a, _) = pair();
        let (request, sequence) = a.poll(0).unwrap();
        a.request_sent(sequence, 0);
        let (req, _) = parse(&request);
        a.handle_resp(&resp_from(&req, 3, true, 0), 1_000, port(1), 12_000);
        a.handle_follow_up(&follow_from(&req, 3, 0), 11_000, port(1), 13_000);
        a.handle_resp(&resp_from(&req, 4, true, 0), 1_000, port(1), 500_000_000);
        // The next request goes, ending the window: the round is not used.
        assert!(a.poll(SECOND).is_some());
        assert_eq!(a.take_measurement(), None);
        assert_eq!(a.status().multiple_responders, 1);
        assert_eq!(a.status().responses_used, 0);
    }

    /// One request at `at`, answered one-step (no turnaround) by each of
    /// `answers` (port, link delay) in turn; what is used once its window
    /// is over.
    fn one_round(a: &mut PeerDelay, at: i64, answers: &[(u8, i64)]) -> Option<i64> {
        let (request, sequence) = a.poll(at).expect("due");
        // An answer of the round before is out by now.
        a.take_measurement();
        a.request_sent(sequence, at);
        let (req, _) = parse(&request);
        for &(from, delay) in answers {
            a.handle_resp(&resp_from(&req, from, false, 0), 0, port(1), at + 2 * delay);
        }
        a.settle_due(at + RESPONSE_WINDOW_NS);
        a.take_measurement().map(|(_, d)| d)
    }

    /// Polled as the service polls, every few milliseconds: a complete
    /// answer is not used before its window ends, so a second responder's
    /// answer late in the window still keeps it from use. One-step, and
    /// two-step with its Follow_Up in.
    #[test]
    fn polls_within_the_window_do_not_use_an_answer_early() {
        for two_step in [false, true] {
            let (mut a, _) = pair();
            let (request, sequence) = a.poll(0).unwrap();
            a.request_sent(sequence, 0);
            let (req, _) = parse(&request);
            a.handle_resp(&resp_from(&req, 3, two_step, 0), 0, port(1), 2_000);
            if two_step {
                a.handle_follow_up(&follow_from(&req, 3, 0), 0, port(1), 3_000);
            }
            let mut now = 5_000_000;
            while now < 900_000_000 {
                assert!(a.poll(now).is_none());
                assert_eq!(a.take_measurement(), None, "used at {now} ns");
                now += 5_000_000;
            }
            a.handle_resp(&resp_from(&req, 4, two_step, 0), 0, port(1), now);
            while now <= SECOND {
                let _ = a.poll(now);
                assert_eq!(a.take_measurement(), None, "two_step {two_step}");
                now += 5_000_000;
            }
            assert_eq!(a.status().multiple_responders, 1);
            assert_eq!(a.status().responses_used, 0);
        }
    }

    /// A second port heard only by its Pdelay_Resp_Follow_Up (its
    /// Pdelay_Resp lost) is a second responder, the follow-up first or
    /// last.
    #[test]
    fn a_second_port_heard_only_by_its_follow_up_is_a_second_responder() {
        for follow_up_first in [false, true] {
            let (mut a, _) = pair();
            let (request, sequence) = a.poll(0).unwrap();
            a.request_sent(sequence, 0);
            let (req, _) = parse(&request);
            if follow_up_first {
                a.handle_follow_up(&follow_from(&req, 4, 0), 1, port(1), 1_000);
            }
            a.handle_resp(&resp_from(&req, 3, true, 0), 1, port(1), 2_000);
            a.handle_follow_up(&follow_from(&req, 3, 0), 1, port(1), 3_000);
            if !follow_up_first {
                a.handle_follow_up(&follow_from(&req, 4, 0), 1, port(1), 4_000);
            }
            a.settle_due(SECOND);
            assert_eq!(a.take_measurement(), None);
            assert_eq!(a.status().multiple_responders, 1, "first {follow_up_first}");
        }
    }

    /// The hold is exactly 16 requests answered by one port: the 16th is
    /// held, the 17th used.
    #[test]
    fn the_hold_is_sixteen_requests_exactly() {
        let (mut a, _) = pair();
        assert_eq!(one_round(&mut a, 0, &[(3, 1_000)]), Some(1_000));
        assert_eq!(one_round(&mut a, SECOND, &[(3, 1_000), (4, 300)]), None);
        for n in 0..16 {
            assert_eq!(a.status().clean_rounds_needed, 16 - n);
            let at = (2 + i64::from(n)) * SECOND;
            assert_eq!(one_round(&mut a, at, &[(3, 1_000)]), None, "held {n}");
        }
        assert_eq!(a.status().rounds_held, 16);
        assert_eq!(a.status().clean_rounds_needed, 0);
        assert_eq!(one_round(&mut a, 18 * SECOND, &[(3, 1_000)]), Some(1_000));
    }

    /// After the hold, the known second responder heard alone is not
    /// taken as a new peer: a hold starts again, and its delay is not
    /// used. Long after the last second responder, a change of peer is
    /// taken (the filter emptied, no hold).
    #[test]
    fn a_known_second_responder_alone_after_a_hold_is_held_again() {
        let (mut a, _) = pair();
        let mut at = 0;
        let mut next = |a: &mut PeerDelay, answers: &[(u8, i64)]| {
            at += SECOND;
            one_round(a, at, answers)
        };
        assert_eq!(next(&mut a, &[(3, 1_000)]), Some(1_000));
        assert_eq!(next(&mut a, &[(3, 1_000), (4, 300)]), None);
        for _ in 0..16 {
            assert_eq!(next(&mut a, &[(3, 1_000)]), None);
        }
        assert_eq!(next(&mut a, &[(3, 1_000)]), Some(1_000));
        // Port 4 alone: held, the filter emptied.
        assert_eq!(next(&mut a, &[(4, 300)]), None);
        assert_eq!(a.status().clean_rounds_needed, 15);
        assert_eq!(a.link_delay_ns(), None);
        assert!(a.take_forgotten());
        // Port 3 again: another change, the hold from the start.
        assert_eq!(next(&mut a, &[(3, 1_000)]), None);
        assert_eq!(a.status().clean_rounds_needed, 15);
        for _ in 0..15 {
            assert_eq!(next(&mut a, &[(3, 1_000)]), None);
        }
        assert_eq!(next(&mut a, &[(3, 1_000)]), Some(1_000));
        // Over 64 intervals since the last request with two answers: a
        // change of peer now is a new peer, used at once.
        for _ in 0..64 {
            assert_eq!(next(&mut a, &[(3, 1_000)]), Some(1_000));
        }
        assert_eq!(next(&mut a, &[(4, 2_000)]), Some(2_000));
        assert_eq!(a.link_delay_ns(), Some(2_000), "the filter was emptied");
        assert_eq!(a.status().clean_rounds_needed, 0);
    }

    /// A change of peer with no second responder: the filter is emptied,
    /// so a longer link's delay is used at once, not kept under the old
    /// one's smaller delay.
    #[test]
    fn a_change_of_peer_empties_the_filter() {
        let (mut a, _) = pair();
        for n in 0..4 {
            assert_eq!(one_round(&mut a, n * SECOND, &[(3, 300)]), Some(300));
        }
        assert!(!a.take_forgotten());
        assert_eq!(one_round(&mut a, 4 * SECOND, &[(4, 1_000)]), Some(1_000));
        assert_eq!(a.link_delay_ns(), Some(1_000));
        assert!(a.take_forgotten());
        assert!(!a.take_forgotten(), "taken once");
    }

    /// A second responder behind a bridge that is not PTP-aware, answering
    /// every fourth request, sometimes alone (the first port's answer
    /// lost): none of its link's delays is ever used, nor any other while
    /// it is there; the filter is emptied on the first; its answers alone
    /// start the count again; once it has gone, 16 requests in a row
    /// answered by one port bring answers back.
    #[test]
    fn a_persistent_second_responder_is_kept_out_of_the_filter() {
        let (mut a, _) = pair();
        // Link delays: 1 us to port 3, 50 us to port 4 (one-step answers,
        // no turnaround).
        let answer = |a: &mut PeerDelay, req: &Header, from: u8, t1: i64, delay: i64| {
            a.handle_resp(&resp_from(req, from, false, 0), 0, port(1), t1 + 2 * delay);
        };
        let mut used_before = None;
        let mut last_second = 0;
        for n in 0..80i64 {
            let at = n * SECOND;
            let (request, sequence) = a.poll(at).unwrap();
            // This poll ended the last request's window: its answer, if
            // used, is out now.
            if let Some((_, delay)) = a.take_measurement() {
                let round = n - 1;
                assert_eq!(
                    delay, 1_000,
                    "round {round}: the second link's delay was used"
                );
                // Held until 16 requests in a row after the second
                // responder was last heard were answered by one port:
                // one more here, the request lost at round 64.
                assert!(
                    round < 4 || round > last_second + 16,
                    "round {round}: used while held (second last heard at {last_second})"
                );
            }
            a.request_sent(sequence, at);
            let (req, _) = parse(&request);
            if n < 4 {
                answer(&mut a, &req, 3, at, 1_000);
                continue;
            }
            if used_before.is_none() {
                used_before = Some(a.status().responses_used);
            }
            let second_there = n < 60;
            let first_lost = n % 8 == 0;
            if !first_lost {
                answer(&mut a, &req, 3, at, 1_000);
            }
            if second_there && n % 4 == 0 {
                answer(&mut a, &req, 4, at, 50_000);
                last_second = n;
            }
            assert_ne!(a.status().last_link_delay_ns, Some(50_000), "round {n}");
            if (5..60).contains(&n) {
                assert_eq!(a.link_delay_ns(), None, "round {n}: the filter was emptied");
            }
        }
        let status = a.status();
        // Four used before the second responder (the fourth at round 4's
        // poll); none from then until 16 clean rounds after it went.
        assert_eq!(used_before, Some(4));
        assert!(status.multiple_responders >= 7, "{status:?}");
        assert!(status.rounds_held >= 16, "{status:?}");
        assert_eq!(status.clean_rounds_needed, 0);
        assert_eq!(a.link_delay_ns(), Some(1_000));
        assert!(status.responses_used > 4, "{status:?}");
    }

    /// 11.4.2 d) 4): with a two-step answer, the Pdelay_Resp's
    /// correctionField (where a peer-to-peer transparent clock between
    /// writes) is taken off with the follow-up's: here 2 us of it.
    #[test]
    fn a_two_step_answer_takes_off_the_pdelay_resp_correction_too() {
        let (mut a, _) = pair();
        let (request, sequence) = a.poll(0).unwrap();
        a.request_sent(sequence, 0);
        let (req, _) = parse(&request);
        // t2 1 000, t3 11 000 (turnaround 10 us), 2 us in the Resp's
        // correction and 1 us in the follow-up's: 13 us taken off a
        // 15 us round trip.
        a.handle_resp(&resp_from(&req, 3, true, 2_000), 1_000, port(1), 15_000);
        a.handle_follow_up(&follow_from(&req, 3, 1_000), 11_000, port(1), 16_000);
        a.settle_due(SECOND);
        assert_eq!(a.take_measurement(), Some((0, 1_000)));
    }

    /// A link delay a little under 0 (a software stamp's error) is taken
    /// as 0, not refused; one under -1 ms is refused.
    #[test]
    fn a_negative_link_delay_is_taken_as_zero() {
        let (mut a, _) = pair();
        let (request, sequence) = a.poll(0).unwrap();
        a.request_sent(sequence, 0);
        let (req, _) = parse(&request);
        // Round trip 10 us, turnaround 11 us: -500 ns.
        a.handle_resp(&resp_from(&req, 3, false, 11_000), 0, port(1), 10_000);
        a.settle_due(SECOND);
        assert_eq!(a.take_measurement(), Some((0, 0)));
        // As measured in the status, with a count; used as 0.
        assert_eq!(a.status().last_link_delay_ns, Some(-500));
        assert_eq!(a.status().negative_link_delays, 1);
        assert_eq!(a.link_delay_ns(), Some(0));
        assert_eq!(a.status().responses_refused, 0);
        // -1.5 ms: refused.
        let (request, sequence) = a.poll(SECOND).unwrap();
        a.request_sent(sequence, SECOND);
        let (req, _) = parse(&request);
        a.handle_resp(
            &resp_from(&req, 3, false, 3_000_000),
            0,
            port(1),
            SECOND + 10_000,
        );
        a.settle_due(2 * SECOND);
        assert_eq!(a.take_measurement(), None);
        assert_eq!(a.status().responses_refused, 1);
    }

    /// Answers late, of another sequence, or with an absurd delay are
    /// refused; an answer to another port is ignored.
    #[test]
    fn mismatched_late_and_absurd_answers_are_refused() {
        let (mut a, _) = pair();
        let (request, sequence) = a.poll(0).unwrap();
        a.request_sent(sequence, 0);
        let (req, _) = parse(&request);
        let one_step = |sequence_id, correction| Header {
            message_type: ptp::PDELAY_RESP,
            flags: 0,
            correction,
            source: port(3),
            sequence_id,
            ..req
        };
        a.handle_resp(&one_step(sequence, 0), 0, port(7), 1_000);
        assert_eq!(a.status().responses_refused, 0, "another port's");
        a.handle_resp(&one_step(sequence.wrapping_add(1), 0), 0, port(1), 1_000);
        a.handle_resp(&one_step(sequence, 0), 0, port(1), 2 * SECOND);
        assert_eq!(a.status().responses_refused, 2);
        // 30 ms round trip, no turnaround: 15 ms, over 10 ms.
        a.handle_resp(&one_step(sequence, 0), 0, port(1), 30_000_000);
        a.settle_due(SECOND);
        assert_eq!(a.status().responses_refused, 3);
        assert_eq!(a.take_measurement(), None);
    }

    /// 9.5.13.2: requests every 2^log s, never faster on average; one
    /// unanswered is counted missing.
    #[test]
    fn requests_go_at_the_interval_and_unanswered_ones_are_counted() {
        for log in LOG_MIN_PDELAY_REQ_INTERVAL_RANGE {
            let mut a = PeerDelay::new(DelayMechanism::P2P, log, DOMAIN, port(1));
            let mut sent = Vec::new();
            let mut now = 0;
            while now <= 200 * SECOND {
                if let Some((_, sequence)) = a.poll(now) {
                    a.request_sent(sequence, now);
                    sent.push(now);
                }
                now += 2_000_000;
            }
            let interval = SECOND << log;
            let mean = (sent.last().unwrap() - sent[0]) / (sent.len() as i64 - 1);
            assert!(mean >= interval * 9 / 10, "log {log}: {mean}");
            assert!(mean <= interval + 2_000_000, "log {log}: {mean}");
            // Each counted once its second has passed: the last too, if
            // the run went on that long after it.
            let missing = a.status().responses_missing as usize;
            assert!(
                (sent.len() - 1..=sent.len()).contains(&missing),
                "log {log}: {missing} of {}",
                sent.len()
            );
        }
        // Out of range is held to it.
        assert_eq!(
            PeerDelay::new(DelayMechanism::P2P, 9, DOMAIN, port(1)).log_interval(),
            5
        );
    }

    /// An E2E port sends no request, answers none, and counts what it
    /// ignores.
    #[test]
    fn a_request_response_port_takes_no_part() {
        let mut e2e = PeerDelay::new(DelayMechanism::E2E, 0, DOMAIN, port(1));
        assert!(e2e.poll(0).is_none());
        let request = Header {
            message_type: ptp::PDELAY_REQ,
            domain: DOMAIN,
            flags: 0,
            correction: 0,
            source: port(9),
            sequence_id: 1,
            log_interval: 0x7f,
        };
        assert!(e2e.answer(&request, 0, ClockModel::fixed(0, 0)).is_none());
        assert_eq!(e2e.status().other_mechanism, 1);
    }

    /// The responder's rate: past 64 at once and 256 a second, refused.
    /// Two rounds of a peer delay exchange between two linuxptp 4.4
    /// `ptp4l -P -S` clocks (PTP 2.1, controlField 0) on loopback in a
    /// network namespace of their own, domain 110, recorded with tcpdump:
    /// (capture seconds, microseconds, UDP port, PTP payload). Port
    /// 02-00-00-FF-FE-00-22-AA asks, 02-00-00-FF-FE-00-33-BB answers, then
    /// the reverse; each answer is two-step with t2 and t3 in the messages
    /// (IEEE 1588-2019 11.4.2 c 7), option B).
    const PTP4L_CAPTURE: [(i64, i64, u16, &str); 12] = [
        (1797875469, 793332, 319, "021200366e000000000000000000000000000000020000fffe0022aa00010000007f0000000000000000000000000000000000000000"),
        (1797875469, 793445, 319, "031200366e000200000000000000000000000000020000fffe0033bb00010000007f00006b29670d2f494c10020000fffe0022aa0001"),
        (1797875469, 793479, 320, "0a1200366e000000000000000000000000000000020000fffe0033bb00010000007f00006b29670d2f4b015e020000fffe0022aa0001"),
        (1797875469, 793686, 319, "021200366e000000000000000000000000000000020000fffe0033bb00010000007f0000000000000000000000000000000000000000"),
        (1797875469, 793731, 319, "031200366e000200000000000000000000000000020000fffe0022aa00010000007f00006b29670d2f4eb2c7020000fffe0033bb0001"),
        (1797875469, 793742, 320, "0a1200366e000000000000000000000000000000020000fffe0022aa00010000007f00006b29670d2f4f615d020000fffe0033bb0001"),
        (1797875470, 793396, 319, "021200366e000000000000000000000000000000020000fffe0022aa00010001007f0000000000000000000000000000000000000000"),
        (1797875470, 793522, 319, "031200366e000200000000000000000000000000020000fffe0033bb00010001007f00006b29670e2f4a44c6020000fffe0022aa0001"),
        (1797875470, 793542, 320, "0a1200366e000000000000000000000000000000020000fffe0033bb00010001007f00006b29670e2f4c2cc2020000fffe0022aa0001"),
        (1797875470, 793717, 319, "021200366e000000000000000000000000000000020000fffe0033bb00010001007f0000000000000000000000000000000000000000"),
        (1797875470, 793755, 319, "031200366e000200000000000000000000000000020000fffe0022aa00010001007f00006b29670e2f4f2be8020000fffe0033bb0001"),
        (1797875470, 793765, 320, "0a1200366e000000000000000000000000000000020000fffe0022aa00010001007f00006b29670e2f4fbebe020000fffe0033bb0001"),
    ];

    fn captured(index: usize) -> (i64, Header, Message) {
        let (seconds, micros, _, hex) = PTP4L_CAPTURE[index];
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let (header, message) = parse(&bytes);
        (seconds * SECOND + micros * 1_000, header, message)
    }

    fn ptp4l_port(last: [u8; 2]) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, last[0], last[1]]),
            port: 1,
        }
    }

    /// The recorded exchange read as this program reads a peer's: every
    /// message parses to what it says and writes back to the same fields;
    /// taking the place of the asking port, with the capture's times as
    /// its own (t1, t4), this mechanism measures the link as 11.4.2 and
    /// 16.10.2 (NOTE 7) give it from the same numbers; and it answers the
    /// other port's recorded request as ptp4l did (sequenceId, domain,
    /// requestingPortIdentity, two-step).
    #[test]
    fn a_recorded_ptp4l_exchange_is_read_and_answered() {
        for index in 0..PTP4L_CAPTURE.len() {
            let (_, header, message) = captured(index);
            assert_eq!(header.domain, DOMAIN);
            assert_eq!(header.log_interval, 0x7f);
            let again = parse(&ptp::write(&header, &message).unwrap());
            assert_eq!(again, (header, message), "{index}");
        }
        let asker = ptp4l_port([0x22, 0xaa]);
        let mut a = PeerDelay::new(DelayMechanism::P2P, 0, DOMAIN, asker);
        // The capture's first sequenceId is 0.
        a.sequence = u16::MAX;
        let mut expected = Vec::new();
        for round in [0, 6] {
            let (t1, _, _) = captured(round);
            let (_, sequence) = a.poll(t1).expect("a request is due");
            assert_eq!(sequence, captured(round).1.sequence_id);
            a.request_sent(sequence, t1);
            let (t4, h, m) = captured(round + 1);
            let Message::PdelayResp {
                request_receipt_ns: t2,
                requesting,
            } = m
            else {
                panic!("{m:?}")
            };
            assert!(h.two_step());
            assert_eq!(requesting, asker);
            a.handle_resp(&h, t2, requesting, t4);
            let (at, h, m) = captured(round + 2);
            let Message::PdelayRespFollowUp {
                response_origin_ns: t3,
                requesting,
            } = m
            else {
                panic!("{m:?}")
            };
            a.handle_follow_up(&h, t3, requesting, at);
            a.settle_due(t1 + RESPONSE_WINDOW_NS);
            expected.push((t1, t2, t3, t4));
        }
        assert_eq!(a.peer(), Some(ptp4l_port([0x33, 0xbb])));
        let [(_, _, t3_0, t4_0), (t1, t2, t3, t4)] = expected[..] else {
            unreachable!()
        };
        let ratio = (t3 - t3_0) as f64 / (t4 - t4_0) as f64;
        let delay = ((t4 - t1) as f64 - (t3 - t2) as f64 / ratio) / 2.0;
        let status = a.status();
        assert!((status.neighbor_rate_ratio.unwrap() - ratio).abs() < 1e-12);
        assert_eq!(
            status.last_link_delay_ns,
            Some(delay.round().max(0.0) as i64)
        );
        // Loopback, recorded to the microsecond: about half a microsecond.
        assert!(
            (0..2_000).contains(&status.last_link_delay_ns.unwrap()),
            "{status:?}"
        );
        assert_eq!((status.responses_used, status.responses_refused), (2, 0));

        // Answering 33-BB's recorded request, as 22-AA did.
        let (t2, req, _) = captured(3);
        let (resp, sequence) = a
            .answer(&req, t2, ClockModel::fixed(0, 0))
            .expect("answered");
        let (h, m) = parse(&resp);
        let (_, theirs, their_m) = captured(4);
        assert_eq!(sequence, theirs.sequence_id);
        assert_eq!(
            (h.message_type, h.domain, h.sequence_id),
            (ptp::PDELAY_RESP, DOMAIN, 0)
        );
        assert_eq!(h.source, theirs.source);
        assert!(h.two_step());
        let (Message::PdelayResp { requesting, .. }, Message::PdelayResp { requesting: r, .. }) =
            (m, their_m)
        else {
            panic!("{m:?}")
        };
        assert_eq!(requesting, r);
    }

    #[test]
    fn answers_are_limited_in_rate() {
        let (_, mut b) = pair();
        let mut answered = 0;
        for n in 0..1_000u16 {
            let request = Header {
                message_type: ptp::PDELAY_REQ,
                domain: DOMAIN,
                flags: 0,
                correction: 0,
                source: port(9),
                sequence_id: n,
                log_interval: 0x7f,
            };
            // 1000 in one second.
            if b.answer(&request, i64::from(n) * 1_000_000, ClockModel::fixed(0, 0))
                .is_some()
            {
                answered += 1;
            }
        }
        assert!((256..=64 + 256).contains(&answered), "{answered}");
        assert_eq!(b.status().requests_refused, 1_000 - answered);
    }
}
