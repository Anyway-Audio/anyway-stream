// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a running PTP clock is doing, whether it is ready, and why not: one
//! judge for every program that shows a clock.
//!
//! A [`Watch`] looks at a [`PtpService`] now and then (four times a second is
//! plenty) and gives a [`Condition`]: one [`State`], the [`Reason`]s that
//! stand, and two answers, because "ready" is two questions
//! ([`Purpose`]): ready for audio, and ready for the time of day.
//!
//! **What it never says.** It says [`State::Locked`] only where the follower
//! does. That a clock agrees with its leader is not that it is right: a way
//! that takes longer in one direction than in the other shows in no message.
//! What is not known is said to be not known.
//!
//! It only looks. It takes the clock's lock for a moment, as
//! [`PtpService::status`] does, opens files and allocates: not for a
//! real-time thread. Nothing here changes what the clock does.

pub(crate) mod beside;
mod ethernet;
mod reasons;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};

use crate::follower::LockState;
use crate::net;
use crate::ordinary_clock::{ClockStatus, NotServing, Role};
use crate::peer_delay::DelayMechanism;
use crate::phc_tools::ptp_sys::{KernelSync, NoReading};
use crate::phc_tools::sys::SysState;
use crate::phc_tools::utc_offset::{OffsetSource, UtcOffset};
use crate::proto::ptp::{ClockIdentity, PortIdentity};
use crate::ptp_service::{PtpService, Timestamping};
use crate::ptp_unicast::{Service, UnicastState, UnicastStatus};

use beside::{Around, Beside};
use ethernet::PeerListener;
pub(crate) use ethernet::PeersHeard;
pub use ethernet::{EthernetHeard, EthernetListener, EthernetLook};
pub use reasons::{Field, Level, NotFollowed, OurPart, Purpose, Reason};

const S: i64 = 1_000_000_000;
/// How long is listened before "nobody" is said: as long as the clock itself
/// listens before it leads.
const LISTEN_NS: i64 = 6 * S;
/// An answer to "how long does the way take" older than this is not used
/// (the follower keeps them so long).
const DELAY_KEPT_S: u32 = 128;
/// Requests in a row without an answer after which that is said.
const UNANSWERED: u64 = 3;
/// A measurement of the way older than this is told of whatever was counted:
/// twice the slowest interval a leader may ask for (32 s), and a little.
const DELAY_AGED_S: u32 = 70;
/// Messages in a row that the system refused to send, after which that is said.
const UNSENT: u32 = 3;
/// For how long Syncs come and none can be used before that is said.
const UNUSED_NS: i64 = 5 * S;
/// After a change of the time or of the way, how long a new measurement of
/// the way is waited for before that is said.
const MEASURE_AGAIN_NS: i64 = 5 * S;
/// A clock heard to lead this long and not followed is told of: two Announces
/// are enough otherwise.
const NOT_FOLLOWED_NS: i64 = 12 * S;
/// How long "wait" is said before it is said that why is not known, and the
/// same for the computer's clock, which its servo brings there slowly.
const WAIT_NS: i64 = 15 * S;
const SETTLE_NS: i64 = 300 * S;
/// Whether the interface has a link is asked this often.
const LINK_LOOK_NS: i64 = S;
/// Syncs measured since the lock before the clock is ready, and how long all
/// must have held.
const READY_SYNCS: u64 = 8;
/// For how long everything must have held before a clock is called ready.
pub const STEADY_NS: i64 = 2 * S;
/// Scatter of the Syncs beyond which no stream is timed by PTP.
const NOISY_NS: f64 = crate::sync_watch::NOISY_LOCK_NS;
/// A time that may be off by up to this much is still good for audio: 1 ms.
/// The time is put right at 200 ppm, which nobody hears, and no stream breaks
/// for it. Until then the sound comes that much too early or too late, and has
/// so much less reserve at every receiver: up to 1 ms that is one packet of
/// AES67, of the three or more its receivers have room for. More could cost
/// packets.
const SOUND_OFF_NS: i64 = 1_000_000;
/// How long a second sender in the leader's name is told of.
const COPIED_NS: i64 = 60 * S;
/// Two clocks that both lead for this long do not hear each other.
const BOTH_LEAD_NS: i64 = 10 * S;
/// How long something heard beside the clock counts as heard now.
const LATELY_NS: i64 = 10 * S;
/// A difference of this much between two clocks' time of day is told.
const TIME_OFF_NS: i64 = S;
/// Seconds from 1970 to 2000: a clock that says less was never set.
const YEAR_2000_S: i64 = 946_684_800;
/// Changes kept.
const CHANGES_KEPT: usize = 16;

/// What a clock is doing. More may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum State {
    /// It follows a leader and gives its time.
    Locked,
    /// It gives a time, and the leader's messages say that it is off.
    Unsure,
    /// It gives a time that is still being moved to the leader's.
    Adjusting,
    /// It runs on alone, on the last time it had.
    Holding,
    /// It follows a leader and has no time from it yet.
    Locking,
    /// It listens for other clocks, and has not listened long.
    Listening,
    /// It has no leader.
    NoLeader,
    /// It gives the time itself.
    Leading,
    /// Its network interface is away.
    NoNetwork,
}

impl State {
    /// Every state there is.
    pub const ALL: [State; 9] = [
        State::Locked,
        State::Unsure,
        State::Adjusting,
        State::Holding,
        State::Locking,
        State::Listening,
        State::NoLeader,
        State::Leading,
        State::NoNetwork,
    ];

    /// Its fixed code.
    pub fn code(self) -> &'static str {
        match self {
            State::Locked => "locked",
            State::Unsure => "unsure",
            State::Adjusting => "adjusting",
            State::Holding => "holding",
            State::Locking => "locking",
            State::Listening => "listening",
            State::NoLeader => "no_leader",
            State::Leading => "leading",
            State::NoNetwork => "no_network",
        }
    }
}

/// Whether a clock is ready for one [`Purpose`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ready {
    /// Everything asked for has held without a break for [`STEADY_NS`].
    Yes,
    /// Not, or not for so long yet.
    No,
    /// The question does not arise: this program does not set the computer's
    /// clock.
    NotSetHere,
}

impl Ready {
    /// Its fixed code.
    pub fn code(self) -> &'static str {
        match self {
            Ready::Yes => "yes",
            Ready::No => "no",
            Ready::NotSetHere => "not_set_here",
        }
    }
}

/// A reason that stands.
#[derive(Debug, Clone, PartialEq)]
pub struct Standing {
    /// Which.
    pub reason: Reason,
    /// What it means for audio.
    pub audio: Level,
    /// What it means for the time of day.
    pub time_of_day: Level,
    /// Since when (local time, [`crate::net::local_now_ns`]).
    pub since_ns: i64,
}

impl Standing {
    /// What it means for `purpose`.
    pub fn level(&self, purpose: Purpose) -> Level {
        match purpose {
            Purpose::Audio => self.audio,
            Purpose::TimeOfDay => self.time_of_day,
        }
    }
}

/// When the leader's time of day was compared with this computer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compared {
    /// Now.
    Now,
    /// Before the computer's clock was first set by this leader: from then on
    /// it would be compared with itself.
    AtStart,
    /// Not: this computer's clock is not known to be right, or there is no
    /// leader's time.
    NotChecked,
}

impl Compared {
    /// Its fixed code.
    pub fn code(self) -> &'static str {
        match self {
            Compared::Now => "now",
            Compared::AtStart => "at_start",
            Compared::NotChecked => "not_checked",
        }
    }
}

