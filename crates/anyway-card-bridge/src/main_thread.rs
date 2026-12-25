// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The main thread of a program that owns the card (`anyway card` is one,
//! the [`Bridge`](crate::bridge) a host drives another):
//! finds the streams to receive, adds and removes the host's feeds and sends,
//! starts and stops their receive sessions, gives the card a stream's own
//! clock or the PTP service's, takes over PTP when it locks late and opens
//! the sends again under it. It tells the real-time thread what to do
//! through [`ToEngine`] commands and drops what that thread hands back.
//! It prints nothing: what it has to say is kept, in order, as [`Told`]s for
//! the program to word ([`Main::take_told`]).
//!
//! What it uses of the network is behind [`Network`] and [`Session`], so that
//! its decisions run against fakes in the tests below; the program's own
//! are its to write.

use std::net::Ipv4Addr;
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::Arc;

use anyway_stream::clock::{ClockModel, ClockSource};
use anyway_stream::proto::sdp::StreamInfo;
use anyway_stream::receive_session::{ReceiveOptions, Timing};
use anyway_stream::receiver::ReceiverStats;
use anyway_stream::send_session::{default_group, session_id};
use anyway_stream::sleep::{self, SleepCursor};

use crate::line::{InputFeed, NO_INPUT};
use crate::rt::{Capacity, Clock, LetGo, Outbox, Returned, ToEngine};
use crate::rules::{
    may_hear, names_our_ptp, noisy, predict_timing, CardClock, CardFormat, Hearing, LateLock,
    LatePtp, MatchRefusal, Offer, RateChoice, RateMismatch, Silence,
};
use crate::state::{
    check_send, feed_map, send_outputs, BridgeError, ClockPolicy, FeedId, FeedSpec, SendId,
    SendSpec, Waiting,
};
use crate::CardNews;
use crate::Span;

/// After a stream was started and dropped (the lock changed between asking
/// and starting), it is not asked again for this long.
pub(crate) const HOLD_OFF_NS: i64 = 2_000_000_000;
/// A receive with no packet for this long is dropped and joined again.
pub(crate) const QUIET_NS: i64 = 5_000_000_000;
/// How long the main thread waits for the old sends to come back from the
/// real-time thread after a takeover before it opens the new ones anyway.
pub(crate) const SENDS_BACK_NS: i64 = 2_000_000_000;
/// After a reopen of the sends failed, the wait before the next try: it
/// doubles with each failure, up to [`REOPEN_MOST_WAIT_NS`].
pub(crate) const REOPEN_FIRST_WAIT_NS: i64 = 1_000_000_000;
pub(crate) const REOPEN_MOST_WAIT_NS: i64 = 30_000_000_000;
/// After a receive could not be started (its group not joined: "Can't
/// assign requested address" while an interface's address is away, say),
/// the wait before the next try: it doubles with each failure, up to
/// [`JOIN_MOST_WAIT_NS`], and the tries go on until it starts or the feed
/// is removed.
pub(crate) const JOIN_FIRST_WAIT_NS: i64 = 1_000_000_000;
pub(crate) const JOIN_MOST_WAIT_NS: i64 = 30_000_000_000;
/// A receive kept while its interface is away is dropped once it has been
/// away this long without a break, and joined again from scratch (with the
/// waits above if that fails): its recovery then does not hang on the
/// library's watch alone.
pub(crate) const AWAY_MOST_NS: i64 = 60_000_000_000;

/// How long after a restart of a stream another description is taken to be
/// what its sender sends now. Later, only a stream that cannot be played as
/// it was joined ([`Session::held`]) is joined again for one.
pub(crate) const RESTARTED_NS: i64 = 10_000_000_000;

/// How long the packets of the addresses a stream was joined for have to be
/// gone before it is joined for others its description names now.
pub(crate) const SOURCES_MOVED_NS: i64 = 500_000_000;

/// What the main thread uses of the network: the PTP service (if there is
/// one), the streams found, and the sessions it starts.
pub(crate) trait Network {
    type Session: Session;
    /// One send, as the real-time thread drives it.
    type Send: Superseded + Prime;
    /// The interface the sends are sent from: what a send's default group
    /// and session id are settled by.
    fn interface(&self) -> Ipv4Addr;
    /// Whether there is a PTP service at all.
    fn has_ptp(&self) -> bool;
    /// The PTP service's model, while it is locked.
    fn ptp_model(&self) -> Option<ClockModel>;
    /// The PTP service's jitter now; 0 with no service.
    fn ptp_jitter_ns(&self) -> f64;
    /// The grandmaster the PTP service follows, as printed.
    fn ptp_grandmaster(&self) -> String;
    /// The grandmaster the PTP service follows (as printed) and its jitter
    /// now, from one look at it; none with no service.
    fn ptp_follow(&self) -> Option<(String, f64)>;
    /// The PTP service as a clock for the card; none with no service.
    fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>>;
    /// The stream found for receive `slot`, if one is.
    fn find(&self, slot: usize) -> Option<StreamInfo>;
    /// The host's description of the stream for receive `slot` (none: not
    /// found), which [`Network::find`] gives from now on.
    fn describe(&mut self, slot: usize, description: Option<StreamInfo>);
    /// Starts receiving `stream` from `sources` (none: from any), timed by
    /// the PTP service if `with_ptp`.
    fn start(
        &mut self,
        stream: &StreamInfo,
        sources: &[Ipv4Addr],
        with_ptp: bool,
        options: ReceiveOptions,
    ) -> Result<Self::Session, String>;
    /// The card runs at `format` from now on: every send is opened at it.
    fn set_format(&mut self, format: CardFormat) {
        let _ = format;
    }
    /// Opens one of the host's sends on `model`, under the PTP service if
    /// `with_ptp`; gives it and its description. Its outputs were checked
    /// ([`send_outputs`]).
    fn open_send(
        &mut self,
        spec: &SendSpec,
        with_ptp: bool,
        model: ClockModel,
    ) -> Result<(Self::Send, StreamInfo), String>;
}

/// A receive session, as the main thread uses it.
pub(crate) trait Session {
    /// Whether it is timed by the PTP service (else by its own packets).
    fn timing_is_ptp(&self) -> bool;
    fn stats(&self) -> ReceiverStats;
    /// Packets kept but stored after their frames had been read (as
    /// silence): `ReceiveCounts::late`.
    fn late_kept(&self) -> u64;
    /// When its latest packet came (local nanoseconds), if one has.
    fn last_packet_ns(&self) -> Option<i64>;
    /// Its receiving thread has ended.
    fn stopped(&self) -> bool;
    /// Its own clock has settled.
    fn settled(&self) -> bool;
    /// Whether the network interface it comes in on is away now, as the
    /// library's own watch of it says (it rejoins the stream's group by
    /// itself when the interface is back, retrying a failed join).
    fn interface_away(&mut self) -> bool;
    /// How often its stream restarted, as its ring counts it
    /// (`RingReader::restarts`).
    fn restarts(&self) -> u64;
    /// Its packets come, but their audio cannot be played as it was started:
    /// their timestamps cannot be read with its offset, or they are in
    /// another format.
    fn held(&mut self) -> bool;
    /// Its own clock.
    fn clock(&self) -> Arc<dyn ClockSource>;
    /// Its place on the card: each of its channels on the input `map`
    /// names (from 0), or none ([`NO_INPUT`]).
    fn feed(&self, map: &[u16]) -> InputFeed;
}

/// A send that newer sends with the same session ids have replaced.
pub(crate) trait Superseded {
    /// Lets it go without withdrawing its announcement: the withdrawal
    /// carries the same session id as the newer announcement, and could
    /// make a receiver drop that.
    fn leave_announced(&mut self);
    /// Lets go of sends no longer driven, withdrawing them all in the time
    /// one takes. By default each is withdrawn as it drops.
    fn withdraw_together(sends: Vec<Self>)
    where
        Self: Sized,
    {
        drop(sends);
    }
}

/// A send about to be handed to the real-time thread.
pub(crate) trait Prime {
    /// Sends its first packet now, off the real-time thread (silent; with
    /// its first announcement), so that its next packet is due within a
    /// packet of now. A send's first packet comes due at the end of the
    /// packet after the one under way when it is first asked for: up to two
    /// packets on. Asked for there, the real-time thread would wait that
    /// long in one pass, past the card's input lead (see
    /// [`pace_and_tick`](crate::rt::pace_and_tick)). Takes up to two
    /// packets' time. The packet is stamped with its frame, as the
    /// real-time thread stamps the packets after it, so that the stream's
    /// timestamps run on without a step.
    fn prime(&mut self);
}

/// A stream refused, and what it was refused under.
pub(crate) struct Refusal {
    pub(crate) stream: StreamInfo,
    pub(crate) card: CardClock,
    /// PTP was locked: a stream refused for no lock (one that would be
    /// timed by its own packets while the card follows PTP) is asked
    /// again when PTP locks, as after a sleep or a lost grandmaster. Which
    /// grandmaster it is locked to is not kept: the judgement
    /// ([`predict_timing`], [`may_hear`]) reads only whether there is a
    /// lock, its jitter, the domain and the stream's own clock reference,
    /// never our grandmaster's identity, so a relock to another one
    /// between two passes could not change it.
    pub(crate) locked: bool,
    /// The PTP lock was too noisy to time a stream by.
    pub(crate) noisy: bool,
}

/// Whether to ask again about a stream: not while held off, and not while
/// the stream, the card's clock, whether PTP is locked and the lock's
/// quality are those it was refused under.
pub(crate) fn ask_again(
    refused: Option<&Refusal>,
    stream: &StreamInfo,
    card: CardClock,
    locked: bool,
    noisy: bool,
    hold_until: i64,
    now: i64,
) -> bool {
    if now < hold_until {
        return false;
    }
    refused.is_none_or(|r| {
        r.stream != *stream || r.card != card || r.locked != locked || r.noisy != noisy
    })
}

/// Whether to stop waiting for the old sends, asked for back at `asked_ns`:
/// the real-time thread may be held up (waiting for the card, say). Opening
/// the new ones without them is safe: the real-time thread takes the
/// commands in order, so it has let go of the old sends (`ToEngine::Sends`
/// of none) before it drives the new.
pub(crate) fn stop_waiting_for_sends(asked_ns: i64, now_ns: i64) -> bool {
    now_ns - asked_ns >= SENDS_BACK_NS
}

/// Whether `policy` starts a PTP service, and with what grandmaster
/// priority (none: not a grandmaster); whether one that cannot start is
/// done without (else the start fails).
pub(crate) fn ptp_to_start(policy: ClockPolicy) -> Option<(Option<u8>, bool)> {
    match policy {
        ClockPolicy::Ptp {
            grandmaster_priority1,
        } => Some((grandmaster_priority1, false)),
        ClockPolicy::PtpOrStream {
            grandmaster_priority1,
        }
        | ClockPolicy::PtpOrMac {
            grandmaster_priority1,
        } => Some((grandmaster_priority1, true)),
        ClockPolicy::Mac | ClockPolicy::StreamClock => None,
    }
}

/// How long the start waits for a PTP lock under `policy` (none: it does
/// not look), given the configured `lock_wait_secs`. Under
/// [`ClockPolicy::Ptp`] the lock is looked for at least once.
pub(crate) fn lock_wait(policy: ClockPolicy, lock_wait_secs: u64) -> Option<u64> {
    match policy {
        ClockPolicy::Ptp { .. } => Some(lock_wait_secs),
        ClockPolicy::PtpOrStream { .. } => (lock_wait_secs > 0).then_some(lock_wait_secs),
        ClockPolicy::PtpOrMac { .. } | ClockPolicy::Mac | ClockPolicy::StreamClock => None,
    }
}

/// The clock the card starts on under `policy`, given whether PTP was
/// locked at the end of the wait: [`BridgeError::NoMaster`] under
/// [`ClockPolicy::Ptp`] without a lock.
pub(crate) fn start_clock(policy: ClockPolicy, locked: bool) -> Result<CardClock, BridgeError> {
    match policy {
        ClockPolicy::Ptp { .. } if locked => Ok(CardClock::Ptp),
        ClockPolicy::Ptp { .. } => Err(BridgeError::NoMaster),
        ClockPolicy::PtpOrStream { .. } if locked => Ok(CardClock::Ptp),
        ClockPolicy::PtpOrStream { .. } | ClockPolicy::StreamClock => Ok(CardClock::Waiting),
        ClockPolicy::PtpOrMac { .. } | ClockPolicy::Mac => Ok(CardClock::Mac),
    }
}

/// How a wait for a PTP lock at the start ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Waited {
    Locked,
    TimedOut,
    /// `watch` said to give up.
    GaveUp,
}

/// Waits up to `seconds` for the PTP service of `net` to lock. After each
/// look that found no lock: once the time is up it stops, else it asks
/// `watch` whether to go on (false: give up) and `pause`s (the caller
/// sleeps there and keeps the card's heartbeat up) before the next look.
/// With no PTP service (one that could not start) it does not look, and
/// `watch` is never called.
pub(crate) fn wait_for_lock<N: Network>(
    net: &N,
    seconds: u64,
    mut now: impl FnMut() -> i64,
    mut pause: impl FnMut(),
    mut watch: impl FnMut() -> bool,
) -> Waited {
    if !net.has_ptp() {
        return Waited::TimedOut;
    }
    let give_up = now() + seconds as i64 * 1_000_000_000;
    loop {
        if net.ptp_model().is_some() {
            return Waited::Locked;
        }
        if now() >= give_up {
            return Waited::TimedOut;
        }
        if !watch() {
            return Waited::GaveUp;
        }
        pause();
    }
}

/// What the bridge has to tell, in the order it happened: the data behind
/// each line a program would print, not the words.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Told {
    /// Receive `name` is silent on its channels `range`, and why; `found`
    /// is the stream found for it, if one was. Told once for each reason.
    #[non_exhaustive]
    Silent {
        /// The feed.
        feed: FeedId,
        /// The feed's name.
        name: String,
        /// The stream found for it, if one was.
        found: Option<StreamInfo>,
        /// The card inputs it lands on.
        range: Span,
        /// Why it is silent.
        silence: Silence,
    },
    /// A PTP lock heard after the start is too unsteady to follow; the
    /// card stays on `kept`. Told once.
    #[non_exhaustive]
    LateLockTooNoisy {
        /// The lock's jitter, in nanoseconds.
        jitter_ns: f64,
        /// The clock the card stays on.
        kept: CardClock,
    },
    /// PTP took the card's clock during the run (from `grandmaster`); the
    /// streams are joined again, and the sends, if there are, withdrawn to be
    /// announced again.
    #[non_exhaustive]
    TookPtp {
        /// The grandmaster's clock identity, as printed.
        grandmaster: String,
        /// There are sends, withdrawn to be announced again.
        has_sends: bool,
    },
    /// The PTP lock the card's clock followed is gone (its grandmaster was
    /// `grandmaster`), and no other has taken over: the card, its feeds and
    /// its sends run on from the last model of it, on this machine's own
    /// clock ([`ClockState::Held`](crate::ClockState::Held)).
    #[non_exhaustive]
    PtpLost {
        /// The last grandmaster's clock identity, as printed.
        grandmaster: String,
    },
    /// PTP is locked again, to `grandmaster`, after [`Told::PtpLost`]: the
    /// card follows it.
    #[non_exhaustive]
    PtpAgain {
        /// The grandmaster's clock identity, as printed.
        grandmaster: String,
    },
    /// The old sends did not come back from the real-time thread within
    /// 2 s: the new ones are opened anyway.
    SendsNotBack,
    /// The sends were opened again under PTP.
    SendsReopened,
    /// The sends just reopened are timed by a PTP lock noisier than
    /// receives accept.
    #[non_exhaustive]
    SendsOnNoisyLock {
        /// The lock's jitter, in nanoseconds.
        jitter_ns: f64,
    },
    /// Send `name` could not be opened again under PTP: tried again in
    /// `wait_ns` (with the others that failed; those that opened carry on).
    #[non_exhaustive]
    ReopenFailed {
        /// The send.
        send: SendId,
        /// The send's name.
        name: String,
        /// Why it could not open, in the library's words.
        error: String,
        /// How long until it is tried again, in nanoseconds.
        wait_ns: i64,
    },
    /// `stream` is received onto `range`; `as_clock`: the card will follow
    /// its own clock once it settles.
    #[non_exhaustive]
    Receiving {
        /// The feed.
        feed: FeedId,
        /// The stream received.
        stream: StreamInfo,
        /// The card inputs it lands on.
        range: Span,
        /// The card will follow its own clock once it settles.
        as_clock: bool,
    },
    /// Receive `name`'s packets arrive again.
    #[non_exhaustive]
    PacketsAgain {
        /// The feed.
        feed: FeedId,
        /// The feed's name.
        name: String,
    },
    /// The card follows the own clock of receive `name`.
    #[non_exhaustive]
    FollowsStream {
        /// The feed.
        feed: FeedId,
        /// The feed's name.
        name: String,
    },
    /// Under [`RateMismatch::Match`], the card moved from `was` Hz to
    /// `rate` Hz to match feed `name`'s stream (the first the card's clock
    /// could carry): the bridge stopped the card's thread, asked the card
    /// for the rate and started again at it, and the card settles again (a
    /// short gap). Its rate is fixed for the run.
    #[non_exhaustive]
    Matched {
        /// The feed.
        feed: FeedId,
        /// The feed's name.
        name: String,
        /// The card's rate now, in Hz.
        rate: u32,
        /// The card's rate before, in Hz.
        was: u32,
        /// The host made the card again to move it
        /// ([`CardHost::remakes`](crate::CardHost::remakes)): the programs
        /// using it were disconnected.
        remade: bool,
    },
    /// The card's sound server did not take the card's new rate
    /// ([`CardNews::NotTaken`](crate::CardNews::NotTaken)): its graph
    /// stays at `graph` Hz and it converts between them; the card, at
    /// `rate` Hz, was made again without forcing the graph (a short gap).
    /// `was` and `by`: the rate the card moved from and the feed it moved
    /// for, when it moved this run.
    #[non_exhaustive]
    GraphStayed {
        /// The card's rate, in Hz.
        rate: u32,
        /// The card's rate before it moved, in Hz.
        was: Option<u32>,
        /// The feed it moved for.
        by: Option<String>,
        /// The graph's rate, in Hz.
        graph: u32,
    },
    /// The card made with its new rate forced did not start within the
    /// host's deadline ([`CardNews::NotStarted`](crate::CardNews::NotStarted)),
    /// so the force was taken as not taken: the card, at `rate` Hz, was
    /// made again without forcing the graph (a short gap).
    #[non_exhaustive]
    NotStarted {
        /// The card's rate, in Hz.
        rate: u32,
    },
    /// The card moved to `rate` Hz although other programs were using its
    /// sound server, as the host was told to
    /// ([`CardNews::SharedGraphOverridden`](crate::CardNews::SharedGraphOverridden)):
    /// `programs` names what was running.
    #[non_exhaustive]
    SharedGraphOverridden {
        /// What was running, in the host's words.
        programs: Vec<String>,
        /// The card's rate, in Hz.
        rate: u32,
    },
    /// The card's sound server moved its graph off the card's rate
    /// ([`CardNews::MatchLost`](crate::CardNews::MatchLost)), to `graph`
    /// Hz: it converts. The card keeps its rate, `card` Hz.
    #[non_exhaustive]
    MatchLost {
        /// The graph's rate, in Hz.
        graph: u32,
        /// The card's rate, in Hz.
        card: u32,
    },
    /// The graph is back at the card's rate, `rate` Hz.
    #[non_exhaustive]
    MatchRegained {
        /// The card's rate, in Hz.
        rate: u32,
    },
    /// The card does not drive its graph
    /// ([`CardNews::NotDriving`](crate::CardNews::NotDriving)).
    NotDriving,
    /// Under [`RateMismatch::Match`], feed `name`'s stream, at `rate` Hz,
    /// was not matched: the card keeps its rate, and the feed is silent
    /// ([`Told::Silent`] with [`Silence::Rate`], which carries the same
    /// refusal). Told once for each reason, with that.
    #[non_exhaustive]
    MatchRefused {
        /// The feed.
        feed: FeedId,
        /// The feed's name.
        name: String,
        /// The stream's rate, in Hz.
        rate: u32,
        /// The card's rate, kept, in Hz.
        card: u32,
        /// Why the card was not moved.
        why: MatchRefusal,
    },
    /// The card says this is wrong with it, in its words
    /// ([`CardHost::trouble`](crate::CardHost::trouble)): told when it says
    /// something other than what was shown, not again while it says the
    /// same. The bridge runs on.
    CardTrouble(String),
}

/// Where the sends are in being reopened under PTP.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Reopen {
    No,
    /// Asked the real-time thread for them back at this local time.
    Withdrawing {
        asked_ns: i64,
    },
    /// Withdrawn: open them again once PTP gives a model, not before
    /// `next_try_ns`; `wait_ns` after that if this try fails.
    Due {
        next_try_ns: i64,
        wait_ns: i64,
    },
}