/// One leader and the computer's clock, compared before the leader first set
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtStart {
    /// The leader's grandmaster.
    pub grandmaster: ClockIdentity,
    /// Its time less the computer's, ns.
    pub by_ns: i64,
    /// Whether the computer's clock could be believed then: somebody had kept
    /// it to UTC, and no leader since had set it that was itself off.
    pub kept: bool,
}

/// What a program that sets the computer's clock adds to a clock's
/// condition ([`crate::phc_tools::run::PtpSysOptions`]).
#[derive(Debug, Clone, PartialEq)]
pub struct SysFacts {
    /// Whether it steers (false: it only observes).
    pub steers: bool,
    /// Whether another program is allowed to steer beside it.
    pub alongside: bool,
    /// Where the steering is.
    pub state: SysState,
    /// Why the last update took no reading, if it took none.
    pub no_reading: Option<NoReading>,
    /// What the kernel was told last; `None` when it is told nothing.
    pub kernel: Option<KernelSync>,
    /// TAI less UTC in use, and its source.
    pub utc_offset: UtcOffset,
    /// The computer's clock less the leader's time on UTC, ns, at the last
    /// reading.
    pub offset_ns: Option<i64>,
    /// The leader compared last, before it first set the clock.
    pub at_start: Option<AtStart>,
}

/// The network card's own clock, where this program sets it by the leader
/// ([`crate::ptp_service::PtpConfig::steer_card_clock`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CardClock {
    /// Which: `/dev/ptp<phc_index>`.
    pub phc_index: u32,
    /// Whether it runs on the leader's time now
    /// ([`PtpService::holds_card_clock`]).
    pub held: bool,
    /// Whether the leader is another program on this computer, whose
    /// messages no card stamps.
    pub leader_here: bool,
    /// Its time less the leader's, ns, when a Sync last measured it.
    pub offset_ns: Option<i64>,
    /// Whether time messages came lately that were passed over in setting it,
    /// as they are far off and agree neither with the time followed nor with
    /// one another.
    pub disagree: bool,
    /// How often its time was set in one step, and by how much last, ns.
    pub steps: u64,
    /// See [`CardClock::steps`].
    pub last_step_ns: Option<i64>,
    /// How often the card refused what it was told.
    pub refusals: u64,
}

/// Everything the judge goes by, as it was at `now_ns`.
#[derive(Debug, Clone)]
pub(crate) struct Facts {
    pub(crate) now_ns: i64,
    pub(crate) started_ns: i64,
    pub(crate) interface: String,
    pub(crate) domain: u8,
    pub(crate) status: ClockStatus,

    pub(crate) unicast: Option<UnicastStatus>,
    pub(crate) away: bool,
    /// Whether the interface has a link, where the system says.
    pub(crate) link_up: Option<bool>,
    /// Its own messages the system refused to send, in a row: on the event
    /// port and on the general one.
    pub(crate) unsent: [u32; 2],
    /// Started to lead ([`crate::ptp_service::Serve::Prefer`]).
    pub(crate) asked_to_lead: bool,
    pub(crate) lock: Lock,
    /// How far off the time given may be, as far as the follower says.
    pub(crate) off_ns: Option<i64>,
    /// The part of it that the messages show, and not only the time since the
    /// way was measured.
    pub(crate) seen_off_ns: Option<i64>,
    /// The time given is on its way to the leader's.
    pub(crate) slewing: bool,
    pub(crate) delay_age_ns: Option<i64>,
    /// The last path delay, when it was too long to use.
    pub(crate) long_way_ns: Option<i64>,
    pub(crate) stamps: Timestamping,
    pub(crate) card_fell_back: bool,
    pub(crate) card_fails: bool,
    /// Whose Syncs arrive without the card's stamp, and so are not used.
    pub(crate) unstamped: Option<PortIdentity>,
    /// The card could be set so that it stamps them, and this program may not.
    pub(crate) card_not_permitted: bool,
    /// The card's clock, if this program sets it.
    pub(crate) card: Option<CardClock>,
    pub(crate) around: Around,
    /// Whose peer delay messages were heard beside a clock that asks its leader.
    pub(crate) peers_heard: PeersHeard,
    pub(crate) ethernet: EthernetHeard,
    pub(crate) ethernet_look: EthernetLook,
    /// The leader's time now, ns since 1970 (TAI).
    pub(crate) leaders_time_ns: Option<i64>,
    /// That less this computer's time of day, and when it was compared.
    pub(crate) difference: Option<(i64, Compared)>,
    /// TAI less UTC as this computer knows it.
    pub(crate) utc_offset_here: Option<i32>,
    pub(crate) sys: Option<SysFacts>,
}

/// The follower's lock, as it says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lock {
    None,
    Locked,
    /// It gives a time, and says itself that it is not sure of it.
    Unsure,
}

impl Lock {
    pub(crate) fn of(state: LockState) -> Lock {
        if state == LockState::Locked {
            Lock::Locked
        } else if [LockState::NoLeader, LockState::Locking].contains(&state) {
            Lock::None
        } else {
            // A state in which a time is given that is not called locked.
            Lock::Unsure
        }
    }
}

/// What has to be remembered between two looks.
#[derive(Debug, Default)]
pub(crate) struct Memory {
    state: Option<(State, i64)>,
    /// When there was last a leader, or this clock led.
    had_leader_ns: Option<i64>,
    leader: Option<PortIdentity>,
    generation: u64,
    /// Syncs measured when this leader was taken, and when the lock was.
    syncs_at_leader: u64,
    syncs_at_lock: Option<u64>,
    /// The leader's Syncs and Announces, and when each count last rose.
    syncs: (u64, i64),
    announces: (u64, i64),
    /// The leader's Syncs at a look some time ago, and from it the interval
    /// they really come at, ns.
    paced_from: (u64, i64),
    pace_ns: Option<i64>,
    /// Syncs measured, when that last rose, and the leader's Syncs then.
    used: (u64, i64, u64),
    /// When the time or the way last changed, if the way has not been
    /// measured since.
    way_changed_ns: Option<i64>,
    was_locked: bool,
    /// Since when nothing is known to be wrong and the clock is not ready;
    /// the same for the computer's clock.
    waits_ns: Option<i64>,
    settles_ns: Option<i64>,
    /// Leaders that announced without Syncs, as counted, and the leader's
    /// Syncs when the last was.
    no_sync: u64,
    silent_at: Option<u64>,
    /// Requests without an answer in a row, and what they are counted by.
    unanswered: Run,
    peer_unanswered: Run,
    /// Path delays too long, in a row.
    refused: Run,
    /// The other mechanism's messages when this leader was taken.
    other_mechanism: Option<u64>,
    /// Since when the card's clock has not followed a leader that is locked
    /// to, and how often the card had refused then.
    card_apart: Option<(i64, u64)>,
    contested: u64,
    contested_ns: Option<i64>,
    /// When everything asked for began to hold, for audio and for the time
    /// of day.
    held: [Option<i64>; 2],
    standing: Vec<Standing>,
    looked: bool,
}

/// A count that rises, seen from the last time something good happened.
#[derive(Debug, Default)]
struct Run {
    good: Option<i64>,
    from: u64,
}

impl Run {
    /// How many since `good` last changed.
    fn since(&mut self, good: Option<i64>, count: u64) -> u64 {
        if self.good != good || count < self.from {
            self.good = good;
            self.from = count;
        }
        count - self.from
    }

    fn restart(&mut self, count: u64) {
        self.from = count;
    }
}

/// What a clock is doing, whether it is ready, and why not.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Condition {
    /// When it was looked at (local time, [`crate::net::local_now_ns`]).
    pub at_ns: i64,
    /// The interface: its name and address.
    pub interface: String,
    /// Its address.
    pub address: Ipv4Addr,
    /// The PTP domain.
    pub domain: u8,
    /// What it is doing, and since when.
    pub state: State,
    /// See [`Condition::state`].
    pub state_since_ns: i64,
    /// Ready for audio, and since when everything asked for has held.
    pub audio: Ready,
    /// See [`Condition::audio`].
    pub audio_since_ns: Option<i64>,
    /// Ready for the time of day, and since when everything asked for has
    /// held.
    pub time_of_day: Ready,
    /// See [`Condition::time_of_day`].
    pub time_of_day_since_ns: Option<i64>,
    /// Why not, or what to know: the first that stops comes first.
    pub reasons: Vec<Standing>,
    /// The clock's own status, which all this was judged by.
    pub status: ClockStatus,
    /// How old the last measurement of the way to the leader is, ns.
    pub path_delay_age_ns: Option<i64>,
    /// How far off the time given may be, ns, where the follower says.
    pub time_error_ns: Option<i64>,
    /// What stamps the messages now.
    pub stamps: Timestamping,
    /// The leader's time less this computer's, ns, if it was compared.
    pub leader_minus_computer_ns: Option<i64>,
    /// When that was.
    pub compared: Compared,
    /// Whether PTP straight over Ethernet was looked for.
    pub ethernet_look: EthernetLook,
    /// The network card's clock, where this program sets it.
    pub card: Option<CardClock>,
    /// What a program that sets the computer's clock says of that.
    pub sys: Option<SysFacts>,
    /// The last changes, oldest first.
    pub changes: Vec<Change>,
}

impl Condition {
    /// The answer for `purpose`.
    pub fn ready(&self, purpose: Purpose) -> Ready {
        match purpose {
            Purpose::Audio => self.audio,
            Purpose::TimeOfDay => self.time_of_day,
        }
    }

    /// The reason to name first for `purpose`: one that stops, if any does.
    pub fn main_reason(&self, purpose: Purpose) -> Option<&Standing> {
        let of = |level| {
            let mut all = self.reasons.iter();
            all.find(move |standing| standing.level(purpose) == level)
        };
        of(Level::Stops).or_else(|| of(Level::Note).filter(|s| !s.reason.only_on_request()))
    }

    /// Whether the clock follows a leader now, and not itself.
    pub fn following(&self) -> bool {
        self.status.role == Role::Follower
    }
}

/// Something that changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Its number: 1 for the first, then one more each.
    pub number: u64,
    /// When (local time).
    pub at_ns: i64,
    /// What.
    pub event: Event,
}

/// What can change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// It does something else now.
    State(State),
    /// It became ready for this.
    Ready(Purpose),
    /// It is not ready for this any more.
    NotReady(Purpose),
    /// A reason has stood for 2 s: its code.
    Reason(&'static str),
    /// One that was told is gone: its code.
    ReasonGone(&'static str),
    /// It follows another grandmaster, or none.
    Leader(Option<ClockIdentity>),
    /// The time given jumped.
    TimeJumped,
}

/// Looks at one clock again and again.
#[derive(Debug)]
pub struct Watch {
    memory: Memory,
    interface: String,
    /// The interface's own name, and whether it had a link when last asked.
    name: Option<String>,
    link: Option<(Option<bool>, i64)>,
    ethernet: Option<EthernetListener>,
    ethernet_look: EthernetLook,
    peers: Option<PeerListener>,
    changes: VecDeque<Change>,
    number: u64,
    /// Codes told in [`Event::Reason`].
    told: Vec<&'static str>,
    was: Option<Was>,
}

/// The last look, for what changed since.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Was {
    state: State,
    audio: Ready,
    time_of_day: Ready,
    leader: Option<ClockIdentity>,
    generation: u64,
}

impl Watch {
    /// Begins to watch `service`.
    pub fn new(service: &PtpService) -> Watch {
        let address = service.interface();
        let name = crate::foot::Foot::at(address).ok().map(|foot| foot.name);
        let interface = match &name {
            Some(name) => format!("{name} ({address})"),
            None => address.to_string(),
        };
        Watch {
            memory: Memory::default(),
            interface,
            name,
            link: None,
            ethernet: None,
            ethernet_look: EthernetLook::NotLooked,
            peers: None,
            changes: VecDeque::with_capacity(CHANGES_KEPT),
            number: 0,
            told: Vec::new(),
            was: None,
        }
    }

    /// Looks now. `sys` is given by a program that sets the computer's clock
    /// by this one.
    pub fn look(&mut self, service: &PtpService, sys: Option<&SysFacts>) -> Condition {
        let mut facts = service.facts(self.interface.clone());
        self.listen_beside(service, &facts);
        facts.ethernet_look = self.ethernet_look;
        if let Some(ethernet) = &mut self.ethernet {
            facts.ethernet = ethernet.look(facts.now_ns);
        }
        if let Some(peers) = &mut self.peers {
            facts.peers_heard = peers.heard();
        }
        facts.link_up = self.link_up(service.interface(), facts.now_ns);
        facts.difference = difference(&facts, sys);
        if let Some(sys) = sys {
            facts.utc_offset_here = (sys.utc_offset.source != OffsetSource::BuiltIn)
                .then_some(sys.utc_offset.seconds)
                .or(facts.utc_offset_here);
        }
        facts.sys = sys.cloned();
        let mut condition = judge(&facts, &mut self.memory);
        condition.address = service.interface();
        self.note_changes(&condition);
        condition.changes = self.changes.iter().cloned().collect();
        condition
    }

    fn link_up(&mut self, address: Ipv4Addr, now_ns: i64) -> Option<bool> {
        let known = self.link.filter(|(_, at)| now_ns - at < LINK_LOOK_NS);
        let (up, _) = *self.link.insert(known.unwrap_or_else(|| {
            let up = match &self.name {
                Some(name) => crate::link::link_up_on(name, address),
                None => crate::link::link_up(address),
            };
            (up, now_ns)
        }));
        up
    }

    /// Opens what listens beside the clock while something is missing, and
    /// closes it when it is not.
    fn listen_beside(&mut self, service: &PtpService, facts: &Facts) {
        let address = service.interface();
        if facts.away || facts.unicast.is_some() || address.is_loopback() {
            (self.ethernet, self.peers) = (None, None);
            return;
        }
        let following = facts.status.role == Role::Follower;
        if following || facts.asked_to_lead {
            self.ethernet = None;
            self.ethernet_look = EthernetLook::NotLooked;
        } else if self.ethernet.is_none() && self.ethernet_look == EthernetLook::NotLooked {
            match EthernetListener::open(address) {
                Ok(listener) => {
                    self.ethernet = Some(listener);
                    self.ethernet_look = EthernetLook::Looked;
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    self.ethernet_look = EthernetLook::NotPermitted;
                }
                // Tried again at the next look: the interface may be away.
                Err(_) => {}
            }
        }
        let asks = facts.status.peer_delay.mechanism == DelayMechanism::E2E;
        let unanswered = self.memory.unanswered.from + UNANSWERED;
        let leader = facts.status.follower.leader.map(|port| port.clock);
        let leader = leader.filter(|_| following && asks && facts.lock == Lock::None);
        self.peers = self
            .peers
            .take()
            .filter(|p| leader.is_some_and(|l| p.is_for(l)));
        if let Some(leader) = leader.filter(|_| self.peers.is_none()) {
            if facts.status.delay_resps_missing >= unanswered {
                self.peers = PeerListener::open(address, facts.domain, leader).ok();
            }
        }
    }