impl Reopen {
    fn due_now(now: i64) -> Reopen {
        Reopen::Due {
            next_try_ns: now,
            wait_ns: REOPEN_FIRST_WAIT_NS,
        }
    }
}

/// One receive: of the mapping, or a feed the host added.
pub(crate) struct Receive<S> {
    /// The host's name for it; none while the slot is free (a host's feed
    /// was removed from it).
    pub(crate) id: Option<FeedId>,
    pub(crate) name: String,
    /// The card inputs it lands on, as told: for a host's feed, from the
    /// lowest input its map names, as many as its channels.
    pub(crate) range: Span,
    /// The input each of its channels lands on (from 0), or [`NO_INPUT`]:
    /// the stream must have as many channels.
    pub(crate) map: Box<[u16]>,
    /// The addresses the description the host gave allows (none: any).
    pub(crate) sources: Vec<Ipv4Addr>,
    pub(crate) running: Option<Running<S>>,
    pub(crate) silence: Silence,
    /// The stream last refused and what it was refused under: asked again
    /// only when one of them changes.
    pub(crate) refused: Option<Refusal>,
    /// Not asked again before this local time.
    pub(crate) hold_until: i64,
    /// The wait after its next start that fails ([`JOIN_FIRST_WAIT_NS`]
    /// after one that did not).
    pub(crate) join_wait: i64,
    /// The stream whose start failed last, while its waits run: another
    /// stream (a changed description) is tried at once.
    pub(crate) join_failed: Option<StreamInfo>,
    /// The reason last told, so each is told once.
    pub(crate) told: Option<Silence>,
    /// Its packets stopped: it is joined again quietly until they return.
    pub(crate) rejoining: bool,
    pub(crate) last: ReceiverStats,
}

impl<S> Receive<S> {
    /// A receive onto the card inputs `range`, in order.
    #[cfg(test)]
    pub(crate) fn new(name: String, range: Span) -> Receive<S> {
        let first = range.first.saturating_sub(1);
        let map = (first..first.saturating_add(range.size))
            .map(|input| {
                u16::try_from(input)
                    .unwrap_or(NO_INPUT - 1)
                    .min(NO_INPUT - 1)
            })
            .collect();
        Receive::onto(name, range, map)
    }

    /// A host's feed onto the inputs `map` names.
    pub(crate) fn mapped(name: String, map: Box<[u16]>) -> Receive<S> {
        let lowest = map.iter().filter(|&&input| input != NO_INPUT).min();
        let range = Span {
            first: lowest.map_or(1, |&input| input as u32 + 1),
            size: map.len() as u32,
        };
        Receive::onto(name, range, map)
    }

    /// A free slot.
    fn free() -> Receive<S> {
        Receive::mapped(String::new(), Box::new([]))
    }

    fn onto(name: String, range: Span, map: Box<[u16]>) -> Receive<S> {
        Receive {
            id: None,
            name,
            range,
            map,
            sources: Vec::new(),
            running: None,
            silence: Silence::NotFound,
            refused: None,
            hold_until: 0,
            join_wait: JOIN_FIRST_WAIT_NS,
            join_failed: None,
            told: None,
            rejoining: false,
            last: ReceiverStats::default(),
        }
    }

    /// Leaves the receive silent; gives why to tell, once for each reason.
    /// `found` is the stream found for it, if one was.
    #[must_use]
    fn silent(&mut self, silence: Silence, found: Option<&StreamInfo>) -> Option<Told> {
        let told = match self.id {
            Some(feed) if self.told.as_ref() != Some(&silence) => {
                self.told = Some(silence.clone());
                Some(Told::Silent {
                    feed,
                    name: self.name.clone(),
                    found: found.cloned(),
                    range: self.range,
                    silence: silence.clone(),
                })
            }
            _ => None,
        };
        self.silence = silence;
        told
    }
}

pub(crate) struct Running<S> {
    pub(crate) session: S,
    /// The stream it receives, and from which addresses (none: any).
    pub(crate) stream: StreamInfo,
    pub(crate) sources: Vec<Ipv4Addr>,
    pub(crate) started_ns: i64,
    /// On the card.
    pub(crate) fed: bool,
    /// Its own clock is to time the card once settled.
    pub(crate) as_clock: bool,
    /// Its interface is away, as last looked at.
    pub(crate) interface_away: bool,
    /// The last local time its interface was seen away: its packets are
    /// waited for from then, not from the last before it went.
    pub(crate) away_seen_ns: Option<i64>,
    /// Since when its interface has been away without a break.
    pub(crate) away_since_ns: Option<i64>,
    /// The stream's restarts as last looked at ([`Session::restarts`]), and
    /// when they last grew, if they did since it was joined.
    pub(crate) restarts: u64,
    pub(crate) restarted_ns: Option<i64>,
    /// [`Session::held`], as last looked at.
    pub(crate) held: bool,
}

/// Whether a stream received as `old` says cannot be read when its sender
/// sends as `new` says: another format or, for one timed by PTP (`ptp`),
/// another media clock offset or no more PTP of ours. Not another group or
/// port: the packets that come are not that stream's.
fn reads_otherwise(old: &StreamInfo, new: &StreamInfo, ptp: bool, domain: u8) -> bool {
    let format = |s: &StreamInfo| {
        (
            s.payload_type,
            s.encoding,
            s.sample_rate,
            s.channels,
            s.frames_per_packet,
        )
    };
    let clock = |s: &StreamInfo| {
        (
            s.media_clock_offset.unwrap_or(0),
            names_our_ptp(&s.ref_clock, domain),
        )
    };
    (old.destination, old.port) == (new.destination, new.port)
        && (format(old) != format(new) || (ptp && clock(old) != clock(new)))
}

/// One of the host's sends.
pub(crate) struct HostSend {
    pub(crate) id: SendId,
    pub(crate) spec: SendSpec,
    /// Its description while it is open (on the real-time thread, or on
    /// its way there); none while it waits for a clock.
    pub(crate) description: Option<StreamInfo>,
    /// Why it is not open, while it waits.
    pub(crate) waiting: Option<Waiting>,
    /// After a failed open, not tried again before this local time.
    pub(crate) retry_ns: i64,
}

/// What the main thread keeps.
pub(crate) struct Main<N: Network> {
    pub(crate) net: N,
    pub(crate) domain: u8,
    pub(crate) options: ReceiveOptions,
    pub(crate) clock: CardClock,
    /// The receive whose own clock times the card.
    pub(crate) clock_owner: Option<usize>,
    pub(crate) receives: Vec<Receive<N::Session>>,
    pub(crate) to_engine: SyncSender<ToEngine<N::Send>>,
    pub(crate) outbox: Outbox<N::Send>,
    pub(crate) reopen: Reopen,
    pub(crate) late_ptp: LatePtp,
    /// Old sends that came back after the new ones were opened: kept, not
    /// dropped, until the end of the run (see [`Main::let_go_superseded`]).
    /// Each with the slot it was in.
    pub(crate) superseded: Vec<(usize, N::Send)>,
    /// What there is to tell, in order, until taken ([`Main::take_told`]).
    pub(crate) to_tell: Vec<Told>,
    /// The room on the real-time thread: receive slots for the host's
    /// feeds (by default as many as the receives given to [`Main::new`]),
    /// send slots for its sends (by default none).
    pub(crate) capacity: Capacity,
    /// The card's (inputs, outputs) now, which a host's feeds and sends
    /// must fit.
    pub(crate) card_channels: (usize, usize),
    /// The rate and packet the card and its streams run at
    /// ([`Main::set_format`]; by default 48 kHz in 1 ms packets).
    pub(crate) format: CardFormat,
    /// The model of this Mac's clock, while the card follows it
    /// ([`CardClock::Mac`]): the host's sends are opened on it. It moves on
    /// by each sleep of the machine, as the real-time thread's does.
    pub(crate) mac_model: Option<ClockModel>,
    /// The process's record of the machine's sleeps, as this thread has
    /// read it ([`anyway_stream::sleep`]).
    sleeps: SleepCursor,
    /// A sleep a test makes the next look find.
    #[cfg(test)]
    slept_for_test: Option<i64>,
    /// The host's sends, by send slot; none for a free slot.
    pub(crate) sends: Vec<Option<HostSend>>,
    /// The host's sends removed while open, each with the slot it was in,
    /// until each comes back from the real-time thread and is withdrawn
    /// ([`Main::take_back`]): a send of the same stream added meanwhile is
    /// not opened before, or receivers would hear the withdrawal as its.
    pub(crate) withdrawing: Vec<(usize, SendSpec)>,
    /// What is done with a stream at another rate than the card's.
    pub(crate) rate_mismatch: RateMismatch,
    /// Under [`RateMismatch::Match`], once the card's rate is chosen: it
    /// never moves again in the run.
    pub(crate) rate_fixed: Option<FixedRate>,
    /// Feeds refused a match, since the start (each [`Told::MatchRefused`]).
    pub(crate) match_refusals: u64,
    /// Times the card was moved to a stream's rate (each [`Told::Matched`]).
    pub(crate) rerates: u64,
    /// The rate the card was moved from, once it was.
    pub(crate) matched_from: Option<u32>,
    /// Times the host made its card again ([`CardHost::remakes`](crate::CardHost::remakes)).
    pub(crate) remakes: u64,
    /// Times the host said its card does not drive its graph.
    pub(crate) not_driving: u64,
    /// A move of the card's rate asked and not yet carried out
    /// ([`Main::rerate_asked`]): no receive is started meanwhile.
    pub(crate) rerate: Option<Rerate>,
    /// The delay from a stream's timestamp to the card, in ms
    /// ([`BridgeConfig::link_offset_ms`](crate::BridgeConfig::link_offset_ms)),
    /// if given: counted again in the card's frames each time its format
    /// changes ([`Main::set_format`]), into `options`.
    pub(crate) link_offset_ms: Option<f64>,
    /// The card is on PTP, and PTP gives no model now ([`Told::PtpLost`]).
    pub(crate) ptp_lost: bool,
    /// The grandmaster it followed when PTP last gave one.
    followed: String,
    next_feed: u32,
    next_send: u32,
}

/// A move of the card to a stream's rate, asked by [`Main::look_after`]
/// and carried out by the program that owns the card, which hands back
/// what came of it ([`Main::rerated`]).
pub(crate) struct Rerate {
    /// The receive whose stream asked for it, and its feed.
    pub(crate) slot: usize,
    pub(crate) feed: FeedId,
    /// The stream's rate, in Hz: the rate asked of the card.
    pub(crate) rate: u32,
    /// What the stream was judged under, for a refusal.
    stream: StreamInfo,
    card: CardClock,
    locked: bool,
    noisy: bool,
}

/// The card's rate, chosen for the run under [`RateMismatch::Match`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FixedRate {
    /// The feed whose stream chose it (heard at it, or moved to it); none
    /// when it was kept because the first match was refused.
    pub(crate) by: Option<String>,
    /// The feed whose match was refused when the rate was fixed, and why:
    /// it keeps that reason, where every later feed is told the rate was
    /// already chosen.
    pub(crate) first: Option<(FeedId, MatchRefusal)>,
}

impl<N: Network> Main<N> {
    pub(crate) fn new(
        net: N,
        domain: u8,
        options: ReceiveOptions,
        clock: CardClock,
        receives: Vec<Receive<N::Session>>,
        to_engine: SyncSender<ToEngine<N::Send>>,
    ) -> Main<N> {
        let mut receives = receives;
        for (slot, receive) in receives.iter_mut().enumerate() {
            receive.id = Some(FeedId(slot as u32));
        }
        let capacity = Capacity {
            feeds: receives.len(),
            sends: 0,
        };
        let next_feed = receives.len() as u32;
        Main {
            net,
            domain,
            options,
            clock,
            clock_owner: None,
            receives,
            to_engine,
            outbox: Outbox::new(),
            reopen: Reopen::No,
            late_ptp: LatePtp::default(),
            superseded: Vec::new(),
            to_tell: Vec::new(),
            capacity,
            card_channels: (0, 0),
            format: CardFormat::DEFAULT,
            mac_model: None,
            sleeps: sleep::monitor().cursor(),
            #[cfg(test)]
            slept_for_test: None,
            sends: Vec::new(),
            withdrawing: Vec::new(),
            rate_mismatch: RateMismatch::Keep,
            rate_fixed: None,
            match_refusals: 0,
            rerates: 0,
            matched_from: None,
            remakes: 0,
            not_driving: 0,
            rerate: None,
            link_offset_ms: None,
            ptp_lost: false,
            followed: String::new(),
            next_feed,
            next_send: 0,
        }
    }

    /// Runs the card and its streams at `format`: streams at another rate
    /// are not heard.
    pub(crate) fn set_format(&mut self, format: CardFormat) {
        self.format = format;
        if let Some(ms) = self.link_offset_ms {
            self.options.read_behind_frames = Some(format.frames_in_ms(ms));
        }
        self.net.set_format(format);
    }

    /// What there was to tell since last taken, in order; the program words
    /// and prints it after each call that may tell something
    /// ([`Main::housekeeping`], [`Main::look_after`] and the calls they make).
    pub(crate) fn take_told(&mut self) -> Vec<Told> {
        std::mem::take(&mut self.to_tell)
    }

    /// Hands send `send` to the real-time thread for `slot`, primed first
    /// (see [`Prime`]) so that it never holds a pass waiting for its first
    /// packet.
    fn hand_send(&mut self, slot: usize, mut send: N::Send) {
        send.prime();
        self.tell(ToEngine::Send { slot, send });
    }

    /// Hands a command to the real-time thread: now if the queue has room,
    /// else on a later pass, after those before it.
    pub(crate) fn tell(&mut self, command: ToEngine<N::Send>) {
        self.outbox.push(command);
        self.outbox.flush(&self.to_engine);
    }

    /// One pass's work before the receives are looked after: drops what
    /// the real-time thread handed back, judges a late PTP lock, reopens
    /// the sends when due, opens the host's sends that waited for a clock,
    /// and sends what the outbox holds.
    pub(crate) fn housekeeping(&mut self, returned: &Receiver<Returned<N::Send>>, now: i64) {
        self.take_back(returned.try_iter());
        self.watch_late_ptp(now);
        self.watch_ptp();
        self.reopen_sends(now);
        self.open_waiting_sends(now);
        self.outbox.flush(&self.to_engine);
    }

    /// Drops what the real-time thread let go of. Sends removed (by the
    /// host), and old sends superseded in a takeover that come back while the
    /// new ones are awaited, are withdrawn, all of them together
    /// ([`Superseded::withdraw_together`]): the streams of a takeover are
    /// silent until that is done, and one by one each takes 40 ms. Those that come back after the new ones were opened
    /// are kept, not withdrawn (their withdrawal could take the new
    /// announcement down), until the end of the run. The real-time thread
    /// hands sends back one by one, in slot order ([`Returned::Send`]); a
    /// list of them is taken in its order too.
    pub(crate) fn take_back(&mut self, items: impl Iterator<Item = Returned<N::Send>>) {
        let (mut gone, mut removed) = (Vec::new(), Vec::new());
        for item in items {
            match item {
                Returned::Send {
                    slot,
                    send,
                    why: LetGo::Superseded,
                } => gone.extend(self.superseded_send(slot, send)),
                Returned::Send {
                    slot,
                    send,
                    why: LetGo::Removed,
                } => {
                    gone.push(send);
                    removed.push(slot);
                }
                Returned::Sends(old) => {
                    for old in old {
                        gone.extend(self.superseded_send(self.superseded.len(), old));
                    }
                }
                Returned::Feed(_) | Returned::Clock(_) => {}
            }
        }
        if !gone.is_empty() {
            N::Send::withdraw_together(gone);
        }
        // Withdrawn now: a send of a removed one's stream may open.
        for slot in removed {
            if let Some(at) = self.withdrawing.iter().position(|(was, _)| *was == slot) {
                self.withdrawing.remove(at);
                self.relabel_withdrawn();
            }
        }
    }

    /// A send held for a withdrawal that has ended waits for nothing but
    /// the clock from now on (it opens at the next look if there is one).
    fn relabel_withdrawn(&mut self) {
        for slot in 0..self.sends.len() {
            let Some(host) = &self.sends[slot] else {
                continue;
            };
            let ended = matches!(host.waiting, Some(Waiting::Withdrawal { .. }))
                && self.held_by(&host.spec).is_none();
            if let (true, Some(host)) = (ended, &mut self.sends[slot]) {
                host.waiting = Some(Waiting::Clock);
            }
        }
    }

    /// An old send back from the takeover: given again to be withdrawn, or
    /// kept.
    fn superseded_send(&mut self, slot: usize, old: N::Send) -> Option<N::Send> {
        match self.reopen {
            Reopen::Withdrawing { .. } => self.reopen = Reopen::due_now(i64::MIN),
            Reopen::Due { .. } => {}
            Reopen::No => {
                self.superseded.push((slot, old));
                return None;
            }
        }
        Some(old)
    }

    /// At the end of the run, once the real-time thread has dropped (and so
    /// withdrawn) the new sends: lets go of the old sends kept by
    /// [`Main::take_back`]. `announced(slot)` says whether the new session
    /// in the old send's slot was announced. If it was, the old one is left
    /// announced: the new one's withdrawal, with the same session id, has
    /// taken the stream down. If it never was (the run ended before its first packet), the
    /// old one is withdrawn, or it would stay listed until each receiver's
    /// announcement timeout.
    pub(crate) fn let_go_superseded(&mut self, announced: impl Fn(usize) -> bool) {
        for (slot, mut send) in self.superseded.drain(..) {
            if announced(slot) {
                send.leave_announced();
            }
        }
    }

    /// A PTP lock heard after the start takes the card's clock only once
    /// steady enough to follow; a noisy one is told of once.
    pub(crate) fn watch_late_ptp(&mut self, now: i64) {
        if self.clock == CardClock::Ptp || !self.net.has_ptp() {
            return;
        }
        let locked = self.net.ptp_model().is_some();
        match self.late_ptp.judge(locked, self.net.ptp_jitter_ns(), now) {
            LateLock::Take => self.take_ptp(now),
            LateLock::TooNoisy { jitter_ns } => self.to_tell.push(Told::LateLockTooNoisy {
                jitter_ns,
                kept: self.clock,
            }),
            LateLock::Wait => {}
        }
    }

    /// While the card is on PTP: tells when the lock is lost, and when it is
    /// back.
    fn watch_ptp(&mut self) {
        let lost = self.clock == CardClock::Ptp && self.net.ptp_model().is_none();
        if !lost && self.clock == CardClock::Ptp {
            self.followed = self.net.ptp_grandmaster();
        }
        if lost != std::mem::replace(&mut self.ptp_lost, lost) {
            let grandmaster = self.followed.clone();
            self.to_tell.push(match lost {
                true => Told::PtpLost { grandmaster },
                false => Told::PtpAgain { grandmaster },
            });
        }
    }

    /// PTP locked during a run that started without it: the card moves to
    /// PTP and every receive is started again under it.
    pub(crate) fn take_ptp(&mut self, now: i64) {
        let Some(source) = self.net.ptp_clock() else {
            return;
        };
        let grandmaster = self.net.ptp_grandmaster();
        self.tell(ToEngine::Clock(Clock::Source(source)));
        let has_sends = self.sends.iter().any(Option::is_some);
        let on_engine = self.sends.iter().flatten().any(|s| s.description.is_some());
        if on_engine {
            self.tell(ToEngine::Sends(Vec::new()));
            self.reopen = Reopen::Withdrawing { asked_ns: now };
        } else if has_sends {
            // None to withdraw: open them under PTP at once.
            self.reopen = Reopen::due_now(now);
        }
        for send in self.sends.iter_mut().flatten() {
            send.description = None;
            // Each waits for PTP now, but one held for a withdrawal stays held.
            if !matches!(send.waiting, Some(Waiting::Withdrawal { .. })) {
                send.waiting = Some(Waiting::Clock);
            }
        }
        self.clock = CardClock::Ptp;
        self.clock_owner = None;
        for receive in &mut self.receives {
            receive.running = None;
            receive.refused = None;
            receive.hold_until = 0;
            receive.join_wait = JOIN_FIRST_WAIT_NS;
            receive.join_failed = None;
            receive.rejoining = false;
            receive.silence = Silence::NotFound;
        }
        self.to_tell.push(Told::TookPtp {
            grandmaster,
            has_sends,
        });
    }