    fn note_changes(&mut self, now: &Condition) {
        let at_ns = now.at_ns;
        let is = Was {
            state: now.state,
            audio: now.audio,
            time_of_day: now.time_of_day,
            leader: now.status.grandmaster().filter(|_| now.following()),
            generation: now.status.generation,
        };
        let was = self.was.replace(is);
        let mut events = Vec::new();
        if was.map(|was| was.state) != Some(is.state) {
            events.push(Event::State(is.state));
        }
        if was.map_or(is.leader.is_some(), |was| was.leader != is.leader) {
            events.push(Event::Leader(is.leader));
        }
        if was.is_some_and(|was| was.generation != is.generation) {
            events.push(Event::TimeJumped);
        }
        for purpose in [Purpose::Audio, Purpose::TimeOfDay] {
            let of = |was: Was| match purpose {
                Purpose::Audio => was.audio,
                Purpose::TimeOfDay => was.time_of_day,
            };
            let before = was.map_or(Ready::No, of);
            match of(is) {
                Ready::Yes if before != Ready::Yes => events.push(Event::Ready(purpose)),
                Ready::No if before == Ready::Yes => events.push(Event::NotReady(purpose)),
                _ => {}
            }
        }
        // One that comes and goes, as with a loose cable, is not told each time.
        let stands = |code: &'static str| now.reasons.iter().any(|s| s.reason.code() == code);
        self.told.retain(|code| {
            let stands = stands(code);
            if !stands {
                events.push(Event::ReasonGone(code));
            }
            stands
        });
        for standing in &now.reasons {
            let code = standing.reason.code();
            let quiet = standing.reason.passes_by_itself() || standing.reason.only_on_request();
            if !quiet && !self.told.contains(&code) && at_ns - standing.since_ns >= 2 * S {
                self.told.push(code);
                events.push(Event::Reason(code));
            }
        }
        for event in events {
            self.number += 1;
            if self.changes.len() >= CHANGES_KEPT {
                self.changes.pop_front();
            }
            self.changes.push_back(Change {
                number: self.number,
                at_ns,
                event,
            });
        }
    }
}

/// The leader's time less this computer's, where that can be compared: while
/// the computer's clock is kept to UTC by somebody else than this program.
fn difference(facts: &Facts, sys: Option<&SysFacts>) -> Option<(i64, Compared)> {
    if let Some(sys) = sys.filter(|sys| sys.steers) {
        let at_start = at_start(facts, sys).filter(|at| at.kept);
        return at_start.map(|at| (at.by_ns, Compared::AtStart));
    }
    let theirs_ns = facts.leaders_time_ns?;
    net::system_clock_synchronised().then(|| {
        // A few microseconds apart, where seconds are asked for.
        let (local_ns, here_ns) = (net::local_now_ns(), net::system_tai_ns());
        let now_ns = theirs_ns.saturating_add(local_ns - facts.now_ns);
        (now_ns.saturating_sub(here_ns), Compared::Now)
    })
}

/// How the leader followed now compared with the computer's clock, before it
/// set it.
fn at_start(facts: &Facts, sys: &SysFacts) -> Option<AtStart> {
    let leader = facts.status.follower.grandmaster;
    sys.at_start.filter(|at| Some(at.grandmaster) == leader)
}

fn whole_seconds(ns: i64) -> u32 {
    (ns / S).clamp(0, u32::MAX.into()) as u32
}

/// The reasons found so far, with what each means.
struct Found(Vec<(Reason, Level, Level)>);

impl Found {
    fn add(&mut self, reason: Reason) {
        let audio = reason.level(Purpose::Audio);
        let time = reason.level(Purpose::TimeOfDay);
        self.0.push((reason, audio, time));
    }

    /// As a note, whatever it means elsewhere.
    fn note(&mut self, reason: Reason) {
        self.0.push((reason, Level::Note, Level::Note));
    }

    /// One that stops when `stops`, and is a note otherwise.
    fn add_or_note(&mut self, stops: bool, reason: Reason) {
        if stops {
            self.add(reason);
        } else {
            self.note(reason);
        }
    }

    fn has(&self, code: &str) -> bool {
        self.0.iter().any(|(reason, ..)| reason.code() == code)
    }

    fn stops(&self, purpose: Purpose) -> bool {
        self.0.iter().any(|(_, audio, time)| {
            let level = match purpose {
                Purpose::Audio => audio,
                Purpose::TimeOfDay => time,
            };
            *level == Level::Stops
        })
    }
}

/// Turns the facts into one state, its reasons and the two answers.
pub(crate) fn judge(facts: &Facts, memory: &mut Memory) -> Condition {
    let seen = memory.take(facts);
    let state = state_of(facts, memory);
    let state_since_ns = match memory.state {
        Some((was, since)) if was == state => since,
        _ => facts.now_ns,
    };
    memory.state = Some((state, state_since_ns));

    let mut found = Found(Vec::new());
    if state == State::NoNetwork {
        found.add(Reason::InterfaceAway {
            interface: facts.interface.clone(),
        });
    } else if facts.link_up == Some(false) {
        // All else that is missing is missing for this.
        found.add(Reason::NoLink {
            interface: facts.interface.clone(),
        });
        of_this_computer(facts, &mut found);
    } else {
        cannot_send(facts, &mut found);
        by_address(facts, state, &mut found);
        if facts.status.role == Role::Follower {
            of_the_leader(facts, state, &seen, &mut found);
        } else if facts.unicast.is_none() {
            without_a_leader(facts, state, memory, &mut found);
        }
        of_the_cards_clock(facts, state, seen.interval_ns, memory, &mut found);
        two_leaders(facts, &mut found);
        of_the_date(facts, state, &mut found);
        of_this_computer(facts, &mut found);
    }
    let measured = state == State::Leading
        || seen.syncs_since_lock >= READY_SYNCS && !seen.unused && seen.way_changed_ns.is_none();
    let holds =
        (state == State::Leading || gives_time(state)) && measured && !found.stops(Purpose::Audio);
    let (audio, audio_since_ns) = memory.ready(Purpose::Audio, holds, facts.now_ns);
    let (mut time_of_day, mut time_of_day_since_ns) = (Ready::NotSetHere, None);
    let sys = facts.sys.as_ref().filter(|sys| sys.steers);
    if let Some(sys) = sys {
        of_the_computers_clock(facts, sys, &mut found);
        let synchronised = matches!(sys.kernel, Some(KernelSync::Synchronised { .. }));
        let holds = holds && synchronised && !found.stops(Purpose::TimeOfDay);
        (time_of_day, time_of_day_since_ns) = memory.ready(Purpose::TimeOfDay, holds, facts.now_ns);
    }
    // Nothing speaks against it: it has not gone on for long enough.
    if audio == Ready::No && !found.stops(Purpose::Audio) {
        let waited_ns = facts.now_ns - *memory.waits_ns.get_or_insert(facts.now_ns);
        found.add(match state {
            _ if waited_ns >= WAIT_NS.max(20 * seen.interval_ns) => Reason::NotKnownWhy {
                seconds: whole_seconds(waited_ns),
                count: seen.syncs_of_leader,
                way: facts.delay_age_ns.is_some(),
            },
            State::Leading => Reason::StillListening {
                seconds: whole_seconds(facts.now_ns - quiet_since(facts, memory)),
            },
            State::Listening | State::NoLeader => Reason::StillListening {
                seconds: whole_seconds(facts.now_ns - since_left_alone(facts, memory)),
            },
            _ => Reason::Gathering {
                count: seen.syncs_of_leader,
            },
        });
    } else {
        memory.waits_ns = None;
    }
    if time_of_day == Ready::No && !found.stops(Purpose::TimeOfDay) {
        let waited_ns = facts.now_ns - *memory.settles_ns.get_or_insert(facts.now_ns);
        found.add(if waited_ns < SETTLE_NS {
            Reason::TimeSettling
        } else {
            Reason::TimeNotSettled {
                seconds: whole_seconds(waited_ns),
                off_ns: sys.and_then(|sys| sys.offset_ns),
            }
        });
    } else {
        memory.settles_ns = None;
    }

    // What stops for the purpose asked first; else in the order found.
    found.0.sort_by_key(|(_, audio, time)| {
        let any = |level| *audio == level || *time == level;
        (*audio != Level::Stops, !any(Level::Stops))
    });
    let now_ns = facts.now_ns;
    let reasons: Vec<Standing> = found
        .0
        .into_iter()
        .map(|(reason, audio, time_of_day)| {
            let before = memory.standing.iter();
            let before = before.filter(|s| s.reason.code() == reason.code());
            Standing {
                since_ns: before.map(|s| s.since_ns).min().unwrap_or(now_ns),
                reason,
                audio,
                time_of_day,
            }
        })
        .collect();
    memory.standing.clone_from(&reasons);
    Condition {
        at_ns: now_ns,
        interface: facts.interface.clone(),
        address: Ipv4Addr::UNSPECIFIED,
        domain: facts.domain,
        state,
        state_since_ns,
        audio,
        audio_since_ns,
        time_of_day,
        time_of_day_since_ns,
        reasons,
        status: facts.status,
        path_delay_age_ns: facts.delay_age_ns,
        time_error_ns: facts.off_ns,
        stamps: facts.stamps,
        leader_minus_computer_ns: facts.difference.map(|(ns, _)| ns),
        compared: facts.difference.map_or(Compared::NotChecked, |(_, c)| c),
        ethernet_look: facts.ethernet_look,
        card: facts.card,
        sys: facts.sys.clone(),
        changes: Vec::new(),
    }
}

/// What the counts say beside those of the last look.
struct Seen {
    syncs_of_leader: u64,
    syncs_since_lock: u64,
    /// The leader announces itself and sends no Syncs.
    no_syncs: bool,
    /// For how long nothing at all came from it.
    silent_ns: i64,
    unanswered: bool,
    too_long: bool,
    peer_unanswered: bool,
    other_mechanism: bool,
    copied: bool,
    /// Its Syncs come, and none has been measured for a while.
    unused: bool,
    /// The time or the way changed so long ago, and the way has not been
    /// measured since.
    way_changed_ns: Option<i64>,
    /// The interval of the leader's Syncs: the one it states or the one they
    /// come at, whichever is shorter.
    interval_ns: i64,
}

impl Memory {
    fn take(&mut self, facts: &Facts) -> Seen {
        let (now_ns, status) = (facts.now_ns, &facts.status);
        let follower = &status.follower;
        let following = status.role == Role::Follower;
        let leader = follower.leader.filter(|_| following);
        if status.role != Role::Listening {
            self.had_leader_ns = Some(now_ns);
        }
        if !self.looked {
            self.contested = status.leader_contested;
            self.no_sync = status.no_sync;
            self.looked = true;
        }
        if leader != self.leader {
            self.leader = leader;
            self.syncs_at_leader = follower.sync_count;
            self.syncs = (status.leader_syncs, now_ns);
            self.announces = (status.leader_announces, now_ns);
            self.silent_at = None;
            self.contested_ns = None;
            self.other_mechanism = None;
            self.unanswered.restart(status.delay_resps_missing);
            self.refused.restart(status.delay_resps_refused);
            self.paced_from = (status.leader_syncs, now_ns);
            self.pace_ns = None;
            self.used = (follower.sync_count, now_ns, status.leader_syncs);
            (self.way_changed_ns, self.was_locked) = (None, false);
            self.waits_ns = None;
        }
        for (count, is) in [
            (&mut self.syncs, status.leader_syncs),
            (&mut self.announces, status.leader_announces),
        ] {
            if count.0 != is {
                *count = (is, now_ns);
            }
        }
        if facts.lock == Lock::None {
            self.syncs_at_lock = None;
        } else if self.syncs_at_lock.is_none() || self.generation != status.generation {
            self.syncs_at_lock = Some(follower.sync_count);
        }
        let jumped =
            self.was_locked && (facts.lock == Lock::None || self.generation != status.generation);
        if jumped {
            self.way_changed_ns = Some(now_ns);
        }
        self.was_locked = facts.lock != Lock::None;
        self.generation = status.generation;
        let (from, from_ns) = self.paced_from;
        let (came, took_ns) = (status.leader_syncs.saturating_sub(from), now_ns - from_ns);
        if came >= 8 && took_ns >= 2 * S {
            self.pace_ns = Some(took_ns / came as i64);
            self.paced_from = (status.leader_syncs, now_ns);
        }
        if self.used.0 != follower.sync_count {
            self.used = (follower.sync_count, now_ns, status.leader_syncs);
        }
        let syncs_since_lock = match self.syncs_at_lock {
            Some(at_lock) => follower.sync_count.saturating_sub(at_lock),
            None => 0,
        };
        if status.leader_contested != self.contested {
            self.contested = status.leader_contested;
            self.contested_ns = Some(now_ns);
        }
        if status.no_sync != self.no_sync {
            self.no_sync = status.no_sync;
            self.silent_at = leader.map(|_| status.leader_syncs);
        }
        if self.silent_at.is_some_and(|at| at != status.leader_syncs) {
            self.silent_at = None;
        }

        // An answer that was used is the newest measurement of the way.
        let measured_ns = facts.delay_age_ns.map(|age| now_ns - age);
        if self
            .way_changed_ns
            .is_some_and(|at| measured_ns.is_some_and(|m| m > at))
        {
            self.way_changed_ns = None;
        }
        let missing = status.delay_resps_missing;
        let refused = status.delay_resps_refused;
        let unanswered = self.unanswered.since(measured_ns, missing);
        let too_long = self.refused.since(measured_ns, refused);
        if too_long > 0 && unanswered < UNANSWERED {
            // Answered, if not to use.
            self.unanswered.restart(missing);
        }
        let peer = &status.peer_delay;
        let used = i64::try_from(peer.responses_used).ok();
        let peer_unanswered = self.peer_unanswered.since(used, peer.responses_missing);
        let other = *self.other_mechanism.get_or_insert(peer.other_mechanism);

        let interval = status.leader_sync_log_interval.unwrap_or(0).clamp(-7, 2);
        let interval_ns = (S as f64 * f64::from(interval).exp2()) as i64;
        let interval_ns = self
            .pace_ns
            .map_or(interval_ns, |pace| pace.min(interval_ns));
        // Three in a row that did not come, and a little.
        let syncs_late = now_ns - self.syncs.1 > (4 * interval_ns).max(2 * S);
        let announced_since = self.announces.1 > self.syncs.1;
        Seen {
            syncs_of_leader: follower.sync_count.saturating_sub(self.syncs_at_leader),
            syncs_since_lock,
            no_syncs: following && syncs_late && (self.silent_at.is_some() || announced_since),
            silent_ns: if following && syncs_late {
                now_ns - self.syncs.1.max(self.announces.1)
            } else {
                0
            },
            unanswered: following && unanswered >= UNANSWERED,
            too_long: following && too_long >= UNANSWERED && facts.long_way_ns.is_some(),
            peer_unanswered: following && peer_unanswered >= UNANSWERED,
            other_mechanism: peer.other_mechanism > other,
            copied: self.contested_ns.is_some_and(|at| now_ns - at < COPIED_NS),
            unused: following
                && now_ns - self.used.1 >= UNUSED_NS
                && status.leader_syncs.saturating_sub(self.used.2) >= 3,
            way_changed_ns: self
                .way_changed_ns
                .filter(|_| following)
                .map(|at| now_ns - at),
            interval_ns,
        }
    }