    /// Opens the sends again under PTP once the old ones are back (or were
    /// waited for long enough) and PTP gives a model. Each send that fails
    /// is told of and tried again later, waiting longer each time; the
    /// sends that opened, and the receives, carry on meanwhile.
    pub(crate) fn reopen_sends(&mut self, now: i64) {
        if let Reopen::Withdrawing { asked_ns } = self.reopen {
            if stop_waiting_for_sends(asked_ns, now) {
                self.to_tell.push(Told::SendsNotBack);
                self.reopen = Reopen::due_now(now);
            }
        }
        let Reopen::Due {
            next_try_ns,
            wait_ns,
        } = self.reopen
        else {
            return;
        };
        if now < next_try_ns {
            return;
        }
        let Some(model) = self.net.ptp_model() else {
            return;
        };
        let (opened, failed) = self.open_every_send(model);
        if failed.is_empty() {
            if opened {
                self.to_tell.push(Told::SendsReopened);
                let jitter_ns = self.net.ptp_jitter_ns();
                if noisy(jitter_ns) {
                    self.to_tell.push(Told::SendsOnNoisyLock { jitter_ns });
                }
            }
            self.reopen = Reopen::No;
            return;
        }
        for (send, name, error) in failed {
            self.to_tell.push(Told::ReopenFailed {
                send,
                name,
                error,
                wait_ns,
            });
        }
        self.reopen = Reopen::Due {
            next_try_ns: now + wait_ns,
            wait_ns: (wait_ns * 2).min(REOPEN_MOST_WAIT_NS),
        };
    }

    /// Opens every send not open yet under PTP on `model`, each in its
    /// slot, and hands each to the real-time thread: whether any was
    /// opened, and the id, name and error of each that failed (it keeps the
    /// error, and is tried again by the next try of [`Main::reopen_sends`]).
    fn open_every_send(&mut self, model: ClockModel) -> (bool, Vec<(SendId, String, String)>) {
        let mut any = false;
        let mut failed = Vec::new();
        for slot in 0..self.sends.len() {
            let Some(host) = &self.sends[slot] else {
                continue;
            };
            if host.description.is_some() || self.held_by(&host.spec).is_some() {
                continue;
            }
            let opened = self.net.open_send(&host.spec, true, model);
            let Some(host) = &mut self.sends[slot] else {
                continue;
            };
            match opened {
                Ok((send, description)) => {
                    host.description = Some(description);
                    host.waiting = None;
                    any = true;
                    self.hand_send(slot, send);
                }
                Err(error) => {
                    host.waiting = Some(Waiting::Failed(error.clone()));
                    failed.push((host.id, host.spec.name.clone(), error));
                }
            }
        }
        (any, failed)
    }

    /// The clock a send opened now goes on: PTP's model while the card
    /// follows a locked PTP (and under it), this Mac's while it follows
    /// that; none while it waits for a clock or follows a stream's own.
    fn send_clock(&mut self) -> Option<(bool, ClockModel)> {
        self.follow_sleeps();
        match self.clock {
            CardClock::Ptp => self.net.ptp_model().map(|model| (true, model)),
            CardClock::Mac => self.mac_model.map(|model| (false, model)),
            CardClock::Waiting | CardClock::Stream => None,
        }
    }

    /// Moves this Mac's model on by any sleep of the machine not yet acted
    /// on, as the real-time thread moves its own and the library's
    /// free-running sends move theirs: a send opened after a sleep is cut
    /// from the card as those opened before it are.
    fn follow_sleeps(&mut self) {
        #[cfg(test)]
        let slept = self.slept_for_test.take().or_else(|| self.sleeps.check());
        #[cfg(not(test))]
        let slept = self.sleeps.check();
        if let (Some(slept), Some(model)) = (slept, &mut self.mac_model) {
            model.ptp_ref = model.ptp_ref.saturating_add(slept);
        }
    }

    /// The next look at the clock finds that the machine slept `slept_ns`.
    #[cfg(test)]
    pub(crate) fn sleep_for_test(&mut self, slept_ns: i64) {
        self.slept_for_test = Some(slept_ns);
    }

    /// Opens the host's sends that wait for a clock, once there is one (not
    /// during a takeover: that opens them all). One that fails is tried
    /// again after [`REOPEN_FIRST_WAIT_NS`].
    pub(crate) fn open_waiting_sends(&mut self, now: i64) {
        if self.reopen != Reopen::No {
            return;
        }
        let Some((with_ptp, model)) = self.send_clock() else {
            return;
        };
        for slot in 0..self.sends.len() {
            let Some(host) = &self.sends[slot] else {
                continue;
            };
            if host.description.is_some() || now < host.retry_ns {
                continue;
            }
            if let Some(held) = self.held_by(&host.spec) {
                if let Some(host) = &mut self.sends[slot] {
                    host.waiting = Some(held);
                }
                continue;
            }
            let opened = self.net.open_send(&host.spec, with_ptp, model);
            let Some(host) = &mut self.sends[slot] else {
                continue;
            };
            match opened {
                Ok((send, description)) => {
                    host.description = Some(description);
                    host.waiting = None;
                    self.hand_send(slot, send);
                }
                Err(error) => {
                    host.waiting = Some(Waiting::Failed(error));
                    host.retry_ns = now + REOPEN_FIRST_WAIT_NS;
                }
            }
        }
    }

    /// The slot of the host's feed `id`.
    fn feed_slot(&self, id: FeedId) -> Result<usize, BridgeError> {
        self.receives
            .iter()
            .position(|receive| receive.id == Some(id))
            .ok_or(BridgeError::UnknownId)
    }

    /// The slot of the host's send `id`.
    fn send_slot(&self, id: SendId) -> Result<usize, BridgeError> {
        self.sends
            .iter()
            .position(|send| send.as_ref().is_some_and(|send| send.id == id))
            .ok_or(BridgeError::UnknownId)
    }

    /// Whether there is room for one more host's feed:
    /// [`BridgeError::Full`] when the capacity is taken.
    pub(crate) fn room_for_feed(&self) -> Result<(), BridgeError> {
        let free = self.receives.iter().any(|receive| receive.id.is_none());
        if free || self.receives.len() < self.capacity.feeds {
            return Ok(());
        }
        Err(BridgeError::Full {
            capacity: self.capacity.feeds,
        })
    }

    /// Whether there is room for one more host's send, as
    /// [`Main::room_for_feed`].
    pub(crate) fn room_for_send(&self) -> Result<(), BridgeError> {
        if self.sends.iter().any(Option::is_none) || self.sends.len() < self.capacity.sends {
            return Ok(());
        }
        Err(BridgeError::Full {
            capacity: self.capacity.sends,
        })
    }

    /// One feed an input: [`BridgeError::Map`], naming both feeds and the
    /// first input they share, when feed `name`'s `map` names an input
    /// another feed (running or waiting) takes; the host removes that one
    /// first. A channel not heard clashes with nothing.
    pub(crate) fn inputs_free(&self, name: &str, map: &[Option<u16>]) -> Result<(), BridgeError> {
        let taken = map
            .iter()
            .flatten()
            .filter(|&&input| input != NO_INPUT)
            .find_map(|input| {
                let other = self.receives.iter().find(|r| r.map.contains(input))?;
                Some((other, input))
            });
        match taken {
            Some((other, input)) => Err(BridgeError::Map(format!(
                "feed \"{name}\" names input {}, which feed \"{}\" already takes",
                *input as u32 + 1,
                other.name
            ))),
            None => Ok(()),
        }
    }

    /// Adds a host's feed in a free receive slot. It is joined on the
    /// passes that follow, once described ([`Main::look_after`]); until
    /// then it is silent, not found.
    pub(crate) fn add_feed(&mut self, spec: FeedSpec) -> Result<FeedId, BridgeError> {
        let map = feed_map(&spec.map, self.card_channels.0)?;
        let free = self.receives.iter().position(|r| r.id.is_none());
        if free.is_none() && self.receives.len() >= self.capacity.feeds {
            return Err(BridgeError::Full {
                capacity: self.capacity.feeds,
            });
        }
        self.inputs_free(&spec.name, &spec.map)?;
        let slot = match free {
            Some(slot) => slot,
            None => {
                self.receives.push(Receive::free());
                self.receives.len() - 1
            }
        };
        let id = FeedId(self.next_feed);
        self.next_feed += 1;
        let mut receive = Receive::mapped(spec.name, map);
        receive.id = Some(id);
        receive.sources = spec.sources;
        self.receives[slot] = receive;
        self.net.describe(slot, spec.description);
        Ok(id)
    }

    /// Gives a host's feed its stream's description now (none: it is not
    /// found). A stream received under another description is left at
    /// once, and joined again under this one on the next pass. For a host
    /// that wants a change acted on at once; to keep a running stream until
    /// its packets stop, use [`Main::remember_description`].
    pub(crate) fn describe_feed(
        &mut self,
        id: FeedId,
        description: Option<StreamInfo>,
        sources: Vec<Ipv4Addr>,
    ) -> Result<(), BridgeError> {
        let slot = self.feed_slot(id)?;
        let changed = self.receives[slot].running.as_ref().is_some_and(|running| {
            Some(&running.stream) != description.as_ref() || running.sources != sources
        });
        if changed {
            self.leave(slot);
            let receive = &mut self.receives[slot];
            receive.silence = Silence::NotFound;
            receive.rejoining = false;
            receive.told = None;
            receive.hold_until = 0;
            receive.join_wait = JOIN_FIRST_WAIT_NS;
            receive.join_failed = None;
        }
        self.receives[slot].sources = sources;
        self.net.describe(slot, description);
        Ok(())
    }

    /// Records the latest description of a host's feed's stream (none: not
    /// found) and leaves a running stream alone: only its packets stopping
    /// ends it, and it is joined again from the description remembered
    /// then; or its sender starting afresh in a way that only the
    /// description remembered can read ([`Main::follow_sender`]).
    /// For a host that follows a browser and wants a stream heard for as
    /// long as its packets come (as `anyway card` does); for a feed not
    /// running it does what [`Main::describe_feed`] does.
    pub(crate) fn remember_description(
        &mut self,
        id: FeedId,
        description: Option<StreamInfo>,
        sources: Vec<Ipv4Addr>,
    ) -> Result<(), BridgeError> {
        let slot = self.feed_slot(id)?;
        if description.is_some() {
            self.receives[slot].sources = sources;
        }
        self.net.describe(slot, description);
        Ok(())
    }

    /// Takes a host's feed off the card and leaves its stream; its slot is
    /// free for the next feed.
    pub(crate) fn remove_feed(&mut self, id: FeedId) -> Result<(), BridgeError> {
        let slot = self.feed_slot(id)?;
        self.leave(slot);
        self.receives[slot] = Receive::free();
        self.net.describe(slot, None);
        Ok(())
    }

    /// Whether send `spec` may be added, as far as can be known before it
    /// is opened: [`check_send`], and [`BridgeError::Spec`], naming both,
    /// when it is the same stream as a send the bridge has (open or waiting
    /// to open): the same name, the same group and port, or the same session
    /// id, each as asked or as it would be by default. Receivers would take
    /// two such sends for one session.
    pub(crate) fn send_acceptable(&self, spec: &SendSpec) -> Result<(), BridgeError> {
        check_send(spec)?;
        for other in self.sends.iter().flatten().map(|host| &host.spec) {
            if let Some(same) = self.same_stream(other, spec) {
                return Err(BridgeError::Spec(format!(
                    "send \"{}\" is the same stream as send \"{}\": {same}",
                    spec.name, other.name
                )));
            }
        }
        Ok(())
    }

    /// How `spec` would be the same stream as `other` to a receiver, if it
    /// would: the same name, the same group and port, or the same session
    /// id (each with the defaults resolved).
    fn same_stream(&self, other: &SendSpec, spec: &SendSpec) -> Option<String> {
        let interface = self.net.interface();
        let group = |spec: &SendSpec| {
            let group = spec
                .destination
                .unwrap_or_else(|| default_group(interface, &spec.name));
            (group, spec.port)
        };
        let id = |spec: &SendSpec| {
            spec.session_id
                .unwrap_or_else(|| session_id(interface, &spec.name))
        };
        if other.name == spec.name {
            Some("the same name".to_string())
        } else if group(other) == group(spec) {
            let (group, port) = group(spec);
            Some(format!("the same group and port, {group}:{port}"))
        } else if id(other) == id(spec) {
            Some(format!("the same session id, {}", id(spec)))
        } else {
            None
        }
    }

    /// The removed send not withdrawn yet that `spec` is the same stream
    /// as, if there is one: `spec` is not opened before it is withdrawn.
    fn held_by(&self, spec: &SendSpec) -> Option<Waiting> {
        self.withdrawing
            .iter()
            .find(|(_, old)| self.same_stream(old, spec).is_some())
            .map(|(_, old)| Waiting::Withdrawal {
                of: old.name.clone(),
            })
    }

    /// Adds a host's send in a free send slot: opened at once on the clock
    /// in force and handed to the real-time thread, or, with no clock yet
    /// (or during a takeover), kept and opened once there is one. Refused
    /// first as [`Main::send_acceptable`] says.
    pub(crate) fn add_send(&mut self, spec: SendSpec) -> Result<SendId, BridgeError> {
        self.send_acceptable(&spec)?;
        send_outputs(&spec.name, &spec.outputs, self.card_channels.1)?;
        let slot = match self.sends.iter().position(Option::is_none) {
            Some(slot) => slot,
            None if self.sends.len() < self.capacity.sends => {
                self.sends.push(None);
                self.sends.len() - 1
            }
            None => {
                return Err(BridgeError::Full {
                    capacity: self.capacity.sends,
                })
            }
        };
        let mut host = HostSend {
            id: SendId(self.next_send),
            spec,
            description: None,
            waiting: None,
            retry_ns: i64::MIN,
        };
        if !self.net.has_ptp() && self.mac_model.is_none() {
            // No clock will come: kept, and said why.
            host.waiting = Some(Waiting::NoClock);
        } else if let Some(held) = self.held_by(&host.spec) {
            // Opened by `Main::open_waiting_sends` once the other is withdrawn.
            host.waiting = Some(held);
        } else if self.reopen == Reopen::No {
            if let Some((with_ptp, model)) = self.send_clock() {
                let (send, description) = self
                    .net
                    .open_send(&host.spec, with_ptp, model)
                    .map_err(BridgeError::Send)?;
                host.description = Some(description);
                self.hand_send(slot, send);
            }
        }
        if host.description.is_none() {
            // Kept for a clock to come (none yet, or a takeover going on).
            host.waiting.get_or_insert(Waiting::Clock);
        }
        self.next_send += 1;
        let id = host.id;
        self.sends[slot] = Some(host);
        Ok(id)
    }

    /// The card's (inputs, outputs) the feeds and sends need: the highest
    /// input any feed's map names plus one, the highest output any send
    /// takes plus one (0 for a side none uses).
    pub(crate) fn needs(&self) -> (u32, u32) {
        let inputs = self
            .receives
            .iter()
            .flat_map(|receive| receive.map.iter())
            .filter(|&&input| input != NO_INPUT)
            .map(|&input| input as u32 + 1)
            .max()
            .unwrap_or(0);
        let outputs = self
            .sends
            .iter()
            .flatten()
            .flat_map(|send| send.spec.outputs.iter())
            .map(|&output| output as u32 + 1)
            .max()
            .unwrap_or(0);
        (inputs, outputs)
    }

    /// Stops a host's send: the real-time thread hands it back, and it is
    /// withdrawn as it drops here ([`Main::take_back`]).
    pub(crate) fn remove_send(&mut self, id: SendId) -> Result<(), BridgeError> {
        let slot = self.send_slot(id)?;
        if let Some(host) = self.sends[slot].take() {
            if host.description.is_some() {
                self.tell(ToEngine::Unsend(slot));
                self.withdrawing.push((slot, host.spec));
            }
        }
        Ok(())
    }

    /// What may be done about receive `slot`'s stream at another rate
    /// than the card's ([`may_hear`]).
    fn rate_choice(&self, slot: usize) -> RateChoice {
        if self.rate_mismatch == RateMismatch::Keep {
            return RateChoice::Keep;
        }
        let Some(fixed) = &self.rate_fixed else {
            return RateChoice::Open;
        };
        match (&fixed.first, self.receives[slot].id) {
            (Some((first, why)), Some(feed)) if *first == feed => RateChoice::Refused(why.clone()),
            _ => RateChoice::Refused(MatchRefusal::Fixed {
                rate: self.format.rate(),
                by: fixed.by.clone(),
            }),
        }
    }

    /// The move of the card's rate asked in this pass, if one was: the
    /// program stops the card's thread, asks the card for the rate
    /// ([`CardHost::set_rate`](crate::CardHost::set_rate)), starts the
    /// thread again at the rate the card then has, and says what came of
    /// it ([`Main::rerated`]).
    pub(crate) fn rerate_asked(&self) -> Option<u32> {
        self.rerate.as_ref().map(|ask| ask.rate)
    }

    /// The card's sound server has not answered yet whether the move
    /// asked ([`Main::rerate_asked`]) may be made
    /// ([`CardHost::may_move`](crate::CardHost::may_move) was pending):
    /// nothing is moved, refused or fixed, and the feed is looked after
    /// afresh on the next pass, which asks again if it still should (no
    /// send started meanwhile, the feed still there and its stream still
    /// at that rate).
    pub(crate) fn rerate_later(&mut self) {
        self.rerate = None;
    }

    /// Tests only: a move to `rate` asked, for feed 0 in slot 0 (whose
    /// stream is `stream`), as [`Main::look_after`] asks one.
    #[cfg(test)]
    pub(crate) fn ask_rerate(&mut self, rate: u32, stream: StreamInfo) {
        self.rerate = Some(Rerate {
            slot: 0,
            feed: FeedId::for_tests(0),
            rate,
            stream,
            card: CardClock::Ptp,
            locked: true,
            noisy: false,
        });
    }

    /// What came of the move asked ([`Main::rerate_asked`]): the card runs
    /// at `moved` now (told, [`Told::Matched`]; the stream is heard on the
    /// next pass), or it refused the rate (none: the feed is silent,
    /// [`MatchRefusal::NotOffered`]). Either way the rate is fixed. If the
    /// real-time thread was started again, its queue is `to_engine`, and
    /// whatever was on the old one, sends removed and not yet withdrawn
    /// among it, was dropped with it (a send withdraws as it drops); none
    /// when the refusal was certain and the thread was left running.
    pub(crate) fn rerated(
        &mut self,
        moved: Result<CardFormat, MatchRefusal>,
        remade: bool,
        to_engine: Option<SyncSender<ToEngine<N::Send>>>,
    ) {
        if let Some(to_engine) = to_engine {
            self.to_engine = to_engine;
            self.outbox = Outbox::new();
            if !self.withdrawing.is_empty() {
                self.withdrawing.clear();
                self.relabel_withdrawn();
            }
            // The engine keeps its clock; told again in case PTP took the
            // card in this pass and the old thread stopped before it read
            // so.
            if let (CardClock::Ptp, Some(ptp)) = (self.clock, self.net.ptp_clock()) {
                self.tell(ToEngine::Clock(Clock::Source(ptp)));
            }
        }
        let Some(ask) = self.rerate.take() else {
            return;
        };
        let here = self
            .receives
            .get(ask.slot)
            .filter(|r| r.id == Some(ask.feed));
        let name = here.map(|receive| receive.name.clone());
        match moved {
            Ok(format) => {
                let was = self.format.rate();
                self.set_format(format);
                self.rerates += 1;
                self.matched_from = Some(was);
                self.fix_rate(name.clone(), None);
                // The move is carried out in the pass that asked it, before
                // any request of the host's: the feed that asked is there.
                debug_assert!(name.is_some(), "the feed that asked a re-rate is gone");
                if let (Some(name), Some(receive)) = (name, self.receives.get_mut(ask.slot)) {
                    receive.refused = None;
                    receive.hold_until = 0;
                    self.to_tell.push(Told::Matched {
                        feed: ask.feed,
                        name,
                        rate: format.rate(),
                        was,
                        remade,
                    });
                }
            }
            Err(why) => {
                self.fix_rate(None, Some((ask.feed, why.clone())));
                if name.is_some() {
                    let silence = Silence::Rate {
                        rate: ask.rate,
                        card: self.format.rate(),
                        refused: Some(why),
                    };
                    let Rerate {
                        slot,
                        stream,
                        card,
                        locked,
                        noisy,
                        ..
                    } = ask;
                    self.refuse(slot, &stream, card, locked, noisy, silence);
                }
            }
        }
    }

    /// What the host said of its sound server ([`CardHost::news`](crate::CardHost::news)),
    /// to be told.
    pub(crate) fn card_news(&mut self, news: CardNews) {
        let card = self.format.rate();
        let told = match news {
            CardNews::NotTaken { graph } => Told::GraphStayed {
                rate: card,
                was: self.matched_from,
                by: self.rate_fixed.as_ref().and_then(|fixed| fixed.by.clone()),
                graph,
            },
            CardNews::MatchLost { graph } => Told::MatchLost { graph, card },
            CardNews::MatchRegained => Told::MatchRegained { rate: card },
            CardNews::NotStarted => Told::NotStarted { rate: card },
            CardNews::SharedGraphOverridden { programs } => Told::SharedGraphOverridden {
                programs,
                rate: card,
            },
            CardNews::NotDriving => {
                self.not_driving += 1;
                Told::NotDriving
            }
        };
        self.to_tell.push(told);
    }