    /// The answer for `purpose`, whether everything asked for `holds` now.
    fn ready(&mut self, purpose: Purpose, holds: bool, now_ns: i64) -> (Ready, Option<i64>) {
        let held = &mut self.held[match purpose {
            Purpose::Audio => 0,
            Purpose::TimeOfDay => 1,
        }];
        if !holds {
            *held = None;
            return (Ready::No, None);
        }
        let since = *held.get_or_insert(now_ns);
        if now_ns - since >= STEADY_NS {
            (Ready::Yes, Some(since))
        } else {
            (Ready::No, Some(since))
        }
    }
}

/// Whether audio may run by the time given: an unsure one says by itself how
/// far off it may be ([`SOUND_OFF_NS`]).
fn gives_time(state: State) -> bool {
    matches!(state, State::Locked | State::Unsure)
}

fn state_of(facts: &Facts, memory: &Memory) -> State {
    if facts.away {
        return State::NoNetwork;
    }
    let steers = facts.sys.as_ref().filter(|sys| sys.steers);
    match (facts.status.role, facts.lock) {
        (Role::Leader, _) => State::Leading,
        (Role::Follower, _) if facts.status.step_held.is_some() => State::Holding,
        (Role::Follower, Lock::Locked) if facts.slewing => State::Adjusting,
        (Role::Follower, Lock::Locked) => State::Locked,
        (Role::Follower, Lock::Unsure) => State::Unsure,
        _ if steers.is_some_and(|sys| sys.state == SysState::Holdover) => State::Holding,
        (Role::Follower, Lock::None) => State::Locking,
        _ => {
            let since = memory.had_leader_ns.unwrap_or(facts.started_ns);
            if facts.now_ns - since < LISTEN_NS {
                State::Listening
            } else {
                State::NoLeader
            }
        }
    }
}

/// Clocks heard in this clock's own domain, but itself.
fn ours(facts: &Facts) -> impl Iterator<Item = &Beside> {
    let clocks = facts.around.clocks.iter();
    clocks.filter(|heard| heard.domain == facts.domain && heard.port.clock != facts.status.identity)
}

/// Since when nobody announced in this clock's domain.
fn quiet_since(facts: &Facts, memory: &Memory) -> i64 {
    let heard = ours(facts).filter_map(Beside::announced_ns).max();
    let led = memory
        .had_leader_ns
        .filter(|_| facts.status.role == Role::Listening);
    let since = heard.max(led).unwrap_or(facts.started_ns);
    since.max(facts.started_ns)
}

/// Since when this clock has had no leader, and has not led.
fn since_left_alone(facts: &Facts, memory: &Memory) -> i64 {
    memory.had_leader_ns.unwrap_or(facts.started_ns)
}

/// What it has to send does not leave this computer.
fn cannot_send(facts: &Facts, found: &mut Found) {
    let [event, general] = facts.unsent.map(|refused| refused >= UNSENT);
    let follower = &facts.status.follower;
    let (event, general, stops) = match facts.status.role {
        Role::Leader => (event, general, true),
        // The way measured before is good for a while.
        Role::Follower => {
            let age_s = facts.delay_age_ns.map(whole_seconds);
            let held = follower.path_delay_ns.and(age_s);
            let stops = held.is_none_or(|age| age > DELAY_KEPT_S);
            (event, general && facts.unicast.is_some(), stops)
        }
        Role::Listening => {
            let asks = facts.unicast.is_some();
            (event && asks, general && asks, true)
        }
    };
    if event || general {
        found.add_or_note(stops, Reason::CannotSend { event, general });
    }
}

/// By multicast, while no other clock is followed: what else is heard.
fn without_a_leader(facts: &Facts, state: State, memory: &Memory, found: &mut Found) {
    let now_ns = facts.now_ns;
    let leading = state == State::Leading;
    // Started to lead, and leading: whatever else there is, is no fault here.
    let stops = !(facts.asked_to_lead && leading);
    if facts.status.not_serving == Some(NotServing::IdentityClash) {
        found.add(Reason::OwnIdentityUsed {
            identity: facts.status.identity,
        });
        return;
    }
    let before = found.0.len();
    if let Some(refused) = facts.status.refused_grandmasters.iter().flatten().next() {
        found.add_or_note(
            stops,
            Reason::NotAllowed {
                leader: refused.grandmaster,
            },
        );
    }
    let without_announce =
        |heard: &&Beside| heard.sending(now_ns) && heard.unannounced_ns(now_ns) >= LISTEN_NS;
    if let Some(heard) = ours(facts).find(without_announce) {
        found.add_or_note(
            stops,
            Reason::SyncNoAnnounce {
                clock: heard.port.clock,
                seconds: whole_seconds(heard.unannounced_ns(now_ns)),
            },
        );
    }
    let without_sync =
        |heard: &&Beside| heard.announcing(now_ns) && heard.unsynced_ns(now_ns) >= LISTEN_NS;
    if let Some(heard) = ours(facts).filter(|_| !leading).find(without_sync) {
        found.add(if facts.unstamped == Some(heard.port) {
            syncs_unstamped(facts, heard.port)
        } else {
            Reason::AnnounceNoSync {
                leader: heard.port.clock,
            }
        });
    }
    let without_follow_up = |heard: &&Beside| {
        heard.announcing(now_ns) && heard.no_follow_up_for_ns(now_ns) >= UNUSED_NS
    };
    if let Some(heard) = ours(facts).filter(|_| !leading).find(without_follow_up) {
        found.add(Reason::SyncNoFollowUp {
            leader: heard.port.clock,
        });
    }
    if state == State::Listening {
        return;
    }
    let mut elsewhere = facts.around.clocks.iter();
    let elsewhere =
        elsewhere.find(|heard| heard.domain != facts.domain && heard.announcing(now_ns));
    let lately = |at: Option<i64>| at.is_some_and(|at| now_ns - at < LATELY_NS);
    if let Some(heard) = elsewhere {
        found.add_or_note(
            stops,
            Reason::OtherDomain {
                clock: heard.port.clock,
                heard: heard.domain,
                domain: facts.domain,
                part: match (leading, stops) {
                    (false, _) => OurPart::Listens,
                    (true, true) => OurPart::LeadsUnasked,
                    (true, false) => OurPart::LeadsAsAsked,
                },
            },
        );
    } else if found.0.len() == before {
        if lately(facts.around.version_1_ns) {
            found.add_or_note(stops, Reason::OnlyVersion1);
        } else if lately(facts.ethernet.ptp_ns) {
            found.add_or_note(stops, Reason::OnlyEthernet);
        } else if lately(facts.ethernet.gptp_ns) {
            found.add_or_note(stops, Reason::OnlyGptp);
        }
    }
    if found.0.len() > before {
        return;
    }
    let passed_over = |heard: &&Beside| {
        heard.announcing(now_ns)
            && heard.sending(now_ns)
            && heard.announcing_for_ns() >= NOT_FOLLOWED_NS
    };
    if let Some(heard) = ours(facts).filter(|_| !leading).find(passed_over) {
        let lesser = facts.status.lesser_heard;
        found.add(Reason::HeardNotFollowed {
            clock: heard.port.clock,
            why: if heard.steps_removed() >= 255 {
                NotFollowed::TooManySteps
            } else if lesser.is_some_and(|lesser| lesser.grandmaster == heard.grandmaster()) {
                NotFollowed::RanksBelow
            } else {
                NotFollowed::NotKnown
            },
        });
        return;
    }
    let seconds = whole_seconds(now_ns - quiet_since(facts, memory));
    let nobody = !ours(facts).any(|heard| heard.announcing(now_ns) || heard.sending(now_ns));
    let kept_from_it = matches!(
        facts.status.not_serving,
        Some(NotServing::Wireless | NotServing::UnknownLink)
    );
    if leading {
        if facts.asked_to_lead || !nobody {
            return;
        }
        found.add(Reason::LeadsAlone);
    } else if facts.asked_to_lead && kept_from_it {
        found.add(Reason::MayNotLead);
    } else if nobody && i64::from(seconds) * S >= LISTEN_NS {
        found.add(Reason::NoLeader {
            domain: facts.domain,
            seconds,
        });
    } else {
        return;
    }
    if facts.ethernet_look == EthernetLook::NotPermitted {
        found.add(Reason::EthernetNotLooked);
    }
}