    /// Fixes the card's rate for the run (as it is now), chosen by feed
    /// `by`, or kept after the refusal `first` gives.
    fn fix_rate(&mut self, by: Option<String>, first: Option<(FeedId, MatchRefusal)>) {
        self.rate_fixed = Some(FixedRate { by, first });
    }

    /// Leaves receive `slot` silent for `silence`, refused under what it
    /// was asked under (asked again when that changes); a match refused is
    /// told and counted once for each reason, as the silence is.
    fn refuse(
        &mut self,
        slot: usize,
        stream: &StreamInfo,
        card: CardClock,
        locked: bool,
        noisy: bool,
        silence: Silence,
    ) {
        let receive = &mut self.receives[slot];
        receive.refused = Some(Refusal {
            stream: stream.clone(),
            card,
            locked,
            noisy,
        });
        let refused = match &silence {
            Silence::Rate {
                rate,
                card,
                refused: Some(why),
            } => Some((*rate, *card, why.clone())),
            _ => None,
        };
        let told = receive.silent(silence, Some(stream));
        let newly = told.is_some();
        self.to_tell.extend(told);
        if let (true, Some((rate, card, why)), Some(feed)) = (newly, refused, receive.id) {
            self.match_refusals += 1;
            self.to_tell.push(Told::MatchRefused {
                feed,
                name: receive.name.clone(),
                rate,
                card,
                why,
            });
        }
    }

    /// Takes receive `slot` off the card and leaves its stream (its session
    /// drops here); the card holds the last model of its clock if it gave
    /// the card's.
    fn leave(&mut self, slot: usize) {
        if let Some(running) = self.receives[slot].running.take() {
            if running.fed {
                self.tell(ToEngine::Unfeed(slot));
            }
        }
        if self.clock_owner == Some(slot) {
            self.tell(ToEngine::Clock(Clock::Held));
            self.clock = CardClock::Waiting;
            self.clock_owner = None;
        }
    }

    /// Looks after receive `slot`: drops it when its packets stopped, gives
    /// the card its clock once settled, starts it when it is found.
    pub(crate) fn look_after(&mut self, slot: usize, now: i64) {
        if self.receives[slot].id.is_none() {
            return;
        }
        if self.receives[slot].running.is_some() {
            self.check_running(slot, now);
            return;
        }
        let receive = &self.receives[slot];
        let Some(stream) = self.net.find(slot) else {
            if receive.silence != Silence::Stopped {
                self.receives[slot].silence = Silence::NotFound;
            }
            return;
        };
        // Another stream's clock is about to time the card.
        let pending = self.receives.iter().any(|r| {
            r.running
                .as_ref()
                .is_some_and(|running| running.as_clock && !running.fed)
        });
        let card = match self.clock {
            CardClock::Waiting if pending => CardClock::Stream,
            clock => clock,
        };
        let locked = self.net.ptp_model().is_some();
        let jitter = self.net.ptp_jitter_ns();
        let noisy = locked && noisy(jitter);
        let receive = &mut self.receives[slot];
        // Waiting to try a start again, and the stream changed: at once.
        if receive
            .join_failed
            .as_ref()
            .is_some_and(|failed| *failed != stream)
        {
            receive.join_failed = None;
            receive.join_wait = JOIN_FIRST_WAIT_NS;
            receive.hold_until = 0;
        }
        // The card's rate is about to move: nothing is started at the rate
        // it has now.
        if self.rerate.is_some() {
            return;
        }
        let receive = &self.receives[slot];
        if !ask_again(
            receive.refused.as_ref(),
            &stream,
            card,
            locked,
            noisy,
            receive.hold_until,
            now,
        ) {
            return;
        }
        let timing = predict_timing(
            self.options.stream_clock,
            &stream.ref_clock,
            self.domain,
            locked,
            jitter,
        );
        let offer = Offer::new(stream.channels, stream.sample_rate, &stream.ref_clock);
        let range = self.receives[slot].range;
        let width = self.receives[slot].map.len() as u32;
        let choice = self.rate_choice(slot);
        let hearing = may_hear(
            width,
            self.format.rate(),
            offer,
            self.domain,
            card,
            &timing,
            &choice,
        );
        let as_clock = match hearing {
            Hearing::Yes => false,
            Hearing::AsClock => true,
            Hearing::Later => return,
            Hearing::Match { rate } => {
                let sending: Vec<String> = self
                    .sends
                    .iter()
                    .flatten()
                    .map(|send| send.spec.name.clone())
                    .collect();
                match (sending.is_empty(), self.receives[slot].id) {
                    // Asked of the card at the end of the pass.
                    (true, Some(feed)) => {
                        self.rerate = Some(Rerate {
                            slot,
                            feed,
                            rate,
                            stream,
                            card,
                            locked,
                            noisy,
                        });
                    }
                    // Sends never move: the rate is kept, and fixed.
                    _ => {
                        let why = MatchRefusal::Sends { names: sending };
                        let first = self.receives[slot].id.map(|feed| (feed, why.clone()));
                        self.fix_rate(None, first);
                        let silence = Silence::Rate {
                            rate,
                            card: self.format.rate(),
                            refused: Some(why),
                        };
                        self.refuse(slot, &stream, card, locked, noisy, silence);
                    }
                }
                return;
            }
            Hearing::No(silence) => {
                self.refuse(slot, &stream, card, locked, noisy, silence);
                return;
            }
        };
        // The first feed the card's clock can carry chooses its rate.
        if self.rate_fixed.is_none() && self.rate_mismatch == RateMismatch::Match {
            self.fix_rate(Some(self.receives[slot].name.clone()), None);
        }
        let with_ptp = self.net.has_ptp() && names_our_ptp(&stream.ref_clock, self.domain);
        let sources = self.receives[slot].sources.clone();
        let session = match self.net.start(&stream, &sources, with_ptp, self.options) {
            Ok(session) => session,
            // Never final: tried again after a wait that grows.
            Err(error) => {
                let receive = &mut self.receives[slot];
                receive.refused = None;
                receive.hold_until = now.saturating_add(receive.join_wait);
                receive.join_wait = (receive.join_wait * 2).min(JOIN_MOST_WAIT_NS);
                receive.join_failed = Some(stream.clone());
                let told = receive.silent(Silence::Failed(error), Some(&stream));
                self.to_tell.extend(told);
                return;
            }
        };
        // The lock moved between asking and starting: drop it and ask again
        // after a while, so a lock flickering about the threshold does not
        // join and leave the stream every pass.
        if session.timing_is_ptp() != matches!(timing, Timing::Ptp) {
            self.receives[slot].hold_until = now + HOLD_OFF_NS;
            return;
        }
        let restarts = session.restarts();
        let receive = &mut self.receives[slot];
        receive.last = session.stats();
        receive.refused = None;
        receive.join_wait = JOIN_FIRST_WAIT_NS;
        receive.join_failed = None;
        if let (false, Some(feed)) = (receive.rejoining, receive.id) {
            receive.told = None;
            self.to_tell.push(Told::Receiving {
                feed,
                stream: stream.clone(),
                range,
                as_clock,
            });
        }
        // The feed is told its packets' length, so that a stream sent in
        // longer packets than the card's is read later by the difference
        // (`line::feed_least_delay`).
        let feed = (!as_clock).then(|| {
            session
                .feed(&receive.map)
                .with_packet_frames(stream.frames_per_packet)
        });
        receive.running = Some(Running {
            session,
            stream: stream.clone(),
            sources,
            started_ns: now,
            fed: feed.is_some(),
            as_clock,
            interface_away: false,
            away_seen_ns: None,
            away_since_ns: None,
            restarts,
            restarted_ns: None,
            held: false,
        });
        receive.silence = if as_clock {
            Silence::ClockSettling
        } else {
            Silence::NotFound
        };
        if let Some(feed) = feed {
            self.tell(ToEngine::Feed { slot, feed });
        }
    }

    /// Follows the sender of the running receive `slot` through a restart.
    ///
    /// Its packets come on, so nothing else would end the receive, but they
    /// may be read only by another description (a new media clock offset,
    /// or a new format): if the host has remembered such a one, the stream
    /// is left here, to be joined under it (true). The description alone is
    /// not enough: the stream must have restarted lately ([`RESTARTED_NS`]), or
    /// be one its session cannot play ([`Session::held`]), so that one that comes early, or is wrong, does
    /// not end a stream that plays. Nor does one that names other sources:
    /// the packets of those it was joined for must have stopped, for
    /// [`SOURCES_MOVED_NS`].
    ///
    /// Otherwise the feed is made again, so that how far it reads is said
    /// again (`InputFeed`), and a held stream is told as silent, once.
    fn follow_sender(&mut self, slot: usize, now: i64) -> bool {
        let found = self.net.find(slot);
        let receive = &mut self.receives[slot];
        let Some(running) = &mut receive.running else {
            return false;
        };
        let restarts = running.session.restarts();
        let held = running.session.held();
        let ptp = running.session.timing_is_ptp();
        let again = restarts != std::mem::replace(&mut running.restarts, restarts);
        if again {
            running.restarted_ns = Some(now);
        }
        let lately = |at| now.saturating_sub(at) <= RESTARTED_NS;
        let moved = held || running.restarted_ns.is_some_and(lately);
        let heard = running.session.last_packet_ns();
        let elsewhere = receive.sources != running.sources
            && heard.is_some_and(|heard| now - heard > SOURCES_MOVED_NS);
        let other = |new: &StreamInfo| reads_otherwise(&running.stream, new, ptp, self.domain);
        if found.is_some_and(|new| elsewhere || (moved && other(&new))) {
            self.leave(slot);
            let receive = &mut self.receives[slot];
            receive.silence = Silence::NotFound;
            receive.rejoining = false;
            receive.told = None;
            receive.hold_until = 0;
            return true;
        }
        let mut feed = None;
        if running.fed && again {
            feed = Some(
                running
                    .session
                    .feed(&receive.map)
                    .with_packet_frames(running.stream.frames_per_packet),
            );
        }
        if held != std::mem::replace(&mut running.held, held) {
            let (stream, as_clock) = (running.stream.clone(), running.as_clock);
            let told = if held {
                receive.silent(Silence::AwaitingDescription, Some(&stream))
            } else {
                receive.told = None;
                receive.silence = Silence::NotFound;
                receive.id.map(|feed| Told::Receiving {
                    feed,
                    stream,
                    range: receive.range,
                    as_clock,
                })
            };
            self.to_tell.extend(told);
        }
        if let Some(feed) = feed {
            self.tell(ToEngine::Feed { slot, feed });
        }
        false
    }

    fn check_running(&mut self, slot: usize, now: i64) {
        let Some(running) = &mut self.receives[slot].running else {
            return;
        };
        // While its interface is away the library holds the session and
        // joins the group again once the interface is back (retrying a
        // join that fails): kept, and its packets waited for from the
        // last moment it was seen away. Dropping it would throw that away.
        running.interface_away = running.session.interface_away();
        if running.interface_away {
            running.away_seen_ns = Some(now);
            running.away_since_ns.get_or_insert(now);
        } else {
            running.away_since_ns = None;
        }
        // Away too long: dropped and joined again, not held for good.
        let away_too_long = running
            .away_since_ns
            .is_some_and(|since| now - since > AWAY_MOST_NS);
        let since = running
            .session
            .last_packet_ns()
            .unwrap_or(running.started_ns)
            .max(running.started_ns)
            .max(running.away_seen_ns.unwrap_or(i64::MIN));
        let (stopped, heard) = (running.session.stopped(), running.session.last_packet_ns());
        if stopped || away_too_long || now - since > QUIET_NS {
            self.leave(slot);
            let receive = &mut self.receives[slot];
            receive.rejoining = true;
            let told = receive.silent(Silence::Stopped, None);
            self.to_tell.extend(told);
            return;
        }
        if self.receives[slot].rejoining && heard.is_some() {
            let receive = &mut self.receives[slot];
            receive.rejoining = false;
            receive.told = None;
            if let Some(feed) = receive.id {
                self.to_tell.push(Told::PacketsAgain {
                    feed,
                    name: receive.name.clone(),
                });
            }
        }
        if self.follow_sender(slot, now) {
            // Joined again at once, under what the host remembered.
            self.look_after(slot, now);
            return;
        }
        let Some(running) = &self.receives[slot].running else {
            return;
        };
        if running.as_clock && !running.fed {
            let clock = running.session.clock();
            if running.session.settled()
                && clock.clock().is_some()
                && self.clock == CardClock::Waiting
            {
                let feed = running
                    .session
                    .feed(&self.receives[slot].map)
                    .with_packet_frames(running.stream.frames_per_packet);
                self.tell(ToEngine::Clock(Clock::Source(clock)));
                self.tell(ToEngine::Feed { slot, feed });
                self.clock = CardClock::Stream;
                self.clock_owner = Some(slot);
                if let Some(running) = &mut self.receives[slot].running {
                    running.fed = true;
                }
                if let Some(feed) = self.receives[slot].id {
                    self.to_tell.push(Told::FollowsStream {
                        feed,
                        name: self.receives[slot].name.clone(),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::net::Ipv4Addr;
    use std::rc::Rc;
    use std::sync::mpsc::sync_channel;

    use anyway_stream::clock::MediaClock;
    use anyway_stream::proto::pcm::Encoding;
    use anyway_stream::proto::sdp::RefClock;
    use anyway_stream::ring::ring;

    use crate::line::NO_INPUT;
    use crate::rt::{Capacity, LetGo};
    use crate::state::{BridgeError, FeedSpec, SendSpec};

    const S: i64 = 1_000_000_000;
    const T0: i64 = 100 * S;

    /// A clock that always gives the same model.
    struct Fixed(ClockModel);

    impl ClockSource for Fixed {
        fn clock(&self) -> Option<ClockModel> {
            Some(self.0)
        }
        fn try_clock(&self) -> Option<Option<ClockModel>> {
            Some(Some(self.0))
        }
    }

    fn model() -> ClockModel {
        ClockModel::fixed(0, 0)
    }

    /// What a fake session does, as the test sets it.
    #[derive(Default)]
    struct SessionState {
        last_packet_ns: Option<i64>,
        stopped: bool,
        settled: bool,
        /// The library says the interface it comes in on is away.
        away: bool,
        /// The stream's restarts, and whether the library holds its audio.
        restarts: u64,
        held: bool,
    }

    struct FakeSession {
        ptp: bool,
        state: Rc<RefCell<SessionState>>,
        clock: Arc<dyn ClockSource>,
    }

    impl Session for FakeSession {
        fn timing_is_ptp(&self) -> bool {
            self.ptp
        }
        fn stats(&self) -> ReceiverStats {
            ReceiverStats::default()
        }
        fn late_kept(&self) -> u64 {
            0
        }
        fn last_packet_ns(&self) -> Option<i64> {
            self.state.borrow().last_packet_ns
        }
        fn stopped(&self) -> bool {
            self.state.borrow().stopped
        }
        fn settled(&self) -> bool {
            self.state.borrow().settled
        }
        fn interface_away(&mut self) -> bool {
            self.state.borrow().away
        }
        fn restarts(&self) -> u64 {
            self.state.borrow().restarts
        }
        fn held(&mut self) -> bool {
            self.state.borrow().held
        }
        fn clock(&self) -> Arc<dyn ClockSource> {
            self.clock.clone()
        }
        fn feed(&self, map: &[u16]) -> InputFeed {
            InputFeed::new(
                map.into(),
                ring(map.len(), 4_800).1,
                MediaClock {
                    sample_rate: 48_000,
                    offset: 0,
                },
                480,
            )
        }
    }

    /// A send; says whether it was let go without a withdrawal, and whether
    /// it was withdrawn (dropped without being let go).
    struct FakeSend {
        left_announced: Rc<Cell<bool>>,
        withdrawn: Rc<Cell<bool>>,
        /// Primed before it was handed over.
        primed: bool,
    }

    impl Superseded for FakeSend {
        fn leave_announced(&mut self) {
            self.left_announced.set(true);
        }
    }

    impl Prime for FakeSend {
        fn prime(&mut self) {
            self.primed = true;
        }
    }

    impl Drop for FakeSend {
        fn drop(&mut self) {
            if !self.left_announced.get() {
                self.withdrawn.set(true);
            }
        }
    }

    struct FakePtp {
        locked: bool,
        jitter_ns: f64,
        clock: Arc<dyn ClockSource>,
    }

    #[derive(Default)]
    struct FakeNet {
        ptp: Option<FakePtp>,
        streams: Vec<StreamInfo>,
        /// The name of the stream each receive slot looks for.
        names: Vec<String>,
        /// The description the host gave each slot, if it gave one: found
        /// instead of a stream by name.
        described: Vec<Option<StreamInfo>>,
        /// Each send opened alone: (name, under PTP, on model).
        send_opens: Vec<(String, bool, ClockModel)>,
        /// Each session started: (stream name, timed by the PTP service).
        starts: Vec<(String, bool)>,
        /// The sources each start tried was for.
        sources: Vec<Vec<Ipv4Addr>>,
        /// Each session's state, in the order started.
        sessions: Vec<Rc<RefCell<SessionState>>>,
        /// The clock of each stream-timed session, in the order started.
        clocks: Vec<Arc<dyn ClockSource>>,
        /// Sessions start timed otherwise than predicted (the lock moved).
        timing_flips: bool,
        /// Opens to fail before one succeeds.
        failing_opens: usize,
        /// Starts (joins) to fail before one succeeds.
        failing_starts: usize,
        /// Starts tried, those that failed included.
        start_tries: usize,
        /// The PTP service locks at this look at its model (from 1).
        lock_at_look: Option<usize>,
        /// Looks at the PTP service's model so far.
        looks: Cell<usize>,
    }

    impl Network for FakeNet {
        type Session = FakeSession;
        type Send = FakeSend;
        fn interface(&self) -> Ipv4Addr {
            Ipv4Addr::new(192, 0, 2, 1)
        }
        fn has_ptp(&self) -> bool {
            self.ptp.is_some()
        }
        fn ptp_model(&self) -> Option<ClockModel> {
            self.looks.set(self.looks.get() + 1);
            let late = self.lock_at_look.is_some_and(|n| self.looks.get() >= n);
            self.ptp
                .as_ref()
                .filter(|p| p.locked || late)
                .map(|_| model())
        }
        fn ptp_jitter_ns(&self) -> f64 {
            self.ptp.as_ref().map_or(0.0, |p| p.jitter_ns)
        }
        fn ptp_grandmaster(&self) -> String {
            "00-00-00-ff-fe-00-00-01".into()
        }
        fn ptp_follow(&self) -> Option<(String, f64)> {
            let ptp = self.ptp.as_ref()?;
            Some((self.ptp_grandmaster(), ptp.jitter_ns))
        }
        fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>> {
            self.ptp.as_ref().map(|p| p.clock.clone())
        }
        fn find(&self, slot: usize) -> Option<StreamInfo> {
            if let Some(described) = self.described.get(slot) {
                return described.clone();
            }
            let name = self.names.get(slot)?;
            self.streams.iter().find(|s| s.name == *name).cloned()
        }
        fn describe(&mut self, slot: usize, description: Option<StreamInfo>) {
            if self.described.len() <= slot {
                self.described.resize(slot + 1, None);
            }
            self.described[slot] = description;
        }
        fn start(
            &mut self,
            stream: &StreamInfo,
            sources: &[Ipv4Addr],
            with_ptp: bool,
            options: ReceiveOptions,
        ) -> Result<FakeSession, String> {
            self.sources.push(sources.to_vec());
            self.start_tries += 1;
            if self.failing_starts > 0 {
                self.failing_starts -= 1;
                return Err("Can't assign requested address (os error 49)".into());
            }
            let locked = self.ptp_model().is_some();
            let predicted = predict_timing(
                options.stream_clock,
                &stream.ref_clock,
                0,
                locked,
                self.ptp_jitter_ns(),
            );
            let ptp = matches!(predicted, Timing::Ptp) != self.timing_flips;
            let state = Rc::new(RefCell::new(SessionState::default()));
            let clock: Arc<dyn ClockSource> = Arc::new(Fixed(model()));
            self.starts.push((stream.name.clone(), with_ptp));
            self.sessions.push(state.clone());
            self.clocks.push(clock.clone());
            Ok(FakeSession { ptp, state, clock })
        }
        fn open_send(
            &mut self,
            spec: &SendSpec,
            with_ptp: bool,
            model: ClockModel,
        ) -> Result<(FakeSend, StreamInfo), String> {
            self.send_opens.push((spec.name.clone(), with_ptp, model));
            if self.failing_opens > 0 {
                self.failing_opens -= 1;
                return Err("no route to the group".into());
            }
            let send = FakeSend {
                left_announced: Rc::default(),
                withdrawn: Rc::default(),
                primed: false,
            };
            let channels = spec.outputs.len() as u16;
            Ok((
                send,
                stream(&spec.name, channels, 1, RefClock::PtpTraceable),
            ))
        }
    }

    fn stream(name: &str, channels: u16, version: u64, ref_clock: RefClock) -> StreamInfo {
        StreamInfo {
            name: name.into(),
            origin: Ipv4Addr::new(192, 0, 2, 1),
            session_id: 1,
            session_version: version,
            destination: Ipv4Addr::new(239, 69, 0, 1),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: 48_000,
            channels,
            frames_per_packet: 48,
            ref_clock,
            media_clock_offset: Some(0),
            source: None,
        }
    }

    fn ptp(locked: bool, jitter_ns: f64) -> Option<FakePtp> {
        Some(FakePtp {
            locked,
            jitter_ns,
            clock: Arc::new(Fixed(model())),
        })
    }

    struct Bench {
        main: Main<FakeNet>,
        commands: Receiver<ToEngine<FakeSend>>,
        back: SyncSender<Returned<FakeSend>>,
        returned: Receiver<Returned<FakeSend>>,
    }

    /// The receives are 2 channels each, on inputs 1-2, 3-4... With
    /// `with_send`, one send ("S", outputs 1-2) added at start, opened on
    /// the clock there is (if one; on this Mac's under `CardClock::Mac`),
    /// its opening and its command forgotten.
    fn bench(mut net: FakeNet, clock: CardClock, names: &[&str], with_send: bool) -> Bench {
        net.names = names.iter().map(|name| name.to_string()).collect();
        let (to_engine, commands) = sync_channel(64);
        let (back, returned) = sync_channel(64);
        let receives = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let first = 2 * i as u32 + 1;
                Receive::new(name.to_string(), Span { first, size: 2 })
            })
            .collect();
        let main = Main::new(
            net,
            0,
            ReceiveOptions::default(),
            clock,
            receives,
            to_engine,
        );
        let mut b = Bench {
            main,
            commands,
            back,
            returned,
        };
        if with_send {
            b.main.capacity.sends = 1;
            b.main.card_channels = (16, 16);
            if clock == CardClock::Mac {
                b.main.mac_model = Some(model());
            }
            let failing = std::mem::take(&mut b.main.net.failing_opens);
            b.main.add_send(send_of("S", &[0, 1])).unwrap();
            b.main.net.failing_opens = failing;
            b.main.net.send_opens.clear();
            b.sent();
        }
        b
    }

    /// Opens of the sends tried since the bench was made.
    fn opens(b: &Bench) -> usize {
        b.main.net.send_opens.len()
    }

    /// Send slot 0's old send, handed back after a takeover.
    fn superseded(send: FakeSend) -> Returned<FakeSend> {
        Returned::Send {
            slot: 0,
            send,
            why: LetGo::Superseded,
        }
    }

    impl Bench {
        /// One pass of the main loop at `now`.
        fn pass(&mut self, now: i64) {
            self.main.housekeeping(&self.returned, now);
            for slot in 0..self.main.receives.len() {
                self.main.look_after(slot, now);
            }
        }

        /// The commands sent since last asked, in words.
        fn sent(&self) -> Vec<String> {
            let mut said = Vec::new();
            while let Ok(command) = self.commands.try_recv() {
                said.push(match command {
                    ToEngine::Feed { slot, .. } => format!("feed {slot}"),
                    ToEngine::Unfeed(slot) => format!("unfeed {slot}"),
                    ToEngine::Clock(Clock::Source(_)) => "clock".into(),
                    ToEngine::Clock(Clock::Held) => "hold".into(),
                    ToEngine::Clock(_) => "other clock".into(),
                    ToEngine::Sends(sends) => format!("sends {}", sends.len()),
                    ToEngine::Send { slot, .. } => format!("send {slot}"),
                    ToEngine::Unsend(slot) => format!("unsend {slot}"),
                });
            }
            said
        }

        fn starts(&self) -> usize {
            self.main.net.starts.len()
        }
    }

    /// A bench for a host's feeds and sends: none at start, room for
    /// `capacity`, on a card of 16 inputs and 16 outputs.
    fn host_bench(net: FakeNet, clock: CardClock, capacity: Capacity) -> Bench {
        let mut b = bench(net, clock, &[], false);
        b.main.capacity = capacity;
        b.main.card_channels = (16, 16);
        b
    }

    /// Stream `name` (2 channels, timed by PTP) onto inputs 1-2.
    fn feed_of(name: &str, version: u64) -> FeedSpec {
        FeedSpec {
            name: name.into(),
            description: Some(stream(name, 2, version, RefClock::PtpTraceable)),
            sources: vec![],
            map: vec![Some(0), Some(1)],
        }
    }

    fn send_of(name: &str, outputs: &[u16]) -> SendSpec {
        SendSpec {
            name: name.into(),
            destination: None,
            port: 5004,
            outputs: outputs.to_vec(),
            session_id: None,
            late_burst: true,
            fragments: true,
        }
    }

    fn old_send(withdrawn: &Rc<Cell<bool>>) -> FakeSend {
        FakeSend {
            left_announced: Rc::default(),
            withdrawn: withdrawn.clone(),
            primed: false,
        }
    }

    #[test]
    fn each_clock_policy_starts_ptp_waits_and_starts_the_card_as_it_says() {
        let gm = Some(1);
        let ptp = ClockPolicy::Ptp {
            grandmaster_priority1: gm,
        };
        let or_stream = ClockPolicy::PtpOrStream {
            grandmaster_priority1: None,
        };
        let or_mac = ClockPolicy::PtpOrMac {
            grandmaster_priority1: gm,
        };
        // The PTP service, and whether one that cannot start is done without.
        assert_eq!(ptp_to_start(ptp), Some((gm, false)));
        assert_eq!(ptp_to_start(or_stream), Some((None, true)));
        assert_eq!(ptp_to_start(or_mac), Some((gm, true)));
        assert_eq!(ptp_to_start(ClockPolicy::Mac), None);
        assert_eq!(ptp_to_start(ClockPolicy::StreamClock), None);
        // The wait for a lock.
        assert_eq!(lock_wait(ptp, 15), Some(15));
        assert_eq!(lock_wait(ptp, 0), Some(0));
        assert_eq!(lock_wait(or_stream, 15), Some(15));
        assert_eq!(lock_wait(or_stream, 0), None);
        assert_eq!(lock_wait(or_mac, 15), None);
        assert_eq!(lock_wait(ClockPolicy::Mac, 15), None);
        assert_eq!(lock_wait(ClockPolicy::StreamClock, 15), None);
        // The clock the card starts on, locked or not.
        assert_eq!(start_clock(ptp, true), Ok(CardClock::Ptp));
        assert_eq!(start_clock(ptp, false), Err(BridgeError::NoMaster));
        assert_eq!(start_clock(or_stream, true), Ok(CardClock::Ptp));
        assert_eq!(start_clock(or_stream, false), Ok(CardClock::Waiting));
        for locked in [false, true] {
            assert_eq!(start_clock(or_mac, locked), Ok(CardClock::Mac));
            assert_eq!(start_clock(ClockPolicy::Mac, locked), Ok(CardClock::Mac));
            assert_eq!(
                start_clock(ClockPolicy::StreamClock, locked),
                Ok(CardClock::Waiting)
            );
        }
    }

    #[test]
    fn the_start_waits_for_a_lock_asking_after_each_look_that_found_none() {
        // A PTP service that could not start: no look, no watch.
        let watched = Cell::new(0);
        let net = FakeNet::default();
        let waited = wait_for_lock(
            &net,
            15,
            || T0,
            || {},
            || {
                watched.set(watched.get() + 1);
                true
            },
        );
        assert_eq!((waited, watched.get()), (Waited::TimedOut, 0));
        // Locked at the first look: never watched.
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let waited = wait_for_lock(
            &net,
            15,
            || T0,
            || {},
            || {
                watched.set(watched.get() + 1);
                true
            },
        );
        assert_eq!((waited, watched.get()), (Waited::Locked, 0));
        // Locked at the second look: watched once, after the first and
        // before the second, then paused.
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            lock_at_look: Some(2),
            ..FakeNet::default()
        };
        let said = RefCell::new(Vec::new());
        let waited = wait_for_lock(
            &net,
            15,
            || T0,
            || {
                said.borrow_mut()
                    .push(format!("pause after look {}", net.looks.get()))
            },
            || {
                said.borrow_mut()
                    .push(format!("watch after look {}", net.looks.get()));
                true
            },
        );
        assert_eq!(waited, Waited::Locked);
        assert_eq!(*said.borrow(), ["watch after look 1", "pause after look 1"]);
        assert_eq!(net.looks.get(), 2);
        // Watch saying no gives the wait up at once.
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let paused = Cell::new(0);
        let waited = wait_for_lock(&net, 15, || T0, || paused.set(paused.get() + 1), || false);
        assert_eq!(
            (waited, paused.get(), net.looks.get()),
            (Waited::GaveUp, 0, 1)
        );
        // No lock in the time: watched after each look but the last.
        let clock = Cell::new(T0);
        let watched = Cell::new(0);
        let waited = wait_for_lock(
            &net,
            1,
            || clock.get(),
            || clock.set(clock.get() + S / 10),
            || {
                watched.set(watched.get() + 1);
                true
            },
        );
        assert_eq!((waited, watched.get()), (Waited::TimedOut, 10));
    }

    #[test]
    fn a_running_feed_whose_description_is_remembered_lost_runs_until_its_packets_stop() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 1, sends: 0 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let id = b.main.add_feed(feed_of("A", 1)).unwrap();
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        b.main.take_told();
        // Lost from the browser while its packets come: it runs on.
        b.main.remember_description(id, None, vec![]).unwrap();
        for s in 1..4 {
            b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(T0 + s * S);
            b.pass(T0 + s * S);
        }
        assert!(b.sent().is_empty());
        assert!(b.main.receives[0].running.is_some());
        assert!(b.main.take_told().is_empty());
        // Its packets stop: left, and said once; not joined while lost.
        b.pass(T0 + 3 * S + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0"]);
        assert!(matches!(
            &b.main.take_told()[..],
            [Told::Silent { silence: Silence::Stopped, name, .. }] if name == "A"
        ));
        b.pass(T0 + 10 * S);
        assert_eq!(b.starts(), 1);
        assert_eq!(b.main.receives[0].silence, Silence::Stopped);
        // Found again: joined quietly from the remembered description, and
        // its packets said to arrive again.
        b.main
            .remember_description(id, feed_of("A", 1).description, vec![])
            .unwrap();
        b.pass(T0 + 11 * S);
        assert_eq!(b.starts(), 2);
        assert_eq!(b.sent(), ["feed 0"]);
        b.main.net.sessions[1].borrow_mut().last_packet_ns = Some(T0 + 12 * S);
        b.pass(T0 + 12 * S);
        assert_eq!(
            b.main.take_told(),
            [Told::PacketsAgain {
                feed: FeedId(0),
                name: "A".into()
            }]
        );
        assert_eq!(
            b.main.remember_description(FeedId(9), None, vec![]),
            Err(BridgeError::UnknownId)
        );
    }

    /// A sender that comes back on another offset before the feed gives it
    /// up is joined again from the description remembered: once it has
    /// restarted, not for the description alone.
    #[test]
    fn a_running_feed_follows_its_sender_to_another_offset() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = host_bench(net, CardClock::Ptp, Capacity { feeds: 1, sends: 0 });
        let id = b.main.add_feed(feed_of("A", 1)).unwrap();
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        b.main.take_told();
        let heard = |b: &Bench, n: usize, at: i64| {
            b.main.net.sessions[n].borrow_mut().last_packet_ns = Some(at);
        };

        // The description comes before the sender restarts: played on.
        let mut new = feed_of("A", 1).description.unwrap();
        new.media_clock_offset = Some(77);
        b.main
            .remember_description(id, Some(new.clone()), vec![])
            .unwrap();
        heard(&b, 0, T0 + S);
        b.pass(T0 + S);
        assert_eq!((b.starts(), b.sent().len()), (1, 0));

        // It restarts: joined again in the same pass, and told.
        heard(&b, 0, T0 + 2 * S);
        b.main.net.sessions[0].borrow_mut().restarts = 1;
        b.pass(T0 + 2 * S);
        assert_eq!(b.starts(), 2);
        assert_eq!(b.sent(), ["unfeed 0", "feed 0"]);
        assert!(matches!(
            &b.main.take_told()[..],
            [Told::Receiving { stream, .. }] if *stream == new
        ));

        // A restart on the same offset: the feed is made again, no more.
        heard(&b, 1, T0 + 3 * S);
        b.main.net.sessions[1].borrow_mut().restarts = 1;
        b.pass(T0 + 3 * S);
        b.pass(T0 + 3 * S + 1);
        assert_eq!((b.starts(), b.sent()), (2, vec!["feed 0".to_string()]));
        assert!(b.main.take_told().is_empty());

        // Held with no other description: silent, told once.
        heard(&b, 1, T0 + 4 * S);
        b.main.net.sessions[1].borrow_mut().held = true;
        b.pass(T0 + 4 * S);
        b.pass(T0 + 4 * S + 1);
        assert_eq!(b.main.receives[0].silence, Silence::AwaitingDescription);
        assert!(matches!(
            &b.main.take_told()[..],
            [Told::Silent {
                silence: Silence::AwaitingDescription,
                ..
            }]
        ));
        // One of another group is not the stream whose packets come.
        let mut elsewhere = new.clone();
        elsewhere.media_clock_offset = Some(78);
        elsewhere.port += 2;
        b.main
            .remember_description(id, Some(elsewhere), vec![])
            .unwrap();
        b.pass(T0 + 4 * S + 2);
        assert_eq!(b.starts(), 2);
        // Its timestamps agree again: heard, and told.
        b.main.net.sessions[1].borrow_mut().held = false;
        b.pass(T0 + 4 * S + 3);
        assert!(matches!(
            &b.main.take_told()[..],
            [Told::Receiving { stream, .. }] if *stream == new
        ));
        assert!(b.sent().is_empty());
    }

    #[test]
    fn a_ptp_lock_lost_and_back_is_told_once_each() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = host_bench(net, CardClock::Ptp, Capacity { feeds: 0, sends: 0 });
        let grandmaster = b.main.net.ptp_grandmaster();
        b.pass(T0);
        assert!(b.main.take_told().is_empty());
        b.main.net.ptp.as_mut().unwrap().locked = false;
        b.pass(T0 + S);
        b.pass(T0 + 2 * S);
        assert!(b.main.ptp_lost);
        let told = Told::PtpLost {
            grandmaster: grandmaster.clone(),
        };
        assert_eq!(b.main.take_told(), [told]);
        b.main.net.ptp.as_mut().unwrap().locked = true;
        b.pass(T0 + 3 * S);
        b.pass(T0 + 4 * S);
        assert!(!b.main.ptp_lost);
        assert_eq!(b.main.take_told(), [Told::PtpAgain { grandmaster }]);
        // Not a card on another clock.
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let mut b = host_bench(net, CardClock::Mac, Capacity { feeds: 0, sends: 0 });
        b.pass(T0);
        assert!(!b.main.ptp_lost && b.main.take_told().is_empty());
    }

    /// One harmless restart does not leave a stream open to any description
    /// that comes later: only for [`RESTARTED_NS`] is it taken for the
    /// restarted sender's.
    #[test]
    fn a_description_long_after_a_restart_ends_no_stream_that_plays() {
        for (after, starts) in [(RESTARTED_NS, 2), (RESTARTED_NS + 1, 1), (3_600 * S, 1)] {
            let net = FakeNet {
                ptp: ptp(true, 1_000.0),
                ..FakeNet::default()
            };
            let mut b = host_bench(net, CardClock::Ptp, Capacity { feeds: 1, sends: 0 });
            let id = b.main.add_feed(feed_of("A", 1)).unwrap();
            b.pass(T0);
            let pass = |b: &mut Bench, at: i64| {
                b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(at);
                b.pass(at);
            };
            b.main.net.sessions[0].borrow_mut().restarts = 1;
            pass(&mut b, T0 + S);
            let mut other = feed_of("A", 1).description.unwrap();
            other.media_clock_offset = Some(4);
            b.main
                .remember_description(id, Some(other), vec![])
                .unwrap();
            pass(&mut b, T0 + S + after);
            assert_eq!(b.starts(), starts, "{after} ns after");
        }
    }

    /// The sources of the description go with it to each join, and are kept
    /// while the stream is not found; the stream is joined for others only
    /// once those it was joined for have gone quiet.
    #[test]
    fn a_feed_is_joined_for_the_sources_of_its_description() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = host_bench(net, CardClock::Ptp, Capacity { feeds: 1, sends: 0 });
        let (one, two) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2));
        let stream = feed_of("A", 1).description;
        let mut spec = feed_of("A", 1);
        spec.sources = vec![one];
        let id = b.main.add_feed(spec).unwrap();
        b.pass(T0);
        assert_eq!(b.main.net.sources, [vec![one]]);
        let heard = |b: &Bench, n: usize, at: i64| {
            b.main.net.sessions[n].borrow_mut().last_packet_ns = Some(at);
        };

        // Remembered: another source, while the first still sends.
        let found = stream.clone();
        b.main.remember_description(id, found, vec![two]).unwrap();
        heard(&b, 0, T0 + S);
        b.pass(T0 + S);
        b.pass(T0 + S + SOURCES_MOVED_NS);
        assert_eq!(b.starts(), 1);
        // Not found for a moment, and the first quiet.
        b.main.remember_description(id, None, vec![]).unwrap();
        b.pass(T0 + S + SOURCES_MOVED_NS + 1);
        assert_eq!(b.starts(), 1);
        let found = stream.clone();
        b.main.remember_description(id, found, vec![two]).unwrap();
        b.pass(T0 + S + SOURCES_MOVED_NS + 2);
        assert_eq!(b.main.net.sources, [vec![one], vec![two]]);

        // Described: at once.
        heard(&b, 1, T0 + 2 * S);
        b.main.describe_feed(id, stream.clone(), vec![two]).unwrap();
        b.pass(T0 + 2 * S);
        assert_eq!(b.starts(), 2);
        b.main.describe_feed(id, stream, vec![one, two]).unwrap();
        b.pass(T0 + 2 * S);
        assert_eq!(b.main.net.sources[2], [one, two]);
    }

    #[test]
    fn two_feeds_of_one_name_are_told_apart_by_their_ids() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 2, sends: 0 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let mut ids = Vec::new();
        for map in [vec![Some(0), Some(1)], vec![Some(2), Some(3)]] {
            let mut spec = FeedSpec::new("Stage", map);
            spec.description = Some(stream("Stage", 2, 1, RefClock::PtpTraceable));
            ids.push(b.main.add_feed(spec).unwrap());
        }
        b.pass(T0);
        let told: Vec<FeedId> = b
            .main
            .take_told()
            .into_iter()
            .filter_map(|told| match told {
                Told::Receiving { feed, .. } => Some(feed),
                _ => None,
            })
            .collect();
        assert_eq!(told, ids);
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn a_feed_with_no_description_is_silent_not_found_and_joins_when_described() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 2, sends: 0 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let spec = FeedSpec {
            name: "the host's A".into(),
            description: None,
            sources: vec![],
            map: vec![Some(5), None],
        };
        let id = b.main.add_feed(spec).unwrap();
        for s in 0..3 {
            b.pass(T0 + s * S);
        }
        assert_eq!(b.starts(), 0);
        assert!(b.sent().is_empty());
        assert_eq!(b.main.receives[0].id, Some(id));
        assert_eq!(b.main.receives[0].silence, Silence::NotFound);
        // Named by the host, found or not.
        assert_eq!(b.main.receives[0].name, "the host's A");
        let mut a = stream("A", 2, 1, RefClock::PtpTraceable);
        // Sent in 4 ms packets: the feed is told (its least delay follows).
        a.frames_per_packet = 192;
        b.main.describe_feed(id, Some(a.clone()), vec![]).unwrap();
        b.pass(T0 + 3 * S);
        assert_eq!(b.main.net.starts, [("A".to_string(), true)]);
        let commands: Vec<_> = std::iter::from_fn(|| b.commands.try_recv().ok()).collect();
        match &commands[..] {
            [ToEngine::Feed { slot: 0, feed }] => {
                assert_eq!(*feed.map, [5, NO_INPUT]);
                assert_eq!(feed.packet_frames, 192);
            }
            _ => panic!("its feed, in slot 0"),
        }
        assert!(matches!(
            &b.main.take_told()[..],
            [Told::Receiving { stream, .. }] if *stream == a
        ));
        assert_eq!(
            b.main.describe_feed(FeedId(7), None, vec![]),
            Err(BridgeError::UnknownId)
        );
    }

    #[test]
    fn a_feed_whose_description_changes_is_left_and_joined_again_once() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 1, sends: 0 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let id = b.main.add_feed(feed_of("A", 1)).unwrap();
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(T0);
        // The same description again changes nothing.
        let same = feed_of("A", 1).description;
        b.main.describe_feed(id, same, vec![]).unwrap();
        b.pass(T0 + 1);
        assert!(b.sent().is_empty());
        assert_eq!(b.starts(), 1);
        // A new version: off the card and the stream left at once.
        b.main
            .describe_feed(id, feed_of("A", 2).description, vec![])
            .unwrap();
        assert_eq!(b.sent(), ["unfeed 0"]);
        assert_eq!(Rc::strong_count(&b.main.net.sessions[0]), 1);
        assert!(b.main.receives[0].running.is_none());
        // Joined again on the next pass, and only once.
        b.pass(T0 + 2);
        assert_eq!(b.starts(), 2);
        assert_eq!(b.sent(), ["feed 0"]);
        for s in 1..6 {
            b.main.net.sessions[1].borrow_mut().last_packet_ns = Some(T0 + s * S);
            b.pass(T0 + s * S);
        }
        assert_eq!(b.starts(), 2);
        assert!(b.sent().is_empty());
    }

    #[test]
    fn a_removed_feed_is_unfed_and_its_session_dropped_off_the_real_time_thread() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 2, sends: 0 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let a = b.main.add_feed(feed_of("A", 1)).unwrap();
        let mut spec_b = feed_of("B", 1);
        spec_b.map = vec![Some(2), Some(3)];
        let id_b = b.main.add_feed(spec_b).unwrap();
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0", "feed 1"]);
        b.main.remove_feed(a).unwrap();
        assert_eq!(b.sent(), ["unfeed 0"]);
        // The session was dropped here, on the main thread.
        assert_eq!(Rc::strong_count(&b.main.net.sessions[0]), 1);
        assert_eq!(b.main.receives[0].id, None);
        // The feed the real-time thread hands back is dropped here too.
        let back = b.main.net.sessions.len();
        b.back
            .try_send(Returned::Feed(InputFeed::span(
                0,
                2,
                ring(2, 4_800).1,
                MediaClock {
                    sample_rate: 48_000,
                    offset: 0,
                },
                480,
            )))
            .ok()
            .unwrap();
        for s in 1..6 {
            b.main.net.sessions[1].borrow_mut().last_packet_ns = Some(T0 + s * S);
            b.pass(T0 + s * S);
        }
        assert!(b.returned.try_recv().is_err());
        // Nothing else moved: B runs on, A is not joined again.
        assert_eq!(b.main.net.sessions.len(), back);
        assert!(b.sent().is_empty());
        assert_eq!(b.main.receives[1].id, Some(id_b));
        assert!(b.main.receives[1].running.is_some());
        assert_eq!(b.main.remove_feed(a), Err(BridgeError::UnknownId));
        // The next feed takes the free slot, under a new id.
        let c = b.main.add_feed(feed_of("C", 1)).unwrap();
        assert!(c != a && c != id_b);
        assert_eq!(b.main.receives[0].id, Some(c));
        b.pass(T0 + 6 * S);
        assert_eq!(b.main.net.starts.last().unwrap().0, "C");
        assert_eq!(b.sent(), ["feed 0"]);
    }

    #[test]
    fn a_feed_naming_an_input_another_feed_takes_is_refused_until_that_feed_is_removed() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 3, sends: 0 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let a = b.main.add_feed(feed_of("A", 1)).unwrap();
        b.pass(T0);
        // Running or waiting, A takes inputs 1-2: B on 2-3 is refused,
        // naming both feeds and the first input they share.
        let spec = |name: &str, map: Vec<Option<u16>>| FeedSpec {
            name: name.into(),
            description: None,
            sources: vec![],
            map,
        };
        let refused = b.main.add_feed(spec("B", vec![None, Some(2), Some(1)]));
        assert_eq!(
            refused,
            Err(BridgeError::Map(
                "feed \"B\" names input 2, which feed \"A\" already takes".into()
            ))
        );
        // A channel not heard clashes with nothing; disjoint inputs are taken.
        let c = b
            .main
            .add_feed(spec("C", vec![None, Some(2), Some(3)]))
            .unwrap();
        let waiting = b.main.add_feed(spec("D", vec![Some(3)]));
        assert_eq!(
            waiting,
            Err(BridgeError::Map(
                "feed \"D\" names input 4, which feed \"C\" already takes".into()
            ))
        );
        // Once A is removed, its inputs are free.
        b.main.remove_feed(a).unwrap();
        b.main.add_feed(spec("B", vec![Some(1), Some(0)])).unwrap();
        b.main.remove_feed(c).unwrap();
        b.main.add_feed(spec("D", vec![Some(3)])).unwrap();
    }

    #[test]
    fn a_feed_added_past_the_capacity_is_refused_with_the_capacity() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 1, sends: 1 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let a = b.main.add_feed(feed_of("A", 1)).unwrap();
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        assert_eq!(
            b.main.add_feed(feed_of("B", 1)),
            Err(BridgeError::Full { capacity: 1 })
        );
        assert_eq!(b.main.receives.len(), 1);
        assert_eq!(b.main.receives[0].id, Some(a));
        b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(T0 + S);
        b.pass(T0 + S);
        assert_eq!(b.starts(), 1);
        assert!(b.sent().is_empty());
        // The same for sends.
        b.main.add_send(send_of("Out", &[0, 1])).unwrap();
        assert_eq!(
            b.main.add_send(send_of("More", &[2, 3])),
            Err(BridgeError::Full { capacity: 1 })
        );
        assert_eq!(b.sent(), ["send 0"]);
        assert_eq!(b.main.net.send_opens.len(), 1);
        // A map past the card, or a card output named twice: refused,
        // nothing kept.
        b.main.remove_feed(a).unwrap();
        assert_eq!(b.sent(), ["unfeed 0"]);
        let past = FeedSpec {
            name: "past".into(),
            description: None,
            sources: vec![],
            map: vec![Some(16)],
        };
        assert_eq!(
            b.main.add_feed(past),
            Err(BridgeError::Map(
                "the map names input 17 of a card with 16".into()
            ))
        );
        assert_eq!(b.main.receives[0].id, None);
        assert_eq!(
            b.main.add_send(send_of("Twice", &[0, 2, 0])),
            Err(BridgeError::Map(
                "send \"Twice\" names card output 1 twice".into()
            ))
        );
        assert!(b.sent().is_empty());
    }

    #[test]
    fn a_send_added_while_running_is_opened_on_the_clock_in_force_and_told_to_the_engine() {
        // Under PTP: on its lock, timed by it.
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let id = b.main.add_send(send_of("Out", &[2, 3])).unwrap();
        assert_eq!(b.sent(), ["send 0"]);
        assert_eq!(b.main.net.send_opens, [("Out".to_string(), true, model())]);
        let send = b.main.sends[0].as_ref().unwrap();
        assert_eq!(send.id, id);
        assert_eq!(send.description.as_ref().unwrap().name, "Out");
        // On this Mac's clock: on its model, without PTP.
        let mac = ClockModel::fixed(5, 7);
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let mut b = host_bench(net, CardClock::Mac, capacity);
        b.main.mac_model = Some(mac);
        b.main.add_send(send_of("Out", &[0, 1])).unwrap();
        assert_eq!(b.sent(), ["send 0"]);
        assert_eq!(b.main.net.send_opens, [("Out".to_string(), false, mac)]);
        // An open that fails is refused and nothing is kept.
        b.main.net.failing_opens = 1;
        assert_eq!(
            b.main.add_send(send_of("Fails", &[0, 1])),
            Err(BridgeError::Send("no route to the group".into()))
        );
        assert!(b.main.sends[1].is_none());
        assert!(b.sent().is_empty());
    }

    #[test]
    fn after_a_sleep_a_send_is_opened_on_this_macs_clock_moved_on_by_it() {
        let mac = ClockModel::fixed(5, 7);
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut b = host_bench(FakeNet::default(), CardClock::Mac, capacity);
        b.main.mac_model = Some(mac);
        b.main.add_send(send_of("Before", &[0, 1])).unwrap();
        // The machine slept 3 s; the real-time thread's clock, and the
        // free-running sends open, move on by it.
        b.main.sleep_for_test(3_000_000_000);
        b.main.add_send(send_of("After", &[2, 3])).unwrap();
        let moved = ClockModel::fixed(5, 7 + 3_000_000_000);
        assert_eq!(
            b.main.net.send_opens,
            [
                ("Before".to_string(), false, mac),
                ("After".to_string(), false, moved)
            ]
        );
        assert_eq!(b.main.mac_model, Some(moved));
        // Awake since: no more moves.
        b.pass(T0);
        assert_eq!(b.main.mac_model, Some(moved));
    }

    #[test]
    fn a_send_added_while_waiting_for_a_clock_opens_when_there_is_one() {
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut b = host_bench(net, CardClock::Waiting, capacity);
        b.main.add_send(send_of("A", &[0, 1])).unwrap();
        for s in 0..3 {
            b.pass(T0 + s * S);
        }
        assert!(b.sent().is_empty());
        assert!(b.main.net.send_opens.is_empty());
        assert!(b.main.sends[0].as_ref().unwrap().description.is_none());
        // PTP locks: once steady it takes the card, and the send opens on
        // it (none was on the real-time thread to withdraw).
        b.main.net.ptp = ptp(true, 1_000.0);
        let locked = T0 + 3 * S;
        for s in 0..4 {
            b.pass(locked + s * S);
        }
        assert_eq!(b.sent(), ["clock", "send 0"]);
        assert_eq!(b.main.net.send_opens, [("A".to_string(), true, model())]);
        let told = b.main.take_told();
        assert!(told.contains(&Told::TookPtp {
            grandmaster: "00-00-00-ff-fe-00-00-01".into(),
            has_sends: true
        }));
        assert!(told.contains(&Told::SendsReopened));
        // On PTP with the lock lost, a new send waits for it to come back.
        b.main.net.ptp = ptp(false, 0.0);
        b.main.add_send(send_of("B", &[2, 3])).unwrap();
        b.pass(locked + 4 * S);
        assert!(b.sent().is_empty());
        b.main.net.ptp = ptp(true, 1_000.0);
        b.pass(locked + 5 * S);
        assert_eq!(b.sent(), ["send 1"]);
        assert_eq!(b.main.net.send_opens.len(), 2);
    }

    /// The sends handed to the real-time thread since last asked: (slot,
    /// primed).
    fn handed(b: &Bench) -> Vec<(usize, bool)> {
        std::iter::from_fn(|| b.commands.try_recv().ok())
            .filter_map(|command| match command {
                ToEngine::Send { slot, send } => Some((slot, send.primed)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_send_reaches_the_real_time_thread_primed() {
        // Added while running, on the clock in force.
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        b.main.add_send(send_of("Out", &[2, 3])).unwrap();
        assert_eq!(handed(&b), [(0, true)]);
        // Opened once a clock comes (a takeover: reopened), and waiting for
        // a lock lost.
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let mut b = host_bench(net, CardClock::Waiting, capacity);
        b.main.add_send(send_of("A", &[0, 1])).unwrap();
        b.main.net.ptp = ptp(true, 1_000.0);
        for s in 0..4 {
            b.pass(T0 + s * S);
        }
        assert_eq!(handed(&b), [(0, true)]);
        b.main.net.ptp = ptp(false, 0.0);
        b.main.add_send(send_of("B", &[2, 3])).unwrap();
        b.pass(T0 + 4 * S);
        b.main.net.ptp = ptp(true, 1_000.0);
        b.pass(T0 + 5 * S);
        assert_eq!(handed(&b), [(1, true)]);
    }

    #[test]
    fn after_a_takeover_every_send_added_since_start_is_reopened() {
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 0, sends: 3 };
        let mut b = host_bench(net, CardClock::Mac, capacity);
        b.main.mac_model = Some(ClockModel::fixed(5, 7));
        let a = b.main.add_send(send_of("A", &[0, 1])).unwrap();
        let gone = b.main.add_send(send_of("B", &[2, 3])).unwrap();
        let c = b.main.add_send(send_of("C", &[4, 5])).unwrap();
        b.main.remove_send(gone).unwrap();
        assert_eq!(b.sent(), ["send 0", "send 1", "send 2", "unsend 1"]);
        assert_eq!(b.main.remove_send(gone), Err(BridgeError::UnknownId));
        // B comes back from the real-time thread: withdrawn at once.
        let withdrawn_b = Rc::new(Cell::new(false));
        b.back
            .try_send(Returned::Send {
                slot: 1,
                send: old_send(&withdrawn_b),
                why: LetGo::Removed,
            })
            .ok()
            .unwrap();
        b.pass(T0);
        assert!(withdrawn_b.get());
        assert!(b.main.superseded.is_empty());
        // PTP locks steadily and takes the card: the sends are withdrawn.
        b.main.net.ptp = ptp(true, 1_000.0);
        let locked = T0 + S;
        for s in 0..4 {
            b.pass(locked + s * S);
        }
        assert_eq!(b.sent(), ["clock", "sends 0"]);
        assert!(matches!(b.main.reopen, Reopen::Withdrawing { .. }));
        // The old ones come back (and are withdrawn as they drop): A and C
        // are opened again under PTP, each in its own slot.
        let (withdrawn_a, withdrawn_c) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        for (slot, withdrawn) in [(0, &withdrawn_a), (2, &withdrawn_c)] {
            b.back
                .try_send(Returned::Send {
                    slot,
                    send: old_send(withdrawn),
                    why: LetGo::Superseded,
                })
                .ok()
                .unwrap();
        }
        b.back.try_send(Returned::Sends(Vec::new())).ok().unwrap();
        b.pass(locked + 4 * S);
        assert_eq!(b.sent(), ["send 0", "send 2"]);
        assert_eq!(
            b.main.net.send_opens[3..],
            [
                ("A".to_string(), true, model()),
                ("C".to_string(), true, model())
            ]
        );
        assert!(withdrawn_a.get() && withdrawn_c.get());
        assert_eq!(b.main.reopen, Reopen::No);
        let ids: Vec<_> = b
            .main
            .sends
            .iter()
            .map(|s| s.as_ref().map(|s| s.id))
            .collect();
        assert_eq!(ids, [Some(a), None, Some(c)]);
        // A send added now takes the free slot, under PTP.
        b.main.add_send(send_of("D", &[6, 7])).unwrap();
        assert_eq!(b.sent(), ["send 1"]);
        assert_eq!(
            b.main.net.send_opens.last().unwrap(),
            &("D".to_string(), true, model())
        );
    }

    #[test]
    fn one_host_send_failing_to_reopen_keeps_the_others_up_and_is_tried_again_alone() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut b = host_bench(net, CardClock::Mac, capacity);
        b.main.mac_model = Some(ClockModel::fixed(5, 7));
        b.main.add_send(send_of("A", &[0, 1])).unwrap();
        b.main.add_send(send_of("B", &[2, 3])).unwrap();
        assert_eq!(b.sent(), ["send 0", "send 1"]);
        b.main.take_ptp(T0);
        assert_eq!(b.sent(), ["clock", "sends 0"]);
        // The first reopen (A's) fails; B opens all the same.
        b.main.net.failing_opens = 1;
        b.pass(T0 + SENDS_BACK_NS);
        assert_eq!(b.sent(), ["send 1"]);
        assert_eq!(
            b.main.reopen,
            Reopen::Due {
                next_try_ns: T0 + SENDS_BACK_NS + REOPEN_FIRST_WAIT_NS,
                wait_ns: 2 * REOPEN_FIRST_WAIT_NS
            }
        );
        assert_eq!(
            b.main.take_told()[1..],
            [
                Told::SendsNotBack,
                Told::ReopenFailed {
                    send: SendId(0),
                    name: "A".into(),
                    error: "no route to the group".into(),
                    wait_ns: REOPEN_FIRST_WAIT_NS
                }
            ]
        );
        let a = b.main.sends[0].as_ref().unwrap();
        assert!(a.description.is_none());
        assert_eq!(
            a.waiting,
            Some(Waiting::Failed("no route to the group".into()))
        );
        let b_send = b.main.sends[1].as_ref().unwrap();
        assert!(b_send.description.is_some() && b_send.waiting.is_none());
        // A alone is tried again, after the first wait, under PTP.
        let opens = b.main.net.send_opens.len();
        b.pass(T0 + SENDS_BACK_NS + REOPEN_FIRST_WAIT_NS - 1);
        assert_eq!(b.main.net.send_opens.len(), opens);
        b.pass(T0 + SENDS_BACK_NS + REOPEN_FIRST_WAIT_NS);
        assert_eq!(b.sent(), ["send 0"]);
        assert_eq!(
            b.main.net.send_opens[opens..],
            [("A".to_string(), true, model())]
        );
        let a = b.main.sends[0].as_ref().unwrap();
        assert!(a.description.is_some() && a.waiting.is_none());
        assert_eq!(b.main.reopen, Reopen::No);
        assert_eq!(b.main.take_told(), [Told::SendsReopened]);
    }

    #[test]
    fn a_send_held_for_a_withdrawal_that_ends_with_no_clock_says_it_waits_for_the_clock() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let first = b.main.add_send(send_of("A", &[0, 1])).unwrap();
        b.main.remove_send(first).unwrap();
        // A of the same stream again: held until the first is withdrawn.
        b.main.add_send(send_of("A", &[0, 1])).unwrap();
        let waiting = |b: &Bench| {
            b.main
                .sends
                .iter()
                .flatten()
                .next()
                .unwrap()
                .waiting
                .clone()
        };
        assert_eq!(waiting(&b), Some(Waiting::Withdrawal { of: "A".into() }));
        // The lock is lost; then the first send comes back and is withdrawn.
        b.main.net.ptp = ptp(false, 0.0);
        b.pass(T0);
        assert_eq!(waiting(&b), Some(Waiting::Withdrawal { of: "A".into() }));
        let handed_back = Returned::Send {
            slot: 0,
            send: FakeSend {
                left_announced: Rc::default(),
                withdrawn: Rc::default(),
                primed: false,
            },
            why: LetGo::Removed,
        };
        b.back.send(handed_back).unwrap();
        b.pass(T0 + S);
        // Nothing holds it now but the clock.
        assert_eq!(waiting(&b), Some(Waiting::Clock));
        // Locked again: it opens.
        b.main.net.ptp = ptp(true, 1_000.0);
        b.pass(T0 + 2 * S);
        assert_eq!(waiting(&b), None);
    }

    #[test]
    fn a_send_not_open_always_says_why_through_a_lock_a_loss_and_a_relock() {
        // Every send: open exactly when it says no reason to wait.
        let said = |b: &Bench| {
            for send in b.main.sends.iter().flatten() {
                assert_eq!(
                    send.description.is_some(),
                    send.waiting.is_none(),
                    "{:?}",
                    send.waiting
                );
            }
            b.main.sends[0].as_ref().unwrap().waiting.clone()
        };
        // No clock yet (PTP not locked): A waits for it.
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 0, sends: 1 };
        let mut b = host_bench(net, CardClock::Waiting, capacity);
        b.main.add_send(send_of("A", &[0, 1])).unwrap();
        assert_eq!(said(&b), Some(Waiting::Clock));
        b.pass(T0);
        assert_eq!(said(&b), Some(Waiting::Clock));
        // PTP locks steadily and takes the card: A opens under it.
        b.main.net.ptp = ptp(true, 1_000.0);
        for s in 1..=5 {
            b.pass(T0 + s * S);
            said(&b);
        }
        assert_eq!(said(&b), None);
        // The lock is lost: the card holds its model, A stays open.
        b.main.net.ptp = ptp(false, 0.0);
        for s in 6..=8 {
            b.pass(T0 + s * S);
            said(&b);
        }
        assert_eq!(said(&b), None);
        // And locks again: nothing to take over, A still open.
        b.main.net.ptp = ptp(true, 1_000.0);
        for s in 9..=13 {
            b.pass(T0 + s * S);
            said(&b);
        }
        assert_eq!(said(&b), None);

        // On this Mac's clock first: A open; PTP takes over and A waits for
        // it while the old send is withdrawn, then opens under it.
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let mut b = host_bench(net, CardClock::Mac, capacity);
        b.main.mac_model = Some(ClockModel::fixed(5, 7));
        b.main.add_send(send_of("A", &[0, 1])).unwrap();
        assert_eq!(said(&b), None);
        b.main.net.ptp = ptp(true, 1_000.0);
        for s in 1..=5 {
            b.pass(T0 + s * S);
        }
        assert!(matches!(b.main.reopen, Reopen::Withdrawing { .. }));
        assert_eq!(said(&b), Some(Waiting::Clock));
        let withdrawn = Rc::new(Cell::new(false));
        b.back
            .try_send(superseded(old_send(&withdrawn)))
            .ok()
            .unwrap();
        b.back.try_send(Returned::Sends(Vec::new())).ok().unwrap();
        b.pass(T0 + 6 * S);
        assert!(withdrawn.get());
        assert_eq!(said(&b), None);
    }

    #[test]
    fn a_send_with_no_clock_to_come_is_kept_and_says_why() {
        // The stream clock: no PTP service, not on this Mac's clock.
        let capacity = Capacity { feeds: 0, sends: 1 };
        let mut b = host_bench(FakeNet::default(), CardClock::Waiting, capacity);
        let id = b.main.add_send(send_of("A", &[0, 1])).unwrap();
        let send = b.main.sends[0].as_ref().unwrap();
        assert_eq!(send.id, id);
        assert_eq!(send.waiting, Some(Waiting::NoClock));
        for s in 0..3 {
            b.pass(T0 + s * S);
        }
        assert!(b.sent().is_empty());
        assert!(b.main.net.send_opens.is_empty());
        assert_eq!(
            b.main.sends[0].as_ref().unwrap().waiting,
            Some(Waiting::NoClock)
        );
    }

    /// Stream `name` (2 channels, timed by PTP) at `rate` Hz.
    fn stream_at(name: &str, rate: u32) -> StreamInfo {
        StreamInfo {
            sample_rate: rate,
            ..stream(name, 2, 1, RefClock::PtpTraceable)
        }
    }

    /// The silences and refusals told since last asked, in order.
    fn rate_told(b: &mut Bench) -> Vec<String> {
        b.main
            .take_told()
            .into_iter()
            .filter_map(|told| match told {
                Told::Silent { name, silence, .. } => Some(format!("{name}: {silence:?}")),
                Told::MatchRefused {
                    name, rate, why, ..
                } => Some(format!("{name} refused at {rate}: {why:?}")),
                _ => None,
            })
            .collect()
    }

    impl Bench {
        /// The program carried out the move asked: the card runs at
        /// `moved` now, or refused (none); a new queue to the real-time
        /// thread.
        fn rerated(&mut self, moved: Option<CardFormat>) {
            let (to_engine, commands) = sync_channel(64);
            self.commands = commands;
            self.main.rerated(
                moved.ok_or(MatchRefusal::NotOffered),
                false,
                Some(to_engine),
            );
        }
    }

    #[test]
    fn under_match_a_card_that_refuses_the_rate_gives_not_offered_and_fixes_its_rate() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream_at("A", 96_000), stream_at("B", 44_100)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A", "B"], false);
        b.main.rate_mismatch = RateMismatch::Match;
        b.pass(T0);
        // A asks for the move; B waits for it (asked nothing this pass).
        assert_eq!(b.main.rerate_asked(), Some(96_000));
        assert!(b.main.receives[1].refused.is_none());
        assert!(rate_told(&mut b).is_empty());
        b.rerated(None);
        assert_eq!(b.main.rerate_asked(), None);
        b.pass(T0 + S / 2);
        assert_eq!(b.starts(), 0);
        let not_offered = Silence::Rate {
            rate: 96_000,
            card: 48_000,
            refused: Some(MatchRefusal::NotOffered),
        };
        let fixed = Silence::Rate {
            rate: 44_100,
            card: 48_000,
            refused: Some(MatchRefusal::Fixed {
                rate: 48_000,
                by: None,
            }),
        };
        assert_eq!(
            rate_told(&mut b),
            [
                format!("A: {not_offered:?}"),
                "A refused at 96000: NotOffered".into(),
                format!("B: {fixed:?}"),
                "B refused at 44100: Fixed { rate: 48000, by: None }".into(),
            ]
        );
        assert_eq!(b.main.match_refusals, 2);
        assert_eq!(b.main.rerates, 0);
        // Asked again (the lock moved), each keeps its reason, told once.
        b.main.net.ptp = ptp(true, 2_000.0);
        for s in 1..5 {
            b.pass(T0 + s * S);
        }
        assert_eq!(b.main.receives[0].silence, not_offered);
        assert_eq!(b.main.receives[1].silence, fixed);
        assert!(rate_told(&mut b).is_empty());
        assert_eq!(b.main.match_refusals, 2);
    }

    #[test]
    fn under_match_a_moved_card_hears_the_stream_and_tells_the_move_once() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream_at("A", 96_000)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.main.rate_mismatch = RateMismatch::Match;
        b.pass(T0);
        assert_eq!(b.main.rerate_asked(), Some(96_000));
        b.rerated(Some(CardFormat::new(96_000, 1000).unwrap()));
        // PTP times the card: the new engine is told its clock again.
        assert_eq!(b.sent(), ["clock"]);
        assert_eq!(b.main.format.rate(), 96_000);
        assert_eq!(b.main.rerates, 1);
        assert!(b.main.take_told().iter().any(|told| matches!(
            told,
            Told::Matched { name, rate: 96_000, was: 48_000, .. } if name == "A"
        )));
        b.pass(T0 + S);
        assert_eq!(b.starts(), 1);
        assert_eq!(b.sent(), ["feed 0"]);
        assert_eq!(b.main.rerate_asked(), None);
        assert_eq!(
            b.main.rate_fixed,
            Some(FixedRate {
                by: Some("A".into()),
                first: None
            })
        );
    }

    /// I1: `--link-offset-ms` is a time: counted again in the card's
    /// frames when the card moves to another rate.
    #[test]
    fn the_link_offset_is_counted_at_the_rate_the_card_moved_to() {
        for (offset_ms, rate, frames) in [(10.0, 96_000, 960), (5.0, 192_000, 960)] {
            let net = FakeNet {
                ptp: ptp(true, 1_000.0),
                streams: vec![stream_at("A", rate)],
                ..FakeNet::default()
            };
            let mut b = bench(net, CardClock::Ptp, &["A"], false);
            b.main.rate_mismatch = RateMismatch::Match;
            b.main.link_offset_ms = Some(offset_ms);
            b.main.set_format(CardFormat::DEFAULT);
            assert_eq!(
                b.main.options.read_behind_frames,
                Some((offset_ms * 48.0) as u32)
            );
            b.pass(T0);
            assert_eq!(b.main.rerate_asked(), Some(rate));
            b.rerated(Some(CardFormat::new(rate, 1000).unwrap()));
            assert_eq!(b.main.options.read_behind_frames, Some(frames), "{rate} Hz");
        }
    }

    #[test]
    fn under_match_a_card_with_an_open_send_is_not_moved_and_the_send_is_untouched() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream_at("A", 96_000)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], true);
        b.main.rate_mismatch = RateMismatch::Match;
        let before = b.main.sends[0].as_ref().unwrap().description.clone();
        assert!(before.is_some());
        b.pass(T0);
        assert_eq!(b.main.rerate_asked(), None);
        assert_eq!(b.starts(), 0);
        assert!(b.sent().is_empty());
        assert_eq!(opens(&b), 0);
        assert_eq!(b.main.sends[0].as_ref().unwrap().description, before);
        assert_eq!(
            b.main.receives[0].silence,
            Silence::Rate {
                rate: 96_000,
                card: 48_000,
                refused: Some(MatchRefusal::Sends {
                    names: vec!["S".into()]
                }),
            }
        );
    }

    #[test]
    fn under_match_the_first_feed_heard_chooses_the_rate_and_a_later_one_is_told_so() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream_at("A", 48_000)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A", "B"], false);
        b.main.rate_mismatch = RateMismatch::Match;
        b.pass(T0);
        assert_eq!(b.starts(), 1);
        assert_eq!(
            b.main.rate_fixed,
            Some(FixedRate {
                by: Some("A".into()),
                first: None
            })
        );
        b.main.net.streams.push(stream_at("B", 96_000));
        b.pass(T0 + S);
        assert_eq!(b.starts(), 1);
        assert_eq!(
            b.main.receives[1].silence,
            Silence::Rate {
                rate: 96_000,
                card: 48_000,
                refused: Some(MatchRefusal::Fixed {
                    rate: 48_000,
                    by: Some("A".into()),
                }),
            }
        );
        // Under keep nothing is fixed, and nothing is refused a match.
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream_at("A", 48_000), stream_at("B", 96_000)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A", "B"], false);
        b.pass(T0);
        assert_eq!(b.main.rate_fixed, None);
        assert_eq!(
            rate_told(&mut b),
            [format!(
                "B: {:?}",
                Silence::Rate {
                    rate: 96_000,
                    card: 48_000,
                    refused: None
                }
            )]
        );
        assert_eq!(b.main.match_refusals, 0);
    }

    #[test]
    fn a_stream_that_cannot_be_heard_is_refused_once_with_the_reason() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 4, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        let want = Silence::Channels {
            stream: 4,
            range: 2,
        };
        let receive = &b.main.receives[0];
        assert_eq!(receive.silence, want);
        assert_eq!(receive.told, Some(want.clone()));
        assert!(receive.refused.is_some());
        assert_eq!(
            b.main.take_told(),
            [Told::Silent {
                feed: FeedId(0),
                name: "A".into(),
                found: Some(stream("A", 4, 1, RefClock::PtpTraceable)),
                range: Span { first: 1, size: 2 },
                silence: want.clone(),
            }]
        );
        // Asked about again and again, it is neither started nor told again.
        for s in 1..10 {
            b.pass(T0 + s * S);
        }
        assert_eq!(b.starts(), 0);
        assert_eq!(b.main.receives[0].told, Some(want));
        assert!(b.main.take_told().is_empty());
        assert!(b.sent().is_empty());
    }

    #[test]
    fn a_refused_stream_is_asked_again_when_its_description_or_the_lock_changes() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 4, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.starts(), 0);
        // A new version of the description, with the range's two channels.
        b.main.net.streams = vec![stream("A", 2, 2, RefClock::PtpTraceable)];
        b.pass(T0 + S);
        assert_eq!(b.starts(), 1);
        assert_eq!(b.sent(), ["feed 0"]);

        // Refused for a noisy lock; asked again once the lock is steady.
        let net = FakeNet {
            ptp: ptp(true, 2_000_000.0),
            streams: vec![stream("B", 2, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["B"], false);
        b.pass(T0);
        assert!(matches!(
            b.main.receives[0].silence,
            Silence::OffClock { .. }
        ));
        b.pass(T0 + S);
        assert_eq!(b.starts(), 0);
        b.main.net.ptp = ptp(true, 1_000.0);
        b.pass(T0 + 2 * S);
        assert_eq!(b.main.net.starts, [("B".to_string(), true)]);
        assert!(b.main.receives[0].running.is_some());
    }

    #[test]
    fn a_feed_refused_for_no_lock_is_heard_again_when_ptp_locks_again() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        // The machine sleeps: the sleep is recorded, PTP has no lock after
        // the wake, and no packet comes while the senders hold.
        b.main.sleep_for_test(76 * S);
        b.main.net.ptp = ptp(false, 1_000.0);
        b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(T0);
        b.pass(T0 + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0"]);
        assert_eq!(b.main.receives[0].silence, Silence::Stopped);
        // Judged while PTP is unlocked: refused, as off the card's clock.
        b.pass(T0 + QUIET_NS + 2);
        assert!(matches!(
            b.main.receives[0].silence,
            Silence::OffClock {
                why: anyway_stream::receive_session::Why::NoLock,
                ..
            }
        ));
        // Longer than the 15 s the words name, still unlocked: not asked.
        for s in 1..=20 {
            b.pass(T0 + QUIET_NS + 2 + s * S);
        }
        let starts = b.starts();
        assert!(b.sent().is_empty());
        // PTP locks again (the card was on PTP throughout): heard again.
        b.main.net.ptp = ptp(true, 1_000.0);
        b.pass(T0 + 30 * S);
        assert_eq!(b.starts(), starts + 1);
        assert_eq!(b.main.net.starts.last(), Some(&("A".to_string(), true)));
        assert_eq!(b.sent(), ["feed 0"]);
        assert!(b.main.receives[0].running.is_some());
    }

    #[test]
    fn a_feed_whose_join_fails_is_tried_again_with_backoff_until_it_joins() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            failing_starts: 7,
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        // Each pass 100 ms apart; a try at each wait's end: 1 s, then 2,
        // 4, 8, 16, 30, 30 s (doubling, at most 30 s).
        let mut tried_at = Vec::new();
        let mut now = T0;
        while b.main.receives[0].running.is_none() && now < T0 + 200 * S {
            let before = b.main.net.start_tries;
            b.pass(now);
            if b.main.net.start_tries != before {
                tried_at.push((now - T0) / 100_000_000);
            }
            now += 100_000_000;
        }
        // In tenths of a second from the first try.
        assert_eq!(tried_at, [0, 10, 30, 70, 150, 310, 610, 910]);
        assert_eq!(b.sent(), ["feed 0"]);
        // Told once, though it failed seven times.
        let told = b.main.take_told();
        let failed = told
            .iter()
            .filter(|t| {
                matches!(
                    t,
                    Told::Silent {
                        silence: Silence::Failed(_),
                        ..
                    }
                )
            })
            .count();
        assert_eq!(failed, 1, "{told:?}");
        // Joined: the wait starts again from 1 s the next time.
        b.main.net.failing_starts = 2;
        b.main.net.sessions[0].borrow_mut().stopped = true;
        let again = now + S;
        b.pass(again);
        assert_eq!(b.sent(), ["unfeed 0"]);
        let before = b.main.net.start_tries;
        b.pass(again + 1);
        b.pass(again + 1 + S);
        b.pass(again + 1 + 2 * S);
        assert_eq!(b.main.net.start_tries - before, 2);
        assert!(b.main.receives[0].running.is_none());
        b.pass(again + 1 + 3 * S);
        assert!(b.main.receives[0].running.is_some());
    }

    #[test]
    fn a_feed_whose_interface_is_away_keeps_its_session_until_it_is_back() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        let session = b.main.net.sessions[0].clone();
        session.borrow_mut().last_packet_ns = Some(T0 + S);
        // The interface goes away 1 s later, for 15 s: no packets.
        session.borrow_mut().away = true;
        for s in 2..=16 {
            b.pass(T0 + s * S);
            assert!(b.sent().is_empty(), "{s} s");
            assert!(b.main.receives[0].running.is_some(), "{s} s");
        }
        assert_eq!(b.starts(), 1);
        assert!(b.main.receives[0].running.as_ref().unwrap().interface_away);
        // Back: its packets come again within a while of its return.
        session.borrow_mut().away = false;
        b.pass(T0 + 17 * S);
        assert!(!b.main.receives[0].running.as_ref().unwrap().interface_away);
        // Waited for QUIET_NS from the last look that found it away.
        b.pass(T0 + 16 * S + QUIET_NS);
        assert!(b.sent().is_empty());
        session.borrow_mut().last_packet_ns = Some(T0 + 18 * S);
        b.pass(T0 + 18 * S);
        // The same session throughout: carried on, never started again.
        assert_eq!(b.starts(), 1);
        assert!(b.sent().is_empty());
        assert!(b.main.receives[0].running.as_ref().unwrap().fed);

        // Back, but no packet within QUIET_NS of the return: the sender
        // stopped meanwhile, and it is dropped as any stopped stream.
        session.borrow_mut().away = true;
        b.pass(T0 + 30 * S);
        session.borrow_mut().away = false;
        b.pass(T0 + 31 * S);
        b.pass(T0 + 31 * S + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0"]);
        assert_eq!(b.main.receives[0].silence, Silence::Stopped);
    }

    #[test]
    fn a_feed_away_without_a_break_for_over_a_minute_is_dropped_and_joined_again() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        let session = b.main.net.sessions[0].clone();
        session.borrow_mut().last_packet_ns = Some(T0);
        session.borrow_mut().away = true;
        // Held for AWAY_MOST_NS, passes 100 ms apart.
        let mut now = T0 + S;
        while now <= T0 + S + AWAY_MOST_NS {
            b.pass(now);
            now += 100_000_000;
        }
        assert!(b.sent().is_empty());
        assert_eq!(b.starts(), 1);
        // Past it: dropped, and joined again by the path that is never
        // final: a failed start is tried again after 1 s.
        b.main.net.failing_starts = 1;
        b.pass(now);
        assert_eq!(b.sent(), ["unfeed 0"]);
        assert_eq!(b.main.receives[0].silence, Silence::Stopped);
        let tries = b.main.net.start_tries;
        b.pass(now + 1);
        assert_eq!(b.main.net.start_tries, tries + 1);
        b.pass(now + 1 + S / 2);
        assert_eq!(b.main.net.start_tries, tries + 1);
        b.pass(now + 1 + S);
        assert_eq!(b.main.net.start_tries, tries + 2);
        assert_eq!(b.sent(), ["feed 0"]);
    }

    #[test]
    fn a_changed_description_is_tried_at_once_during_a_join_wait() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            failing_starts: 5,
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        for s in [0, 1, 3, 7] {
            b.pass(T0 + s * S);
        }
        assert_eq!(b.main.net.start_tries, 4);
        // Waiting 8 s now; a new version of the description: tried at once.
        b.main.net.streams = vec![stream("A", 2, 2, RefClock::PtpTraceable)];
        b.pass(T0 + 8 * S);
        assert_eq!(b.main.net.start_tries, 5);
        // That failed too: its own wait starts again from 1 s.
        b.pass(T0 + 9 * S);
        assert_eq!(b.main.net.start_tries, 6);
        assert_eq!(b.sent(), ["feed 0"]);
    }

    #[test]
    fn a_stream_started_on_a_lock_that_moved_is_held_off_before_it_is_asked_again() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            timing_flips: true,
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.starts(), 1);
        assert!(b.main.receives[0].running.is_none());
        // Not joined and left again each pass (50 ms) while held off.
        for ms in (50..2_000).step_by(50) {
            b.pass(T0 + ms * 1_000_000);
        }
        assert_eq!(b.starts(), 1);
        b.main.net.timing_flips = false;
        b.pass(T0 + HOLD_OFF_NS);
        assert_eq!(b.starts(), 2);
        assert!(b.main.receives[0].running.is_some());
        assert_eq!(b.sent(), ["feed 0"]);
    }

    #[test]
    fn a_stream_whose_packets_stop_is_joined_again_quietly_until_they_return() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(T0 + S);
        b.pass(T0 + S + QUIET_NS);
        assert!(b.sent().is_empty());
        // No packet for longer than QUIET_NS: off the card, joined again.
        b.pass(T0 + S + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0"]);
        let receive = &b.main.receives[0];
        assert!(receive.running.is_none() && receive.rejoining);
        assert_eq!(receive.silence, Silence::Stopped);
        assert_eq!(receive.told, Some(Silence::Stopped));
        let later = T0 + S + QUIET_NS + 2;
        b.pass(later);
        assert_eq!(b.starts(), 2);
        assert_eq!(b.sent(), ["feed 0"]);
        // Quietly: what was told stays told while rejoining.
        assert!(b.main.receives[0].rejoining);
        assert_eq!(b.main.receives[0].told, Some(Silence::Stopped));
        // Still nothing, and again after QUIET_NS: one rejoin each time.
        b.pass(later + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0"]);
        b.pass(later + QUIET_NS + 2);
        assert_eq!(b.starts(), 3);
        b.main.net.sessions[2].borrow_mut().last_packet_ns = Some(later + QUIET_NS + 3);
        b.pass(later + QUIET_NS + 4);
        assert!(!b.main.receives[0].rejoining);
        assert_eq!(b.main.receives[0].told, None);
        assert_eq!(b.sent(), ["feed 0"]);
    }

    #[test]
    fn a_stream_clock_is_handed_to_the_engine_once_settled_and_held_when_it_stops() {
        // No PTP: the first stream's own clock times the card.
        let net = FakeNet {
            streams: vec![
                stream("A", 2, 1, RefClock::Local),
                stream("B", 2, 1, RefClock::Local),
            ],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Waiting, &["A", "B"], false);
        b.pass(T0);
        // A is started as the clock (not fed yet); B, a second stream
        // clock, is refused.
        assert_eq!(b.main.net.starts, [("A".to_string(), false)]);
        assert_eq!(b.main.receives[0].silence, Silence::ClockSettling);
        assert_eq!(b.main.receives[1].silence, Silence::SecondStreamClock);
        assert!(b.sent().is_empty());
        let a = b.main.net.sessions[0].clone();
        a.borrow_mut().last_packet_ns = Some(T0 + S);
        b.pass(T0 + S);
        assert!(b.sent().is_empty());
        a.borrow_mut().settled = true;
        b.main.receives[0].running.as_ref().unwrap();
        let (to_engine, commands) = sync_channel(8);
        let old = std::mem::replace(&mut b.main.to_engine, to_engine);
        b.pass(T0 + 2 * S);
        let mut got = Vec::new();
        while let Ok(command) = commands.try_recv() {
            got.push(command);
        }
        assert_eq!(got.len(), 2);
        match &got[0] {
            ToEngine::Clock(Clock::Source(clock)) => {
                assert!(Arc::ptr_eq(clock, &b.main.net.clocks[0]))
            }
            _ => panic!("the stream's clock first"),
        }
        assert!(matches!(got[1], ToEngine::Feed { slot: 0, .. }));
        b.main.to_engine = old;
        assert_eq!(b.main.clock, CardClock::Stream);
        assert_eq!(b.main.clock_owner, Some(0));
        // Its packets stop: off the card, and the card holds its last model.
        b.pass(T0 + S + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0", "hold"]);
        assert_eq!(b.main.clock, CardClock::Waiting);
        assert_eq!(b.main.clock_owner, None);
    }

    #[test]
    fn a_late_steady_lock_takes_over_and_restarts_every_receive_once() {
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            streams: vec![
                stream("A", 2, 1, RefClock::PtpTraceable),
                stream("B", 2, 1, RefClock::PtpTraceable),
            ],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Waiting, &["A", "B"], false);
        b.pass(T0);
        // No lock: A times the card by its own packets, B is refused.
        assert_eq!(b.main.net.starts, [("A".to_string(), true)]);
        assert_eq!(b.main.receives[1].silence, Silence::SecondStreamClock);
        b.main.net.sessions[0].borrow_mut().settled = true;
        b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(T0);
        b.pass(T0 + 1);
        assert_eq!(b.sent(), ["clock", "feed 0"]);
        // PTP locks: not taken until steady for the hold.
        b.main.net.ptp = ptp(true, 1_000.0);
        let locked = T0 + S;
        b.pass(locked);
        b.pass(locked + 2 * S);
        assert_eq!(b.main.clock, CardClock::Stream);
        assert!(b.sent().is_empty());
        let (to_engine, commands) = sync_channel(8);
        let old = std::mem::replace(&mut b.main.to_engine, to_engine);
        b.pass(locked + 3 * S);
        let first = commands.try_recv().expect("a clock");
        match first {
            ToEngine::Clock(Clock::Source(clock)) => {
                assert!(Arc::ptr_eq(&clock, &b.main.net.ptp.as_ref().unwrap().clock))
            }
            _ => panic!("the PTP clock first"),
        }
        b.main.to_engine = old;
        let rest: Vec<_> = std::iter::from_fn(|| commands.try_recv().ok())
            .map(|c| matches!(c, ToEngine::Feed { .. }))
            .collect();
        // The same pass restarts both under PTP and puts them on the card.
        assert_eq!(rest, [true, true]);
        assert_eq!(b.main.clock, CardClock::Ptp);
        assert_eq!(b.main.clock_owner, None);
        assert_eq!(
            b.main.net.starts,
            [
                ("A".to_string(), true),
                ("A".to_string(), true),
                ("B".to_string(), true)
            ]
        );
        for slot in 0..2 {
            b.main.net.sessions[slot + 1].borrow_mut().last_packet_ns = Some(locked + 3 * S);
        }
        // Exactly once: later passes start nothing more.
        for s in 4..8 {
            b.pass(locked + s * S);
        }
        assert_eq!(b.starts(), 3);
        assert!(b.sent().is_empty());
    }

    #[test]
    fn a_noisy_late_lock_leaves_everything_alone() {
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            streams: vec![stream("A", 2, 1, RefClock::Local)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Waiting, &["A"], true);
        b.pass(T0);
        b.main.net.sessions[0].borrow_mut().settled = true;
        b.pass(T0 + 1);
        assert_eq!(b.sent(), ["clock", "feed 0"]);
        b.main.net.ptp = ptp(true, 3_000_000.0);
        for ms in (0..10_000).step_by(50) {
            let now = T0 + S + ms * 1_000_000;
            b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(now);
            b.pass(now);
        }
        assert!(b.sent().is_empty());
        assert_eq!(b.main.clock, CardClock::Stream);
        assert_eq!(b.main.reopen, Reopen::No);
        assert_eq!(b.starts(), 1);
        assert_eq!(opens(&b), 0);
    }

    #[test]
    fn the_sends_are_reopened_once_after_the_old_ones_come_back() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Mac, &[], true);
        b.main.take_ptp(T0);
        assert_eq!(b.sent(), ["clock", "sends 0"]);
        // Not while the old ones are on the card's thread.
        b.pass(T0 + S);
        assert_eq!(opens(&b), 0);
        let left = Rc::new(Cell::new(false));
        let old = FakeSend {
            left_announced: left.clone(),
            withdrawn: Rc::default(),
            primed: false,
        };
        b.back.try_send(superseded(old)).ok().unwrap();
        b.pass(T0 + S + 1);
        assert_eq!(opens(&b), 1);
        assert_eq!(b.sent(), ["send 0"]);
        // Back before the new were opened: withdrawn as it dropped.
        assert!(!left.get());
        // The new ones' giving back of none changes nothing.
        b.back.try_send(Returned::Sends(Vec::new())).ok().unwrap();
        for s in 2..10 {
            b.pass(T0 + s * S);
        }
        assert_eq!(opens(&b), 1);
        assert_eq!(b.main.reopen, Reopen::No);
        assert!(b.sent().is_empty());
    }

    #[test]
    fn old_sends_back_after_the_deadline_are_let_go_without_a_withdrawal() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Mac, &[], true);
        b.main.take_ptp(T0);
        assert_eq!(b.sent(), ["clock", "sends 0"]);
        b.pass(T0 + SENDS_BACK_NS - 1);
        assert_eq!(opens(&b), 0);
        b.pass(T0 + SENDS_BACK_NS);
        assert_eq!(opens(&b), 1);
        // Taken in order: the old ones' withdrawal before the new ones.
        assert_eq!(b.sent(), ["send 0"]);
        let left = Rc::new(Cell::new(false));
        let old = FakeSend {
            left_announced: left.clone(),
            withdrawn: Rc::default(),
            primed: false,
        };
        b.back.try_send(superseded(old)).ok().unwrap();
        b.pass(T0 + SENDS_BACK_NS + 1);
        // Kept: neither withdrawn (that could take the new announcement
        // down) nor yet let go.
        assert!(!left.get());
        assert_eq!(b.main.superseded.len(), 1);
        assert_eq!(opens(&b), 1);
        // The new one was announced: at the end the old one is left
        // announced, the new one's withdrawal taking the stream down.
        b.main.let_go_superseded(|_| true);
        assert!(
            left.get(),
            "a late withdrawal would take the new announcement down"
        );
        assert!(b.main.superseded.is_empty());
    }

    #[test]
    fn old_sends_whose_new_ones_never_announced_are_withdrawn_at_the_end() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Mac, &[], true);
        b.main.take_ptp(T0);
        b.pass(T0 + SENDS_BACK_NS);
        assert_eq!(b.sent(), ["clock", "sends 0", "send 0"]);
        let (left, withdrawn) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        let old = FakeSend {
            left_announced: left.clone(),
            withdrawn: withdrawn.clone(),
            primed: false,
        };
        b.back.try_send(superseded(old)).ok().unwrap();
        b.pass(T0 + SENDS_BACK_NS + 1);
        assert!(!withdrawn.get());
        // The run ends before the new send's first packet.
        b.main.let_go_superseded(|_| false);
        assert!(!left.get());
        assert!(
            withdrawn.get(),
            "it would stay listed until receivers time it out"
        );
    }

    #[test]
    fn a_failed_reopen_is_tried_again_waiting_longer_while_the_receives_carry_on() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            failing_opens: 3,
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], true);
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        // As a takeover leaves it: withdrawn, to open again.
        b.main.reopen = Reopen::Withdrawing { asked_ns: T0 };
        b.main.sends[0].as_mut().unwrap().description = None;
        b.back
            .try_send(superseded(FakeSend {
                left_announced: Rc::default(),
                withdrawn: Rc::default(),
                primed: false,
            }))
            .ok()
            .unwrap();
        let mut tries = Vec::new();
        for ms in (0..20_000).step_by(50) {
            let now = T0 + 1 + ms * 1_000_000;
            b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(now);
            let before = opens(&b);
            b.pass(now);
            if opens(&b) > before {
                tries.push(ms);
            }
        }
        // At once, then 1 s, 2 s and 4 s after each failure.
        assert_eq!(tries, [0, 1_000, 3_000, 7_000]);
        assert_eq!(b.main.reopen, Reopen::No);
        assert_eq!(b.sent(), ["send 0"]);
        // Each failure told, with the send's name and the wait, then the
        // reopen.
        let told: Vec<_> = b
            .main
            .take_told()
            .into_iter()
            .filter(|told| matches!(told, Told::ReopenFailed { .. } | Told::SendsReopened))
            .collect();
        let failed = |wait_ns| Told::ReopenFailed {
            send: SendId(0),
            name: "S".into(),
            error: "no route to the group".into(),
            wait_ns,
        };
        assert_eq!(
            told,
            [failed(S), failed(2 * S), failed(4 * S), Told::SendsReopened]
        );
        // The receive ran on throughout.
        assert_eq!(b.starts(), 1);
        assert!(b.main.receives[0].running.is_some());
    }

    #[test]
    fn the_wait_between_reopens_stops_growing() {
        let mut reopen = Reopen::due_now(0);
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            failing_opens: usize::MAX,
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &[], true);
        b.main.sends[0].as_mut().unwrap().description = None;
        let mut waits = Vec::new();
        for _ in 0..8 {
            b.main.reopen = reopen;
            let Reopen::Due { next_try_ns, .. } = reopen else {
                panic!()
            };
            b.main.reopen_sends(next_try_ns);
            reopen = b.main.reopen;
            let Reopen::Due {
                next_try_ns: next, ..
            } = reopen
            else {
                panic!()
            };
            waits.push((next - next_try_ns) / S);
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn a_refused_stream_is_asked_again_only_when_what_refused_it_changes() {
        let refused = Refusal {
            stream: stream("A", 2, 1, RefClock::Local),
            card: CardClock::Ptp,
            locked: true,
            noisy: true,
        };
        let a = |v| stream("A", 2, v, RefClock::Local);
        let ask = |s: &StreamInfo, card, locked, noisy, now| {
            ask_again(Some(&refused), s, card, locked, noisy, 0, now)
        };
        assert!(!ask(&a(1), CardClock::Ptp, true, true, 10));
        // A new description, another clock, the lock lost or found, or
        // the lock's quality changing side.
        assert!(ask(&a(2), CardClock::Ptp, true, true, 10));
        assert!(ask(&a(1), CardClock::Waiting, true, true, 10));
        assert!(ask(&a(1), CardClock::Ptp, false, true, 10));
        assert!(ask(&a(1), CardClock::Ptp, true, false, 10));
        // Never refused: asked, unless held off.
        assert!(ask_again(None, &a(1), CardClock::Ptp, true, false, 0, 10));
        assert!(!ask_again(None, &a(1), CardClock::Ptp, true, false, 20, 10));
        assert!(ask_again(None, &a(1), CardClock::Ptp, true, false, 20, 20));
    }

    #[test]
    fn the_sends_are_reopened_after_a_deadline_without_the_old_ones() {
        let asked = 7_000_000_000;
        assert!(!stop_waiting_for_sends(asked, asked));
        assert!(!stop_waiting_for_sends(asked, asked + SENDS_BACK_NS - 1));
        assert!(stop_waiting_for_sends(asked, asked + SENDS_BACK_NS));
    }

    #[test]
    fn needs_follow_the_feeds_and_sends_added_and_removed() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 2, sends: 2 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        assert_eq!(b.main.needs(), (0, 0));
        let wide = FeedSpec {
            name: "wide".into(),
            description: None,
            sources: vec![],
            map: vec![Some(9), None, Some(4)],
        };
        let a = b.main.add_feed(wide).unwrap();
        assert_eq!(b.main.needs(), (10, 0));
        let c = b.main.add_feed(feed_of("C", 1)).unwrap();
        assert_eq!(b.main.needs(), (10, 0));
        let out = b.main.add_send(send_of("Out", &[6, 7])).unwrap();
        assert_eq!(b.main.needs(), (10, 8));
        b.main.add_send(send_of("Low", &[0, 1])).unwrap();
        assert_eq!(b.main.needs(), (10, 8));
        // What is refused needs nothing.
        assert!(b.main.add_send(send_of("More", &[12, 13])).is_err());
        assert_eq!(b.main.needs(), (10, 8));
        b.main.remove_feed(a).unwrap();
        assert_eq!(b.main.needs(), (2, 8));
        b.main.remove_send(out).unwrap();
        assert_eq!(b.main.needs(), (2, 2));
        b.main.remove_feed(c).unwrap();
        assert_eq!(b.main.needs(), (0, 2));
        // A feed hearing nothing needs no input.
        let silent = FeedSpec {
            name: "silent".into(),
            description: None,
            sources: vec![],
            map: vec![None, None],
        };
        b.main.add_feed(silent).unwrap();
        assert_eq!(b.main.needs(), (0, 2));
    }

    /// A bench whose sends wait for a clock: PTP not yet locked.
    fn waiting_bench() -> Bench {
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 2, sends: 4 };
        host_bench(net, CardClock::Waiting, capacity)
    }

    fn refused(b: &mut Bench, spec: SendSpec) -> String {
        match b.main.add_send(spec) {
            Err(BridgeError::Spec(what)) => what,
            other => panic!("not refused as given: {other:?}"),
        }
    }

    #[test]
    fn a_send_of_the_stream_of_one_removed_opens_once_that_one_is_withdrawn() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let capacity = Capacity { feeds: 0, sends: 3 };
        let mut b = host_bench(net, CardClock::Ptp, capacity);
        let old = b.main.add_send(send_of("A", &[0, 1])).unwrap();
        b.main.remove_send(old).unwrap();
        assert_eq!(b.sent(), ["send 0", "unsend 0"]);
        // The same stream again, while the old one is still announced:
        // accepted, but not opened.
        let again = b.main.add_send(send_of("A", &[0, 1])).unwrap();
        b.pass(T0);
        assert!(b.sent().is_empty());
        let host = |b: &Bench, id| {
            b.main
                .sends
                .iter()
                .flatten()
                .find(|send| send.id == id)
                .map(|send| (send.description.is_some(), send.waiting.clone()))
                .unwrap()
        };
        assert_eq!(
            host(&b, again),
            (false, Some(Waiting::Withdrawal { of: "A".into() }))
        );
        // Another stream opens at once meanwhile.
        let other = b.main.add_send(send_of("B", &[2, 3])).unwrap();
        assert_eq!(b.sent(), ["send 1"]);
        assert_eq!(host(&b, other), (true, None));
        // The old one comes back and is withdrawn: then the new one opens,
        // in the same pass.
        let withdrawn = Rc::new(Cell::new(false));
        b.back
            .try_send(Returned::Send {
                slot: 0,
                send: old_send(&withdrawn),
                why: LetGo::Removed,
            })
            .ok()
            .unwrap();
        b.pass(T0 + S);
        assert!(withdrawn.get());
        assert_eq!(b.sent(), ["send 0"]);
        assert_eq!(host(&b, again), (true, None));
        let opens: Vec<_> = b.main.net.send_opens.iter().map(|o| o.0.as_str()).collect();
        assert_eq!(opens, ["A", "B", "A"]);
    }

    #[test]
    fn a_send_the_same_stream_as_one_the_bridge_has_is_refused_naming_both() {
        use anyway_stream::send_session::{default_group, session_id};
        let here = Ipv4Addr::new(192, 0, 2, 1);
        let mut b = waiting_bench();
        // "A" waits for a clock: it counts as much as an open one.
        let a = b.main.add_send(send_of("A", &[0, 1])).unwrap();
        // The same name, whatever else.
        let mut again = send_of("A", &[2, 3]);
        again.port = 5006;
        assert_eq!(
            refused(&mut b, again),
            "send \"A\" is the same stream as send \"A\": the same name"
        );
        // The group and port "A" lands on by default, asked for explicitly.
        let mut on_a = send_of("B", &[2, 3]);
        on_a.destination = Some(default_group(here, "A"));
        assert_eq!(
            refused(&mut b, on_a.clone()),
            format!(
                "send \"B\" is the same stream as send \"A\": the same group and port, {}:5004",
                default_group(here, "A")
            )
        );
        // The session id "A" was given by default, asked for explicitly.
        let mut as_a = send_of("C", &[2, 3]);
        as_a.session_id = Some(session_id(here, "A"));
        assert_eq!(
            refused(&mut b, as_a),
            format!(
                "send \"C\" is the same stream as send \"A\": the same session id, {}",
                session_id(here, "A")
            )
        );
        // The same group on another port is another stream.
        on_a.port = 5006;
        let b_id = b.main.add_send(on_a).unwrap();
        // And an explicit one clashes with a later default as well.
        let mut d = send_of("D", &[4, 5]);
        d.destination = Some(Ipv4Addr::new(239, 69, 0, 9));
        d.port = 5008;
        b.main.add_send(d).unwrap();
        let mut e = send_of("E", &[6, 7]);
        e.destination = Some(Ipv4Addr::new(239, 69, 0, 9));
        e.port = 5008;
        assert_eq!(
            refused(&mut b, e),
            "send \"E\" is the same stream as send \"D\": the same group and port, \
             239.69.0.9:5008"
        );
        // Nothing refused took a slot; a removed send never opened (so never
        // announced) is no stream any more: its name is free again at once.
        assert_eq!(b.main.sends.iter().flatten().count(), 3);
        b.main.remove_send(a).unwrap();
        b.main.add_send(send_of("A", &[0, 1])).unwrap();
        // Open sends count too.
        b.main.remove_send(b_id).unwrap();
        let mut open = host_bench(
            FakeNet {
                ptp: ptp(true, 0.0),
                ..FakeNet::default()
            },
            CardClock::Ptp,
            Capacity { feeds: 0, sends: 2 },
        );
        open.main.add_send(send_of("A", &[0, 1])).unwrap();
        assert!(open.main.sends[0].as_ref().unwrap().description.is_some());
        assert_eq!(
            refused(&mut open, send_of("A", &[2, 3])),
            "send \"A\" is the same stream as send \"A\": the same name"
        );
    }

    #[test]
    fn a_send_is_checked_as_it_is_added_even_with_no_clock_yet() {
        let mut b = waiting_bench();
        let with = |change: &dyn Fn(&mut SendSpec)| {
            let mut spec = send_of("Desk", &[0, 1]);
            change(&mut spec);
            spec
        };
        let cases: [(SendSpec, &str); 8] = [
            (
                with(&|s| s.session_id = Some(0)),
                "send \"Desk\" has session id 0: it must be 1 to 4294967295",
            ),
            (
                with(&|s| s.session_id = Some(u32::MAX as u64 + 1)),
                "send \"Desk\" has session id 4294967296: it must be 1 to 4294967295",
            ),
            (
                with(&|s| s.destination = Some(Ipv4Addr::new(192, 0, 2, 7))),
                "send \"Desk\" has destination 192.0.2.7, not an IPv4 multicast address",
            ),
            (with(&|s| s.port = 0), "send \"Desk\" has port 0"),
            (with(&|s| s.name.clear()), "a send's name is empty"),
            (
                with(&|s| s.name = "x".repeat(256)),
                "a send's name is 256 bytes, more than 255",
            ),
            (
                with(&|s| s.name = "Desk\r\nB".into()),
                "send \"Desk\\r\\nB\" has a control character in its name",
            ),
            (
                with(&|s| s.name = "Desk\u{7f}".into()),
                "send \"Desk\\u{7f}\" has a control character in its name",
            ),
        ];
        for (spec, want) in cases {
            assert_eq!(refused(&mut b, spec), want);
        }
        // Nothing was kept to be tried again.
        assert!(b.main.sends.iter().all(Option::is_none));
        // The edges that are allowed.
        b.main
            .add_send(with(&|s| s.session_id = Some(u32::MAX as u64)))
            .unwrap();
        let mut long = with(&|s| s.name = "é".repeat(127));
        long.destination = Some(Ipv4Addr::new(239, 69, 0, 2));
        b.main.add_send(long).unwrap();
    }

    #[test]
    fn a_feed_naming_one_input_twice_is_refused_with_the_input_and_both_channels() {
        let mut b = host_bench(
            FakeNet::default(),
            CardClock::Waiting,
            Capacity { feeds: 2, sends: 0 },
        );
        let mut twice = feed_of("A", 1);
        twice.map = vec![Some(4), None, Some(4)];
        assert_eq!(
            b.main.add_feed(twice),
            Err(BridgeError::Map(
                "the map puts stream channels 1 and 3 both on input 5".into()
            ))
        );
        assert!(b.main.receives.iter().all(|r| r.id.is_none()));
    }
}