/// While a leader is followed: what is wrong with it, or with the way to it.
fn of_the_leader(facts: &Facts, state: State, seen: &Seen, found: &mut Found) {
    let status = &facts.status;
    let follower = &status.follower;
    let grandmaster = follower.grandmaster.unwrap_or_default();
    let port = follower.leader.map_or(grandmaster, |port| port.clock);
    // They arrive: it is the card that says nothing of them.
    let unstamped = follower
        .leader
        .filter(|leader| facts.unstamped == Some(*leader) && (seen.no_syncs || facts.card_fails));
    if let Some(leader) = unstamped {
        found.add(syncs_unstamped(facts, leader));
    } else if facts.card_fails {
        found.add(Reason::StampsGone);
    }
    let mut its_own = ours(facts).filter(|heard| Some(heard.port) == follower.leader);
    if its_own.any(|heard| heard.no_follow_up_for_ns(facts.now_ns) >= UNUSED_NS) {
        found.add(Reason::SyncNoFollowUp { leader: port });
    } else if unstamped.is_some() {
        // Said.
    } else if seen.no_syncs && !seen.unused {
        found.add(Reason::AnnounceNoSync { leader: port });
    } else if seen.silent_ns > 0 {
        found.add(Reason::LeaderSilent {
            leader: port,
            seconds: whole_seconds(seen.silent_ns),
        });
    }
    let age_s = facts.delay_age_ns.map(whole_seconds);
    let has_delay = follower.path_delay_ns.is_some();
    // Judged by its age, whatever was counted: a request that never left is
    // not counted as one without an answer.
    let held_s = age_s.filter(|_| has_delay);
    let aged = |limit_s: u32| held_s.filter(|age| *age > limit_s);
    let unsent = found.has("cannot_send");
    let peer_to_peer = status.peer_delay.mechanism == DelayMechanism::P2P;
    let silent = seen.no_syncs || seen.silent_ns > 0;
    if seen.too_long && !silent {
        found.add(Reason::WayTooLong {
            leader: port.to_string(),
            ms: facts.long_way_ns.map(|ns| ns as f64 / 1e6),
        });
    } else if facts.unicast.is_some() || silent {
        // Said by address; or nothing comes at all, which is said.
    } else if peer_to_peer && seen.peer_unanswered {
        if seen.other_mechanism && held_s.is_none() {
            found.add(Reason::DelayWayDiffersWeP2p);
        } else {
            let old = held_s.is_none_or(|age| age > DELAY_KEPT_S);
            found.add_or_note(old, Reason::PeerUnanswered);
        }
    } else if !peer_to_peer && seen.unanswered && held_s.is_none() {
        found.add(match facts.peers_heard {
            PeersHeard::Leader => Reason::DelayWayDiffersWeE2e,
            PeersHeard::None if !seen.other_mechanism => Reason::DelayUnanswered {
                leader: port.to_string(),
            },
            _ => Reason::DelayWayMayDiffer {
                leader: port.to_string(),
            },
        });
    } else if seen.way_changed_ns.is_some() && held_s.is_some_and(|age| age <= DELAY_KEPT_S) {
        // Not good to go on with, however young: said below.
    } else if let Some(seconds) = held_s.filter(|_| seen.unanswered || unsent) {
        found.add(Reason::DelayOld {
            leader: port.to_string(),
            seconds,
        });
    }
    if let Some(seconds) = aged(DELAY_KEPT_S).or(aged(DELAY_AGED_S)) {
        if !found.has("delay_old") && !found.has("peer_unanswered") {
            found.add(Reason::DelayOld {
                leader: port.to_string(),
                seconds,
            });
        }
    }
    let changed_ns = seen.way_changed_ns.filter(|ns| *ns >= MEASURE_AGAIN_NS);
    if let Some(ns) = changed_ns.filter(|_| gives_time(state) && !silent) {
        found.add(Reason::WayNotMeasuredSince {
            leader: port.to_string(),
            seconds: whole_seconds(ns),
        });
    }
    if seen.copied {
        found.add(Reason::LeaderCopied { leader: port });
    }
    if let Some(by_ns) = status.step_held {
        found.add(Reason::StepHeld { by_ns });
    }
    if state == State::Unsure {
        let reason = Reason::LeaderMoves {
            off_ns: facts.off_ns,
        };
        // Within that, audio goes on as it does while locked. The time of day
        // is another question. While nobody says how long the way takes, more
        // and more is possible that nothing shows: that it is not measured is
        // the cause, is said, and has its own bound.
        let old = found.has("delay_old") || found.has("peer_unanswered");
        let off_ns = if old { facts.seen_off_ns } else { facts.off_ns };
        let audio = match off_ns {
            Some(off) if off <= SOUND_OFF_NS && old => Level::Silent,
            Some(off) if off <= SOUND_OFF_NS => Level::Note,
            _ => Level::Stops,
        };
        found.0.push((reason, audio, Level::Stops));
    }
    if let Some(change) = follower.path_delay_change {
        found.add(Reason::PathDelayChanged {
            leader: port,
            before_ns: change.before_ns,
            now_ns: change.now_ns,
            seconds: whole_seconds(facts.now_ns - change.changed_at_ns),
            error_ns: change.largest_error_ns(),
        });
    }
    if follower.jitter_ns > NOISY_NS && follower.sync_count >= READY_SYNCS {
        found.add(Reason::Noisy {
            ms: follower.jitter_ns / 1e6,
        });
    }
    if state == State::Adjusting {
        found.add(Reason::Adjusting);
    }
}

/// The Syncs of `leader` arrive without the card's stamp.
fn syncs_unstamped(facts: &Facts, leader: PortIdentity) -> Reason {
    Reason::SyncsUnstamped {
        leader: leader.clock,
        permitted: !facts.card_not_permitted,
    }
}

/// The clocks given by address: what each does for this one.
fn by_address(facts: &Facts, state: State, found: &mut Found) {
    let Some(unicast) = &facts.unicast else {
        return;
    };
    // One that works is enough; the others are worth knowing.
    let stops = !matches!(state, State::Locked | State::Unsure | State::Adjusting);
    for leader in unicast.leaders.iter().flatten() {
        let address: IpAddr = leader.address.ip();
        let port = leader.identity.map(|port| port.clock);
        let name = port.map_or(address.to_string(), |clock| clock.to_string());
        let reason = match leader.state {
            UnicastState::NoAnswer { for_s } if for_s >= 3 => Reason::AskedNoAnswer {
                address,
                seconds: for_s,
            },
            UnicastState::Refuses => Reason::AskedRefused { address },
            UnicastState::Withdrew => Reason::AskedWithdrawn { address },
            UnicastState::WrongInterval(_) => Reason::AskedWrongRate { address },
            UnicastState::Silent(Service::Announce) => match port {
                Some(clock) => Reason::SyncNoAnnounce {
                    clock,
                    seconds: whole_seconds(LISTEN_NS),
                },
                None => Reason::AskedNoAnswer {
                    address,
                    seconds: whole_seconds(LISTEN_NS),
                },
            },
            UnicastState::Silent(Service::Sync) => Reason::AnnounceNoSync {
                leader: port.unwrap_or_default(),
            },
            UnicastState::Silent(Service::DelayResp) => Reason::DelayUnanswered { leader: name },
            UnicastState::TooFar | UnicastState::Followed { too_far: true, .. } => {
                Reason::WayTooLong {
                    leader: name,
                    ms: None,
                }
            }
            UnicastState::Followed {
                unmeasured_s: Some(seconds),
                ..
            } => Reason::DelayOld {
                leader: name,
                seconds,
            },
            _ => continue,
        };
        match reason {
            // By its age, as with everybody.
            Reason::DelayOld { .. } => found.add(reason),
            _ => found.add_or_note(stops, reason),
        }
    }
}

/// Two clocks or more that each say, for a while, that they lead.
fn two_leaders(facts: &Facts, found: &mut Found) {
    let leading = facts.status.role == Role::Leader;
    if facts.status.role == Role::Listening {
        return;
    }
    let mut clocks: Vec<ClockIdentity> = ours(facts)
        .filter(|heard| heard.announcing(facts.now_ns) && heard.is_grandmaster())
        .filter(|heard| heard.announcing_for_ns() >= BOTH_LEAD_NS)
        .map(|heard| heard.port.clock)
        .collect();
    if leading {
        clocks.push(facts.status.identity);
    }
    clocks.sort_unstable_by_key(|clock| clock.0);
    clocks.dedup();
    if clocks.len() >= 2 {
        found.add(Reason::TwoLeaders {
            clocks,
            domain: facts.domain,
            followed: facts.status.grandmaster().filter(|_| !leading),
        });
    }
}

/// What the leader says of the date, and whether it can be right.
fn of_the_date(facts: &Facts, state: State, found: &mut Found) {
    let gives_time = matches!(state, State::Locked | State::Unsure | State::Adjusting);
    let Some(quality) = facts.status.grandmaster_quality.filter(|_| gives_time) else {
        return;
    };
    let said = i32::from(quality.utc_offset);
    if let Some(here) = facts.utc_offset_here.filter(|here| *here != said) {
        if quality.utc_offset_valid {
            found.add(Reason::UtcOffsetWrong { said, here });
        }
    }
    let by_ns = facts.difference.map(|(ns, _)| ns);
    let date = facts
        .leaders_time_ns
        .and_then(|ns| wrong_date(ns, by_ns, quality.time_traceable));
    match date {
        Some(reason) => found.add(reason),
        None if by_ns.is_none() => match facts.sys.as_ref().filter(|sys| sys.steers) {
            // Before its first measurement there is nothing to say yet.
            Some(sys) => {
                if let Some(at) = at_start(facts, sys) {
                    found.add(Reason::DateNotChecked { by_ns: at.by_ns });
                }
            }
            None => found.add(Reason::TimeNotCompared),
        },
        None => {}
    }
}

/// What is wrong with a leader's date, if that can be said: `leaders_time_ns`
/// is its time (ns since 1970, TAI), `by_ns` that less this computer's, where
/// the computer's clock is known to be kept to UTC, and `traceable` whether
/// the leader calls its time true.
pub fn wrong_date(leaders_time_ns: i64, by_ns: Option<i64>, traceable: bool) -> Option<Reason> {
    let seconds = leaders_time_ns.div_euclid(S);
    if seconds < YEAR_2000_S {
        return Some(Reason::Leader1970 {
            year: 1970 + seconds.div_euclid(31_556_952),
        });
    }
    let by_ns = by_ns?;
    match behind_by_the_leap_seconds(by_ns) {
        Some(37) => Some(Reason::Leader37 { seconds: 37 }),
        Some(seconds) => Some(Reason::Leader36 { seconds }),
        None => {
            let off = traceable && by_ns.saturating_abs() >= TIME_OFF_NS;
            off.then_some(Reason::LeaderOff { by_ns })
        }
    }
}

/// 37 or 36, if a leader that differs by `by_ns` is so many seconds behind:
/// what PTP time is ahead of UTC, or one less.
fn behind_by_the_leap_seconds(by_ns: i64) -> Option<i64> {
    let near = |seconds: &i64| by_ns.saturating_add(seconds * S).saturating_abs() < S / 2;
    [37, 36].into_iter().find(near)
}

/// The network card's clock, where it is set by the leader: whoever asked for
/// that reads it, so it has to run on the leader's time too.
fn of_the_cards_clock(
    facts: &Facts,
    state: State,
    interval_ns: i64,
    memory: &mut Memory,
    found: &mut Found,
) {
    let Some(card) = facts.card else {
        return;
    };
    let locked = facts.status.role == Role::Follower && facts.lock != Lock::None;
    // Otherwise what keeps it from its leader is said, or that the card's
    // stamps are gone.
    if !locked || card.held || state == State::Holding || facts.card_fails || facts.card_fell_back {
        memory.card_apart = None;
        return;
    }
    if card.leader_here {
        found.add(Reason::LeaderHere);
        return;
    }
    let apart = memory
        .card_apart
        .get_or_insert((facts.now_ns, card.refusals));
    let apart_ns = facts.now_ns - apart.0;
    found.add(if card.refusals > apart.1 {
        Reason::CardRefuses
    } else if apart_ns < WAIT_NS.max(20 * interval_ns) {
        Reason::CardSettling
    } else {
        Reason::CardApart {
            seconds: whole_seconds(apart_ns),
            off_ns: card.offset_ns,
            disagree: card.disagree,
        }
    });
}

fn of_this_computer(facts: &Facts, found: &mut Found) {
    if facts.status.another_program {
        found.add(Reason::AnotherProgram);
    }
    if facts.card_fell_back {
        found.add(Reason::StampsSoft);
    }
}

/// For a program that sets the computer's clock: why that is not right, or
/// not known to be.
fn of_the_computers_clock(facts: &Facts, sys: &SysFacts, found: &mut Found) {
    if sys.alongside {
        found.add(Reason::SharedClock);
    }
    let quality = facts.status.grandmaster_quality;
    if let Some(quality) = quality.filter(|_| facts.lock != Lock::None) {
        if !quality.ptp_timescale {
            found.add(Reason::TimeScaleOwn);
        } else if !quality.time_traceable {
            found.add(Reason::TimeNotVouched);
        } else if crate::proto::ptp::quality::accuracy_bound_ns(quality.clock_accuracy)
            .is_none_or(|bound| !bound.is_finite())
        {
            found.add(Reason::AccuracyNotSaid);
        }
    }
    if sys.no_reading == Some(NoReading::StepRefused) {
        found.add(Reason::StepRefused {
            by_ns: sys.offset_ns.unwrap_or(0),
        });
    }
    if sys.utc_offset.source == OffsetSource::BuiltIn {
        found.add(Reason::UtcOffsetNotKnown);
    }
}
