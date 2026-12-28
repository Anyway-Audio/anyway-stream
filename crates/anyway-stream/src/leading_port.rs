// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Giving one network's time to another: the rules of a leading port, with no
//! I/O. [`crate::ptp_service::LeadingPort`] runs them on real sockets.
//!
//! A computer in two networks follows the clock of the first, *home*, as
//! ever. In the *other* network it has a second port of the same clock that
//! gives home's time there. Its rules:
//!
//! 1. **The name goes with the time.** It names home's grandmaster only while
//!    it gives that grandmaster's time. Held time goes out in its own name.
//! 2. **It never follows** in the other network, and nothing heard there
//!    reaches the clock at home.
//! 3. **It compares what it would send**: one step more than home's leader,
//!    and an accuracy no better than its own part keeps.
//! 4. **First come, first served.** A port that is not giving stays quiet for
//!    anybody who gives the same grandmaster's time.
//!
//! It may lead several other networks, with a port in each. The time, its name
//! and the question about a jump of home's time are then one for all of them
//! (`leading_port/core.rs`); everything else is each port's own.
//!
//! What it does in each state about all that can happen is one table
//! (`leading_port/table.rs`). Where it departs from IEEE 1588-2019 is in
//! `docs/how-it-works.md`.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::clock::ClockModel;
use crate::ordinary_clock::{
    announce_hash, mix, with_minor_version, DelayReqLimit, Group, Port, Sent, Transmit,
};
use crate::proto::ptp::{self, quality, Announce, ClockIdentity, Header, Message, PortIdentity};
use crate::ptp_heard::{self, Clocks, Heard, Named, Said, APART_NS, LONG_LOOK_NS, LOOK_NS};
use crate::ptp_look::{passed_on, WITHIN_1_MS};
use crate::ptp_path_trace::Path;

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use crate::ptp_path_trace::path_for_test;

mod core;
mod table;
#[cfg(test)]
mod tests;

pub(crate) use core::Core;
use core::{Agreed, View, Waits, STANDS_STILL_NS};
use table::{cell, Cell, Event};

const S: i64 = 1_000_000_000;
/// How long a clock that lost its lock is still taken to be the leader's:
/// longer than it takes to lock again. So long, too, after the last Sync of
/// that leader, whatever home still believes of it.
pub(crate) const DOUBT_NS: i64 = 4 * S;
/// So long at most while another clock announces itself at home: home goes
/// over to it 6 to 8 s after the last Sync, and only the name changes in the
/// other network.
pub(crate) const STANDBY_NS: i64 = 10 * S;
/// How long a lock has to stand before it is believed: within that time the
/// follower takes a false one back.
const PROVEN_NS: i64 = 16 * S;
/// After this long with nothing known, a person is asked.
const RECOGNISE_NS: i64 = 60 * S;
/// Steps from the grandmaster at which its name is left, and the rise of them
/// within [`RISE_NS`] that does it too (IEEE 1588-2019 9.3.2.5 e, Annex K).
const STEP_LIMIT: u16 = 8;
const RISE: u16 = 2;
const RISE_NS: i64 = 3 * S;
/// How long there must be no sign of a circle, or of two cables in one
/// network, until it is believed to be over.
const OVER_NS: i64 = 10 * S;
/// Two signs within this time make a twin, or one network.
const TWICE_NS: i64 = 4 * S;
/// A worse clock is said not to give way after this long.
const GIVES_WAY_NS: i64 = 10 * S;
/// A better clock that sends no Syncs is said to after this long.
const CLAIMS_NS: i64 = 3 * S;
/// The spread must be over its limit for this long to make the accuracy
/// worse, and under half of it for this long to make it better.
const WORSE_NS: i64 = 10 * S;
const BETTER_NS: i64 = 600 * S;
/// The limits, and what is said below, between and above them (IEEE
/// 1588-2019 Table 5: within 1 ms, within 10 ms, unknown).
const SPREADS_NS: [i64; 2] = [1_000_000, 10_000_000];
const ACCURACIES: [u8; 3] = [WITHIN_1_MS, 0x2b, quality::ACCURACY_UNKNOWN];
const ANNOUNCE_NS: i64 = S;
const SYNC_NS: i64 = S / 8;
/// Its own name, while it holds the time: as a computer's clock that runs
/// free ([`crate::ordinary_clock::COMPUTER_PRIORITY1`]).
const HOLDING_PRIORITY1: u8 = crate::ordinary_clock::COMPUTER_PRIORITY1;
/// Announce flags: leap61, leap59, currentUtcOffsetValid, ptpTimescale,
/// timeTraceable, frequencyTraceable (Table 37), and the timescale alone.
const FLAGS_PASSED_ON: u16 = 0x003f;
const FLAG_PTP_TIMESCALE: u16 = 0x0008;
/// timeSource INTERNAL_OSCILLATOR.
const OSCILLATOR: u8 = 0xa0;
/// The other network's time, no longer heard or given, is known by its last
/// line, which an ordinary crystal leaves by 10 ppm: one part in this many.
const ORDINARY_DRIFT: i64 = 100_000;
/// What is kept: changes, own Announces, names of a network.
const CHANGES_KEPT: usize = 64;
const ANNOUNCES_KEPT: usize = 64;
const NAMES_KEPT: usize = 32;
/// A name heard over this time takes the place of one not heard for as long.
const NAME_STAYS_NS: i64 = 60 * S;
/// The number of the first leading port: home's is 1.
pub(crate) const FIRST_PORT: u16 = 2;

/// What a leading port is doing. Only a port that is [`LeadState::Giving`] or
/// [`LeadState::Holding`] sends anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeadState {
    /// Not joined, ended, or refused.
    Off,
    /// It only listens: at the start, and after its cable or the computer
    /// comes back.
    Looking,
    /// Nobody better is there, but home's clock is not locked, or not for long
    /// enough.
    Waiting,
    /// It gives home's time, in the grandmaster's name.
    Giving,
    /// It gave time and lost its source: it goes on with the time it had, in
    /// its own name.
    Holding,
    /// Another clock gives time there.
    Quiet,
    /// It waits for a person.
    Asking,
}

/// Why the port is off. More may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LeadRefusal {
    /// The interface is on Wi-Fi.
    Wireless,
    /// The interface has another subnet than when the networks were joined.
    OtherSubnet,
}

/// A jump that waits: the other network's time is to move by `ns`, and a yes
/// is given for this one jump. It has another number once it is more than 1 ms
/// from the figure here, and after home's clock was lost. Two clocks drift, so
/// the number may change every few seconds while the jump is what a person has
/// read ([`Question::is_as_shown`]). More fields may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Jump {
    /// Its number, from 1.
    pub number: u64,
    /// By how much, within 1 ms; ahead when positive. `None` when that is not
    /// known, as after a restart or a sleep in a network where no clock is
    /// heard.
    pub ns: Option<i64>,
    /// Why home's time is not believed without a person's word, if so.
    pub doubt: Option<JumpDoubt>,
}

/// Why a person is asked about a jump of home's time also where it goes on by
/// itself otherwise ([`ComesBack::ByItself`]), but for
/// [`LeadConfig::unattended`]. More may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JumpDoubt {
    /// Home's clock came back worse than it was: no longer traceable, or of a
    /// worse class.
    Worse,
    /// It was the third jump of home's time within 10 minutes.
    Again,
}

impl Jump {
    /// Whether it is more than what passes without a word.
    fn far(&self) -> bool {
        self.ns.is_none_or(|ns| ns.abs() > APART_NS)
    }

    /// Whether it is the jump of `other`, whose figure is up to 1 ms old as
    /// this one's is.
    fn one_with(&self, other: &Jump) -> bool {
        let near = match (self.ns, other.ns) {
            (Some(a), Some(b)) => a.abs_diff(b) <= 2 * APART_NS as u64,
            (a, b) => a == b,
        };
        near && self.doubt == other.doubt
    }

    /// Whether somebody who was shown `shown` has seen this one too: the same
    /// doubt, the same direction, and a size that has not changed by more than
    /// `times` the size shown, or `times` a second for a large one.
    fn is_as(&self, shown: &Jump, times: u64) -> bool {
        let like = match (self.ns, shown.ns) {
            (Some(now), Some(then)) => {
                let much = then.unsigned_abs().clamp(APART_NS as u64, S as u64);
                near(now, then)
                    || (now.signum() == then.signum() && now.abs_diff(then) <= times * much)
            }
            (now, then) => now == then,
        };
        like && self.doubt == shown.doubt
    }

    /// Whether `ns` is this jump still.
    fn near(&self, ns: Option<i64>) -> bool {
        match (self.ns, ns) {
            (Some(was), Some(is)) => near(was, is),
            (was, is) => was == is,
        }
    }
}

/// What a person is asked ([`crate::ptp_service::LeadingPort::answer`]).
/// More may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Question {
    /// The other network's own clock, at this port, would win against home's:
    /// join all the same?
    HomeWouldLose(PortIdentity),
    /// The other network's time would jump: go on?
    Jump(Jump),
    /// Nothing known was seen: is this still the other network?
    OtherNotKnown,
    /// Home's clock is none that was known: is this still home?
    HomeNotKnown,
    /// A clock that itself passes time on leads there: take its place?
    PassesTimeOn(PortIdentity),
    /// Another device uses this clock's name: look again?
    NameTaken,
}

impl Question {
    /// Whether one answer is to both: a question about home's time or home's
    /// clock is asked once for all the networks led, though each port has it.
    pub fn is_one_with(&self, other: &Question) -> bool {
        match (self, other) {
            (Question::Jump(a), Question::Jump(b)) => a.one_with(b),
            (a, b) => *a == Question::HomeNotKnown && a == b,
        }
    }

    /// Whether this is what a person was `shown`, so that there is nothing to
    /// show again. The figure of a jump moves all the time, by as much as the
    /// two clocks differ in rate: it is another one when it has doubled, or
    /// moved by a second, or changed its direction. A yes to what was shown
    /// counts a little longer than that, up to twice as far, as somebody may be
    /// about to say it ([`Answer::Yes`]).
    pub fn is_as_shown(&self, shown: &Question) -> bool {
        self.is_as(shown, 1)
    }

    fn is_as(&self, shown: &Question, times: u64) -> bool {
        match (self, shown) {
            (Question::Jump(now), Question::Jump(shown)) => now.is_as(shown, times),
            (now, shown) => now == shown,
        }
    }
}

/// Why the port is in its state. More may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LeadWhy {
    /// Off: a person ended the join.
    Ended,
    /// Off: refused, until that is over.
    Refused(LeadRefusal),
    /// Off: both of this computer's cables are in one network.
    OneNetwork,
    /// Off: the clocks there are in this other PTP domain.
    OtherDomain(u8),
    /// Looking: no cable.
    NoCable,
    /// Looking: it listens.
    Listening,
    /// Waiting: home has no time to give.
    HomeHasNoTime,
    /// Waiting: home's lock is not yet old enough to be believed.
    NotProven,
    /// Giving home's time.
    HomesTime,
    /// Giving this computer's own time, as its clock leads home.
    OwnTime,
    /// Holding: home's clock is lost.
    HomeLost,
    /// Holding: home's time jumped by this much, ns. Waiting: the same, and the
    /// other networks led have the old time still.
    HomeJumped(i64),
    /// Holding: the step guard holds back a step of home's clock.
    StepHeld,
    /// Holding: home's clock is none that was known.
    HomeNotKnown,
    /// Holding: the time runs in a circle.
    Circle,
    /// Quiet: this better clock gives time there.
    BetterClock(PortIdentity),
    /// Quiet: this clock gives the same grandmaster's time there.
    SameClock(PortIdentity),
    /// Quiet: this clock gives another time in home's grandmaster's name.
    FalseName(PortIdentity),
    /// Asking.
    Asked(Question),
}

/// What the port does when it comes back and the other network's time would
/// jump by more than 1 ms, at home or there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ComesBack {
    /// It goes on by itself, once home's lock has stood for 16 s.
    #[default]
    ByItself,
    /// It asks a person first.
    Ask,
}

/// What was seen of a network, by which it is recognised: never by its subnet
/// alone. To be kept with a join, and given back when the program starts
/// again. More fields may come.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct NetworkSeen {
    /// Clocks that led there, and their grandmasters. One of them is enough.
    pub leaders: Vec<ClockIdentity>,
    /// Devices that asked for the time there. Two of them are enough, or one
    /// if only one was ever seen.
    pub devices: Vec<ClockIdentity>,
    /// Clocks there that pass time on, and whose place a person let this port
    /// take.
    pub replaced: Vec<ClockIdentity>,
}

impl NetworkSeen {
    fn is_empty(&self) -> bool {
        self.leaders.is_empty() && self.devices.is_empty()
    }

    /// Keeps `name`. When all places are taken, the oldest of those that are
    /// not `lately` heard gives way, as devices are replaced over the years,
    /// and only to a name that is `established`: a burst of names pushes out
    /// none.
    fn learn(
        kept: &mut Vec<ClockIdentity>,
        name: ClockIdentity,
        established: bool,
        lately: impl Fn(ClockIdentity) -> bool,
    ) {
        if kept.contains(&name) {
            return;
        }
        if kept.len() >= NAMES_KEPT {
            let old = kept.iter().position(|kept| !lately(*kept));
            let Some(old) = old.filter(|_| established) else {
                return;
            };
            kept.remove(old);
        }
        kept.push(name);
    }

    /// Whether this is the network, from the clocks and devices heard now.
    fn fits(&self, leaders: &[ClockIdentity], devices: &[ClockIdentity]) -> bool {
        if leaders.iter().any(|name| self.leaders.contains(name)) {
            return true;
        }
        let known = |name: &&ClockIdentity| self.devices.contains(name);
        let mut names: Vec<_> = leaders.iter().chain(devices).filter(known).collect();
        names.sort_unstable();
        names.dedup();
        !names.is_empty() && names.len() >= self.devices.len().min(2)
    }
}

/// Whether two figures of a jump are one jump's.
fn near(a: i64, b: i64) -> bool {
    a.abs_diff(b) <= APART_NS as u64
}

/// What was seen of both networks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct BothSeen {
    /// Of home.
    pub home: NetworkSeen,
    /// Of the other network.
    pub other: NetworkSeen,
}

/// How a leading port is to behave. Make one with [`LeadConfig::default`] and
/// change fields; more may come.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeadConfig {
    /// What it does when a time would jump: by itself, by default. The first
    /// time it never asks, as the person has just joined the networks.
    pub comes_back: ComesBack,
    /// What was seen of the two networks when they were joined before; `None`
    /// (the default) for a join made now.
    pub seen: Option<BothSeen>,
    /// Whether the clocks the time came through are listed in its Announces
    /// (IEEE 1588-2019 16.2), and an Announce that has come through this clock
    /// is dropped: true by default. It keeps time from running in a circle.
    pub path_trace: bool,
    /// The steps from the grandmaster at which its name is left: 8 by
    /// default. `None` turns the rule off, and that of steps that rise. The
    /// second lock against a circle, for where the first is not carried on.
    pub step_limit: Option<u16>,
    /// Nobody is there to answer: a jump of home's time goes on by itself also
    /// when home's clock came back worse than it was, or jumped three times
    /// within 10 minutes ([`JumpDoubt`]). False by default.
    pub unattended: bool,
}

impl Default for LeadConfig {
    fn default() -> LeadConfig {
        LeadConfig {
            comes_back: ComesBack::ByItself,
            seen: None,
            path_trace: true,
            step_limit: Some(STEP_LIMIT),
            unattended: false,
        }
    }
}

/// A person's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Answer {
    /// Join the networks, anew: for a port that is off.
    Join,
    /// Yes to this question, *as the person was shown it*: not as
    /// [`LeadStatus::asks`] has it at the moment of the press, which may be a
    /// jump that nobody has seen. It counts only while that question is asked,
    /// and to a jump whose figure has drifted a little since
    /// ([`Question::is_as_shown`]).
    Yes(Question),
    /// Not now.
    NotNow,
}

/// What the port is doing, and what it says. More fields may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeadStatus {
    /// Its state.
    pub state: LeadState,
    /// Why.
    pub why: LeadWhy,
    /// Since when (local time).
    pub since_ns: i64,
    /// What a person is asked, if anything. Also while it holds the time.
    pub asks: Option<Question>,
    /// Its port identity.
    pub port: PortIdentity,
    /// What it announces while it gives or holds time: the grandmaster it
    /// names, the steps to it, and the accuracy.
    pub announces: Option<Announce>,
    /// How much the time from home is spread now, ns, what is left of a slew
    /// included.
    pub spread_ns: i64,
    /// How far home's time is ahead of the one the other network has, ns, as
    /// far as both are known.
    pub jump_ns: Option<i64>,
    /// A worse clock there that has not given way for 10 s.
    pub also_gives: Option<PortIdentity>,
    /// One that claims to be better and gives no time.
    pub claims: Option<PortIdentity>,
    /// Delay_Reqs not answered, as too many.
    pub delay_reqs_refused: u64,
    /// Since when (local time) this port has done nothing at all, once that is
    /// 2 s: its thread hangs, in a driver say. Everything else here is as it was
    /// then, and nothing is sent. `None` while it runs.
    pub stands_still_ns: Option<i64>,
}

/// A change of state or of its reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeadChange {
    /// When (local time).
    pub at_ns: i64,
    /// Its number, from 1.
    pub sequence: u64,
    /// The state from then on.
    pub state: LeadState,
    /// Why.
    pub why: LeadWhy,
}

/// One word of the clock at home, taken in one go: the time, whose it is and
/// how good it is belong together.
#[derive(Debug, Clone)]
pub(crate) struct HomeWord {
    /// Its place in the order in which the clock at home gave its words, by
    /// which two ports that ask at one moment are told apart.
    pub(crate) number: u64,
    pub(crate) identity: ClockIdentity,
    /// Whether this clock leads home itself.
    pub(crate) serving: bool,
    /// The time it gives, its slews included, if it gives one.
    pub(crate) time: Option<ClockModel>,
    /// The rate to go on at without it: a slew's is not in it.
    pub(crate) drift: f64,
    /// The leader it follows.
    pub(crate) leader: Option<HomeLeader>,
    /// What it announces of itself while it leads.
    pub(crate) own: Announce,
    pub(crate) own_flags: u16,
    /// Whether it holds back a step.
    pub(crate) step_held: bool,
    /// The steps held back that a person let go, counted, and how far the
    /// last one was, ns.
    pub(crate) accepted: (u64, i64),
    /// Counts the steps of its time, and the computer's sleeps.
    pub(crate) generation: u64,
    pub(crate) resumes: u64,
    /// The scatter of its Syncs, and what is left of a slew.
    pub(crate) spread_ns: i64,
    /// The number and hash of the last Announce it sent.
    pub(crate) announced: Option<(u16, u64)>,
    /// When leading ports of this clock were last heard at home, twice within
    /// 4 s, by their numbers.
    pub(crate) own_ports: Vec<(u16, i64)>,
    /// When its leader last offered it its own time.
    pub(crate) circle_ns: Option<i64>,
    /// Times its interface came back.
    pub(crate) returns: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct HomeLeader {
    pub(crate) port: PortIdentity,
    pub(crate) announce: Announce,
    pub(crate) flags: u16,
    pub(crate) path: Path,
    /// When its last Sync came, and how long after it the time is still taken
    /// for its own ([`DOUBT_NS`], [`STANDBY_NS`]).
    pub(crate) sync_ns: i64,
    pub(crate) patience_ns: i64,
}

/// What a person has said yes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Yes {
    /// To joining the networks, and so to the first jump, whatever it is.
    Join,
    /// To the jump that waits.
    Jump,
}

/// What it says of the time it gives.
#[derive(Debug, Clone, PartialEq)]
struct Name {
    announce: Announce,
    flags: u16,
    path: Path,
}

/// The time it gives, with its name.
#[derive(Debug, Clone)]
struct Given {
    line: ClockModel,
    name: Name,
}

/// Whether home's time can be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// It never could since the start.
    Never,
    /// Its lock is gone, its leader is not, for less than 4 s.
    Doubted,
    Lost,
    StepHeld,
    Circle,
    Good,
}

/// How a clock heard there compares with what this port would send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Verdict {
    /// It gives the same grandmaster's time.
    same: bool,
    /// The network would follow it.
    wins: bool,
}

/// The verdicts on one clock's Announces: one counts when two in a row agree.
#[derive(Debug, Clone, Copy)]
struct Judged {
    port: PortIdentity,
    last: Verdict,
    times: u32,
    counts: Option<Verdict>,
    /// Since when it gives another time in home's grandmaster's name.
    false_since: Option<i64>,
}

/// The accuracy of the way from home's leader to this port, as a class that
/// does not flutter.
#[derive(Debug, Clone, Copy, Default)]
struct Spread {
    class: usize,
    over_since: [Option<i64>; 2],
    under_since: [Option<i64>; 2],
}

impl Spread {
    fn take(&mut self, spread_ns: i64, now_ns: i64) {
        for (n, limit) in SPREADS_NS.into_iter().enumerate() {
            let since = |kept: &mut Option<i64>, holds: bool| {
                *kept = holds.then(|| kept.unwrap_or(now_ns));
                kept.map_or(0, |since| now_ns - since)
            };
            let over = since(&mut self.over_since[n], spread_ns > limit);
            let under = since(&mut self.under_since[n], spread_ns < limit / 2);
            if over >= WORSE_NS {
                self.class = self.class.max(n + 1);
            }
            if under >= BETTER_NS {
                self.class = self.class.min(n);
            }
        }
    }
}

/// A leading port: the table of states, what it hears and what it sends. The
/// host gives it home's word and the messages heard in the other network, and
/// sends what it gives.
pub(crate) struct Lead {
    /// What it has in common with the clock's other leading ports. Taken for
    /// a moment by each pass, and never while anything is sent.
    core: Arc<Mutex<Core>>,
    view: View,
    /// What it has seen of [`Core`]: the time's number, the last yes for all,
    /// the losses of home's clock, the steps of its time.
    number: u64,
    agreed: u64,
    losses: u64,
    generation: Option<u64>,
    path_trace: bool,
    domain: u8,
    minor_version: u8,
    me: PortIdentity,
    seed: u64,
    state: LeadState,
    why: LeadWhy,
    since_ns: i64,
    asks: Option<Question>,
    /// When it last did a pass.
    passed_ns: i64,

    clocks: Clocks,
    judged: Vec<Judged>,
    /// The time the other network has, as last given or heard there, while
    /// this port gives none.
    line_there: Option<ClockModel>,

    seen: NetworkSeen,
    other_known: bool,

    /// Whether there is a cable, once told, and since when it is looked.
    cable: Option<bool>,
    look_since: Option<i64>,
    /// The join was made in this run, and no look has ended yet.
    first: bool,
    /// The look's verdict is still to come: home had no time to compare.
    unjudged: bool,
    refused: Option<LeadRefusal>,

    given: Option<Given>,
    /// It has given time before.
    proven: bool,
    /// What waits while it gives none: else it is [`Core::waits`].
    waits: Waits,
    quiet_until: Option<i64>,

    /// Its last Announces: number, and hash without the flags.
    sent: VecDeque<(u16, u64)>,
    home_sent: VecDeque<(u16, u64)>,
    /// Signs of another clock with its name, and of its own other port.
    twin_ns: VecDeque<i64>,
    one_network_ns: Option<i64>,

    next_announce: i64,
    next_sync: i64,
    announce_sequence: u16,
    sync_sequence: u16,
    delay_reqs: DelayReqLimit,

    changes: VecDeque<LeadChange>,
    change_sequence: u64,
}

fn lock(core: &Mutex<Core>) -> MutexGuard<'_, Core> {
    core.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn giving_why(core: &Core) -> LeadWhy {
    if core.serving() {
        LeadWhy::OwnTime
    } else {
        LeadWhy::HomesTime
    }
}

impl Lead {
    /// The port `number` of the clock whose leading ports have `core`. It
    /// begins with a look.
    pub(crate) fn new(
        core: Arc<Mutex<Core>>,
        config: LeadConfig,
        domain: u8,
        minor_version: u8,
        me: PortIdentity,
        seed: u64,
        now_ns: i64,
    ) -> Lead {
        let (agreed, view) = {
            let mut core = lock(&core);
            core.add(me.port, &config);
            (core.agreed.0, core.view())
        };
        let first = config.seen.is_none();
        let seen = config.seen.map(|seen| seen.other).unwrap_or_default();
        let mut lead = Lead {
            core,
            view: View {
                ports: view.ports,
                ..View::default()
            },
            number: 0,
            agreed,
            losses: 0,
            generation: None,
            path_trace: config.path_trace,
            domain,
            minor_version,
            me,
            seed: mix(seed),
            state: LeadState::Off,
            why: LeadWhy::Ended,
            since_ns: now_ns,
            asks: None,
            passed_ns: now_ns,
            clocks: Clocks::new(domain),
            judged: Vec::new(),
            line_there: None,
            other_known: seen.is_empty(),
            seen,
            cable: None,
            look_since: None,
            first,
            unjudged: false,
            refused: None,
            given: None,
            proven: false,
            waits: Waits {
                yes: first.then_some(Yes::Join),
                ..Waits::default()
            },
            quiet_until: None,
            sent: VecDeque::new(),
            home_sent: VecDeque::new(),
            twin_ns: VecDeque::new(),
            one_network_ns: None,
            next_announce: 0,
            next_sync: 0,
            announce_sequence: mix(seed ^ 1) as u16,
            sync_sequence: mix(seed ^ 2) as u16,
            delay_reqs: DelayReqLimit::default(),
            changes: VecDeque::new(),
            change_sequence: 0,
        };
        lead.with_core(|lead, core| lead.happens(core, Event::M2, now_ns));
        // Nothing to say before the state of its cable is known.
        lead.changes.clear();
        lead
    }

    fn with_core<R>(&mut self, f: impl FnOnce(&mut Lead, &mut Core) -> R) -> R {
        let core = self.core.clone();
        let mut core = lock(&core);
        f(self, &mut core)
    }

    /// The port is given up: the others go on as they were.
    pub(crate) fn close(&mut self, now_ns: i64) {
        self.end(now_ns);
        self.with_core(|lead, core| core.remove(lead.me.port));
    }

    // ------------------------------------------------------- what comes in

    /// The state of its interface: whether there is a cable, and what
    /// speaks against giving time there.
    pub(crate) fn foot(&mut self, cable: bool, refused: Option<LeadRefusal>, now_ns: i64) {
        self.refused = refused;
        if self.cable.replace(cable) == Some(cable) {
            return;
        }
        // However short a break was, another clock may lead there now, and the
        // cable may be in another network.
        let event = if cable { Event::C2 } else { Event::C1 };
        self.with_core(|lead, core| lead.happens(core, event, now_ns));
    }

    /// The host has other evidence that this is still home, or still the
    /// other network (devices it found by their names, say).
    pub(crate) fn recognised(&mut self, home: bool) {
        if home {
            self.with_core(|_, core| core.home_known = true);
        } else {
            self.other_known = true;
        }
    }

    /// The person ends the join.
    pub(crate) fn end(&mut self, now_ns: i64) {
        self.with_core(|lead, core| lead.happens(core, Event::M3, now_ns));
    }

    /// The person answers. Whether it counted: not a yes to what is no
    /// longer asked, or to a jump that is another one now.
    /// A yes about home's time or home's clock is one for all the networks led.
    pub(crate) fn answer(&mut self, answer: Answer, now_ns: i64) -> bool {
        self.with_core(|lead, core| lead.take_answer(core, answer, now_ns))
    }

    fn take_answer(&mut self, core: &mut Core, answer: Answer, now_ns: i64) -> bool {
        match answer {
            Answer::NotNow => self.happens(core, Event::M5, now_ns),
            Answer::Join => {
                if self.state != LeadState::Off {
                    return false;
                }
                self.first = true;
                self.waits.yes = Some(Yes::Join);
                self.happens(core, Event::M4, now_ns);
            }
            Answer::Yes(question) => {
                // The jump may be another one since it was last asked about.
                let asked = match (self.asks, self.waits(core).jump) {
                    (Some(Question::Jump(_)), jump) => jump.map(Question::Jump),
                    (asked, _) => asked,
                };
                let Some(asked) = asked.filter(|asked| asked.is_as(&question, 2)) else {
                    return false;
                };
                self.happens(core, Event::M4, now_ns);
                let agreed = match asked {
                    Question::Jump(jump) => Agreed::Jump(jump),
                    Question::HomeNotKnown => Agreed::HomeKnown,
                    _ => return true,
                };
                core.agreed = (core.agreed.0 + 1, Some(agreed));
                self.agreed = core.agreed.0;
                if let (Agreed::Jump(jump), Some(held)) = (agreed, core.waits.jump) {
                    if core.held.is_some() && held.one_with(&jump) {
                        core.waits.yes = Some(Yes::Jump);
                    }
                }
            }
        }
        true
    }

    /// What waits in its network: that of all who give the time, or its own.
    fn waits<'a>(&'a self, core: &'a Core) -> &'a Waits {
        if self.sends() {
            &core.waits
        } else {
            &self.waits
        }
    }

    /// Whether it knows of all the computer's sleeps up to `resumes`. If not,
    /// what is heard now would be answered with the time from before.
    pub(crate) fn awake(&self, resumes: u64) -> bool {
        self.view.resumes.is_none_or(|known| known >= resumes)
    }

    /// One message heard in the other network, that came at local time
    /// `at_ns` from `source`. Gives the Delay_Resp, when it is a Delay_Req to
    /// answer.
    pub(crate) fn hear(
        &mut self,
        buf: &[u8],
        at_ns: i64,
        source: Option<Ipv4Addr>,
    ) -> Option<Vec<u8>> {
        let (header, message) = ptp_heard::read(buf)?;
        if header.source.clock == self.me.clock {
            if matches!(message, Message::Announce(_)) && header.domain == self.domain {
                self.own_name_heard(buf, &header, at_ns);
            }
            return None;
        }
        let announced = self.clocks.hear(buf, &header, &message, at_ns);
        if let Some(port) = announced {
            self.judge_announce(port);
        }
        let Message::DelayReq { .. } = message else {
            return None;
        };
        if header.domain != self.domain || !self.sends() {
            return None;
        }
        let line = self.given.as_ref()?.line;
        if !self.delay_reqs.admit(header.source, source, at_ns) {
            return None;
        }
        let mut reply = self.header(ptp::DELAY_RESP, 0, header.sequence_id, 0);
        reply.correction = header.correction;
        let message = Message::DelayResp {
            receive_ns: line.ptp_ns(at_ns),
            requesting: header.source,
        };
        self.write(&reply, &message)
    }

    /// An Announce with this clock's identity: its own, heard back; that of
    /// its port at home, and so both cables are in one network; or another
    /// clock's.
    fn own_name_heard(&mut self, buf: &[u8], header: &Header, at_ns: i64) {
        let this = (header.sequence_id, announce_hash(buf));
        if self.sent.contains(&this) {
            return;
        }
        if self.home_sent.contains(&this) {
            self.one_network_ns = Some(at_ns);
            return;
        }
        let port = header.source.port;
        if port != self.me.port && self.view.ports.contains(&port) {
            // Another leading port of this clock: no twin.
            return;
        }
        self.twin_ns.push_back(at_ns);
        while self.twin_ns.len() > 2 {
            self.twin_ns.pop_front();
        }
    }

    /// Weighs a new Announce against what this port says, or would say.
    fn judge_announce(&mut self, port: PortIdentity) {
        let clocks = &self.clocks;
        self.judged
            .retain(|judged| clocks.get(judged.port).is_some());
        let Some(ours) = self.compared() else { return };
        let Some(said) = self.clocks.get(port).and_then(|h| h.said.as_ref()) else {
            return;
        };
        let verdict = self.verdict(port, said, &ours);
        match self.judged.iter_mut().find(|judged| judged.port == port) {
            Some(judged) => {
                judged.times = if judged.last == verdict {
                    judged.times + 1
                } else {
                    1
                };
                judged.last = verdict;
                if judged.times >= 2 {
                    judged.counts = Some(verdict);
                }
            }
            None => self.judged.push(Judged {
                port,
                last: verdict,
                times: 1,
                counts: None,
                false_since: None,
            }),
        }
    }

    /// What this port says, or would say if it gave home's time now.
    fn compared(&self) -> Option<Announce> {
        match (&self.given, self.state) {
            (Some(given), LeadState::Giving | LeadState::Holding) => Some(given.name.announce),
            _ => Some(self.view.name.as_ref()?.announce),
        }
    }

    fn verdict(&self, port: PortIdentity, said: &Said, ours: &Announce) -> Verdict {
        let named = said.announce.grandmaster;
        let homes = self.state == LeadState::Holding && self.view.named == Some(named);
        let less = ptp_heard::order((&said.announce, port), (ours, self.me)).is_lt();
        Verdict {
            same: homes || named == ours.grandmaster,
            wins: homes || less,
        }
    }

    /// Whether an Announce only offers this clock its own time (b12).
    fn is_own_time(&self, said: &Said) -> bool {
        said.announce.grandmaster == self.me.clock
            || (self.path_trace && said.path.has(self.me.clock))
    }

    // ------------------------------------------------------- the time given

    /// Takes over what home's word has for this port. Gives whether the
    /// computer slept.
    fn take_home(&mut self, core: &mut Core, now_ns: i64) -> bool {
        let Some(home) = &core.word else { return false };
        if home.identity != self.me.clock {
            // Home took a new name after a clash.
            self.me.clock = home.identity;
            self.sent.clear();
            self.home_sent.clear();
            self.twin_ns.clear();
        }
        let slept = self.view.resumes.is_some_and(|known| known != home.resumes);
        if slept {
            // Whatever was proven was so before, and no line holds any more.
            self.proven = false;
            self.given = None;
            self.line_there = None;
            self.waits.yes = None;
        }
        if let Some(sent) = home.announced.filter(|sent| !self.home_sent.contains(sent)) {
            if self.home_sent.len() >= ANNOUNCES_KEPT {
                self.home_sent.pop_front();
            }
            self.home_sent.push_back(sent);
        }
        let before = self.generation.replace(home.generation);
        if before.is_some_and(|before| before != home.generation) {
            self.waits.stepped();
        }
        self.view = core.view();
        for (port, at) in &home.own_ports {
            // One that is none of ours: it cannot be told which cable it is.
            if *port == self.me.port || !self.view.ports.contains(port) {
                self.one_network_ns = self.one_network_ns.max(Some(*at));
            }
        }
        if self.sends() && core.home_known && self.asks == Some(Question::HomeNotKnown) {
            self.asks = None;
        }
        if !slept && self.sends() {
            self.go_with_the_others(core, now_ns);
        }
        slept
    }

    /// Another port found first that home's clock was lost, or is back: the
    /// time is one for all.
    fn go_with_the_others(&mut self, core: &mut Core, now_ns: i64) {
        if self.number == core.number || core.given.is_none() {
            return;
        }
        if self.number < core.unasked {
            // It stood still while they went on to a time that a person was to
            // be asked about first: its network is asked about by itself.
            self.stop(core, now_ns);
            self.waits = Waits::default();
            self.go(LeadState::Waiting, LeadWhy::HomeHasNoTime, now_ns);
            return;
        }
        self.take_given(core, now_ns);
        match (self.state, core.held) {
            (LeadState::Giving, Some(why)) => {
                self.next_announce = now_ns;
                self.go(LeadState::Holding, why, now_ns);
            }
            (LeadState::Holding, None) => {
                self.go(LeadState::Giving, giving_why(core), now_ns);
            }
            _ => {}
        }
    }

    /// The time with its name, in one go. Another grandmaster is announced at
    /// once, so that no Sync goes out under the name before.
    fn take_given(&mut self, core: &Core, now_ns: i64) {
        let named = |given: &Given| given.name.announce.grandmaster;
        if self.given.as_ref().map(named) != core.given.as_ref().map(named) {
            self.next_announce = now_ns;
        }
        self.given.clone_from(&core.given);
        self.number = core.number;
        self.view.named = core.named;
    }

    /// Which jump waits in its network, while it does not give the time there.
    fn weigh_jump(&mut self, core: &mut Core, now_ns: i64) {
        if self.sends() {
            self.agreed = core.agreed.0;
            return;
        }
        let ns = self.jump_ns(now_ns);
        core.weigh(&mut self.waits, self.losses, ns, now_ns);
        self.losses = core.losses;
        if self.agreed == core.agreed.0 {
            return;
        }
        // A person said yes at another port: to the same thing?
        self.agreed = core.agreed.0;
        let same = match (core.agreed.1, self.waits.jump) {
            (Some(Agreed::Jump(jump)), Some(waits)) => waits.one_with(&jump),
            _ => false,
        };
        let doubted = self.waits.jump.is_some_and(|jump| jump.doubt.is_some());
        if same && (self.waits.yes.is_none() || doubted) {
            self.waits.yes = Some(Yes::Jump);
        }
        if self.state == LeadState::Asking {
            let answered = match self.asks {
                Some(Question::Jump(_)) => same,
                Some(Question::HomeNotKnown) => core.agreed.1 == Some(Agreed::HomeKnown),
                _ => false,
            };
            if answered {
                self.happens(core, Event::M4, now_ns);
            }
        }
    }

    /// How far home's time is ahead of the one the other network has: this
    /// port's own while it gives it, else the last one given or heard there.
    /// `None` when that may have drifted by more than 1 ms, and by more than
    /// the figure itself.
    fn jump_ns(&self, now_ns: i64) -> Option<i64> {
        let time = self.view.time?.ptp_ns(now_ns);
        if let Some(given) = self.given.as_ref().filter(|_| self.sends()) {
            return Some(time.saturating_sub(given.line.ptp_ns(now_ns)));
        }
        let there = self.line_there?;
        let ns = time.saturating_sub(there.ptp_ns(now_ns));
        let drifted = now_ns.saturating_sub(there.local_ref) / ORDINARY_DRIFT;
        (drifted <= ns.saturating_abs().max(APART_NS)).then_some(ns)
    }

    // ------------------------------------------------------- what happens

    /// Takes home's word and decides: to be called every few milliseconds,
    /// and right before anything is sent.
    pub(crate) fn tick(&mut self, word: HomeWord, now_ns: i64) {
        self.with_core(|lead, core| {
            core.take(word, now_ns);
            lead.pass(core, now_ns);
        });
    }

    fn pass(&mut self, core: &mut Core, now_ns: i64) {
        self.passed_ns = now_ns;
        if self.take_home(core, now_ns) {
            self.happens(core, Event::M1, now_ns);
        }
        if self.sends() {
            core.gives(self.me.port, now_ns);
        }
        self.look_around(core, now_ns);
        self.weigh_jump(core, now_ns);
        // One thing leads to the next: a look that ends, then home's time.
        for _ in 0..4 {
            let before = self.state;
            for event in self.happening(core, now_ns) {
                self.happens(core, event, now_ns);
                if self.state != before {
                    break;
                }
            }
            if self.state == before {
                break;
            }
        }
        self.go_on(core, now_ns);
    }

    /// What the other network's clocks and devices tell, whatever the state.
    fn look_around(&mut self, core: &Core, now_ns: i64) {
        let own_time = |_: &Heard, said: &Said| self.is_own_time(said);
        if let Some(line) = self.clocks.followed(now_ns, own_time).and_then(Heard::line) {
            if !self.sends() {
                self.line_there = Some(line);
            }
        }
        let home = core.word.as_ref();
        let leader = home.and_then(|home| home.leader.as_ref()).map(|l| l.port);
        let time = home.and_then(|home| home.time).map(|t| t.ptp_ns(now_ns));
        // The clock home follows, by the very same port, with the same time.
        if let Some((heard, time)) = leader.and_then(|p| self.clocks.get(p)).zip(time) {
            let ahead = heard.ahead_ns().map(|ahead| now_ns.saturating_add(ahead));
            let same = ahead.is_some_and(|there| (time - there).abs() <= APART_NS);
            if heard.counts(now_ns) && heard.gives_time(now_ns) && same {
                self.one_network_ns = Some(now_ns);
            }
        }
        self.recognise_other(now_ns);
        let time = time.filter(|_| core.source(now_ns) == Source::Good);
        for judged in &mut self.judged {
            let ahead = self.clocks.get(judged.port).and_then(|h| h.ahead_ns());
            let apart = ahead.zip(time).is_some_and(|(ahead, time)| {
                (now_ns.saturating_add(ahead) - time).abs() > APART_NS
            });
            judged.false_since = apart.then(|| judged.false_since.unwrap_or(now_ns));
        }
    }

    fn recognise_other(&mut self, now_ns: i64) {
        let (leaders, devices) = self.clocks.names(now_ns);
        if !self.other_known {
            let names = |heard: &[Named]| heard.iter().map(|named| named.name).collect::<Vec<_>>();
            self.other_known = self.seen.fits(&names(&leaders), &names(devices));
        }
        if !self.other_known || self.state == LeadState::Off {
            return;
        }
        let NetworkSeen {
            leaders: led,
            devices: asked,
            ..
        } = &mut self.seen;
        for (kept, heard) in [(led, &leaders[..]), (asked, devices)] {
            let lately = |name| {
                let named = heard.iter().find(|named| named.name == name);
                named.is_some_and(|named| now_ns - named.last_ns < NAME_STAYS_NS)
            };
            for named in heard {
                let established = named.last_ns - named.first_ns >= NAME_STAYS_NS;
                NetworkSeen::learn(kept, named.name, established, lately);
            }
        }
    }

    /// All that happens now, the weightiest first.
    fn happening(&self, core: &Core, now_ns: i64) -> Vec<Event> {
        let mut events = Vec::with_capacity(4);
        match self.refused {
            Some(LeadRefusal::Wireless) => events.push(Event::M6),
            Some(LeadRefusal::OtherSubnet) => events.push(Event::C6),
            None => {}
        }
        let lately = |at: Option<i64>| at.is_some_and(|at| now_ns - at < OVER_NS);
        if lately(self.one_network_ns) {
            events.push(Event::B10);
        }
        if self.twin(now_ns) {
            events.push(Event::B11);
        }
        if self.state == LeadState::Off {
            // Only what is over by itself ends by itself.
            let over = match self.why {
                LeadWhy::OneNetwork => !lately(self.one_network_ns),
                LeadWhy::Refused(_) => true,
                LeadWhy::OtherDomain(_) => {
                    let ours = self.clocks.counting(now_ns).next().is_some();
                    ours || !self.clocks.other_domain_since(now_ns - OVER_NS)
                }
                _ => false,
            };
            if over && events.is_empty() {
                events.push(Event::M4);
            }
            return events;
        }
        if self.cable != Some(true) {
            return events;
        }
        if self.state == LeadState::Looking {
            let Some(since) = self.look_since else {
                return events;
            };
            let long = now_ns - since;
            if long < LOOK_NS || (long < LONG_LOOK_NS && self.clocks.unannounced(now_ns)) {
                return events;
            }
            if !self.other_known {
                if long >= RECOGNISE_NS {
                    events.push(Event::C5);
                }
                return events;
            }
        }
        events.extend(self.there(now_ns).map(|(event, _)| event));
        events.extend(self.at_home(core, now_ns));
        events
    }

    fn twin(&self, now_ns: i64) -> bool {
        let first = self.twin_ns.front();
        self.twin_ns.len() == 2
            && first.is_some_and(|at| now_ns - at < TWICE_NS + ANNOUNCE_NS)
            && self.twin_ns[1] - self.twin_ns[0] < TWICE_NS
    }

    /// What the clocks of the other network make happen, and which of them.
    fn there(&self, now_ns: i64) -> Option<(Event, Option<PortIdentity>)> {
        let ours = self.compared();
        let mut found: Vec<(Event, PortIdentity)> = Vec::new();
        for (heard, said) in self.clocks.counting(now_ns) {
            if self.is_own_time(said) {
                continue;
            }
            let judged = self.judged.iter().find(|judged| judged.port == heard.port);
            let counts = judged.and_then(|judged| judged.counts);
            let verdict = match (counts, &ours) {
                (Some(verdict), _) => verdict,
                (None, Some(ours)) => self.verdict(heard.port, said, ours),
                (None, None) => continue,
            };
            let gives = heard.gives_time(now_ns);
            let false_name = judged
                .and_then(|judged| judged.false_since)
                .is_some_and(|since| now_ns - since >= S);
            let steps = ours.map_or(0, |ours| ours.steps_removed);
            let event = match verdict {
                Verdict { same: true, .. } if !gives => continue,
                Verdict { same: true, .. } if false_name && self.state != LeadState::Holding => {
                    Event::B8
                }
                Verdict { same: true, wins } => {
                    if self.state == LeadState::Giving && !wins {
                        continue;
                    }
                    if said.announce.steps_removed < steps {
                        Event::B5
                    } else {
                        Event::B4
                    }
                }
                Verdict { wins: true, .. } if gives => Event::B6,
                Verdict { wins: true, .. } => Event::B7,
                _ if said.announce.steps_removed >= 1
                    && !self.seen.replaced.contains(&heard.port.clock) =>
                {
                    Event::B13
                }
                _ => Event::B2,
            };
            found.push((event, heard.port));
        }
        let weight = |event: Event| match event {
            Event::B8 => 0,
            Event::B5 | Event::B4 => 1,
            Event::B6 => 2,
            Event::B13 => 3,
            Event::B7 => 4,
            _ => 5,
        };
        found.sort_by_key(|(event, port)| (weight(*event), port.clock, port.port));
        let most = found.first().map(|(event, port)| (*event, Some(*port)));
        if self.state == LeadState::Quiet {
            return self.still_quiet(most, now_ns);
        }
        most.or_else(|| {
            let none = self.clocks.counting(now_ns).next().is_none();
            let elsewhere = self.clocks.other_domain(now_ns).filter(|_| none);
            Some((
                match elsewhere {
                    Some(_) => Event::B14,
                    None => Event::B1,
                },
                None,
            ))
        })
    }

    /// While it is quiet: whether the clock it is quiet for is gone (b9), or
    /// has become the worse one (b2).
    fn still_quiet(
        &self,
        most: Option<(Event, Option<PortIdentity>)>,
        now_ns: i64,
    ) -> Option<(Event, Option<PortIdentity>)> {
        let quiet = matches!(
            most,
            Some((Event::B4 | Event::B5 | Event::B6 | Event::B8, _))
        );
        if quiet {
            return most;
        }
        let port = match self.why {
            LeadWhy::BetterClock(port) | LeadWhy::SameClock(port) | LeadWhy::FalseName(port) => {
                port
            }
            _ => return Some((Event::B9, None)),
        };
        let there = self.clocks.get(port).filter(|heard| !heard.gone(now_ns));
        if there.is_some_and(|heard| !heard.gives_time(now_ns)) {
            // Between its last Sync and its time-out.
            return None;
        }
        if there.is_some() {
            // Without a time of its own it has nothing to compare.
            return self.compared().map(|_| (Event::B2, Some(port)));
        }
        let over = self.quiet_until.is_some_and(|until| now_ns >= until);
        over.then_some((Event::B9, Some(port)))
    }

    /// What home's clock makes happen.
    fn at_home(&self, core: &Core, now_ns: i64) -> Option<Event> {
        match core.source(now_ns) {
            Source::Never => return None,
            Source::Doubted => return Some(Event::H3),
            Source::Lost => return Some(Event::H4),
            Source::StepHeld => return Some(Event::H7),
            Source::Circle => return Some(Event::H14),
            Source::Good => {}
        }
        if !core.home_known && !core.serving() {
            return Some(Event::H13);
        }
        let new = !core.serving() && core.new_name();
        let waits = self.waits(core);
        // The figure of a jump is up to 1 ms old; this is as it is now.
        let jump = self.jump_ns(now_ns);
        let far = waits.far() || jump.is_none_or(|ns| ns.abs() > APART_NS);
        Some(match self.state {
            LeadState::Giving if far && new => Event::H10,
            LeadState::Giving if far => Event::H6,
            LeadState::Holding if far && waits.yes == Some(Yes::Jump) => Event::H8,
            _ if far => Event::H2,
            _ if core.serving() => Event::H12,
            LeadState::Giving | LeadState::Holding if new => Event::H9,
            LeadState::Giving if jump != Some(0) => Event::H5,
            LeadState::Giving if self.says_else() => Event::H11,
            LeadState::Giving if core.spread.class > 0 => Event::H15,
            _ => Event::H1,
        })
    }

    /// Whether home's leader says something else of its time than what this
    /// port last passed on.
    fn says_else(&self) -> bool {
        let given = self.given.as_ref().map(|given| &given.name);
        self.view.name.as_ref() != given
    }

    // -------------------------------------------------------- what follows

    /// Does what the table says about `event`.
    fn happens(&mut self, core: &mut Core, event: Event, now_ns: i64) {
        // The verdict of a look that ended before home had a time to compare:
        // as if the look ended now.
        let of_the_look = self.state == LeadState::Waiting
            && self.unjudged
            && self.compared().is_some()
            && matches!(
                event,
                Event::B1
                    | Event::B2
                    | Event::B4
                    | Event::B5
                    | Event::B6
                    | Event::B7
                    | Event::B8
                    | Event::B13
                    | Event::B14
            );
        let column = if of_the_look {
            LeadState::Looking
        } else {
            self.state
        };
        let cell = cell(event, column);
        if self.state == LeadState::Looking || of_the_look {
            if let Cell::To(LeadState::Waiting) = cell {
                self.unjudged = self.compared().is_none();
                if self.compared().is_some() {
                    self.first = false;
                }
            }
        }
        match cell {
            Cell::Stay | Cell::Never => self.say_again(event, now_ns),
            Cell::To(state) => self.enter(core, state, event, now_ns),
            Cell::Look => self.look(core, now_ns),
            Cell::Proven => {
                if self.proven || core.lock_stood(now_ns) {
                    self.give(core, now_ns);
                } else {
                    self.go(LeadState::Waiting, LeadWhy::NotProven, now_ns);
                }
            }
            Cell::Jump => self.jump(core, now_ns),
            Cell::Accepted if event == Event::H8 => self.jump(core, now_ns),
            Cell::Accepted => match self.asks.take() {
                Some(Question::Jump(_)) => core.waits.yes = Some(Yes::Jump),
                Some(Question::HomeNotKnown) => core.home_known = true,
                _ => {}
            },
            Cell::HoldAndAsk => {
                self.hold(core, LeadWhy::HomeNotKnown, now_ns);
                if core.home_unknown_for(now_ns) >= RECOGNISE_NS {
                    self.asks = Some(Question::HomeNotKnown);
                }
            }
            Cell::AskLater => match event {
                Event::H13 if core.home_unknown_for(now_ns) < RECOGNISE_NS => {
                    self.go(LeadState::Waiting, LeadWhy::HomeHasNoTime, now_ns);
                }
                Event::H13 => self.ask(core, Question::HomeNotKnown, now_ns),
                _ => self.ask(core, Question::OtherNotKnown, now_ns),
            },
            Cell::AskOrQuiet => match self.there(now_ns) {
                Some((_, Some(port))) if self.first => {
                    self.ask(core, Question::HomeWouldLose(port), now_ns);
                }
                _ => self.enter(core, LeadState::Quiet, event, now_ns),
            },
            // Figure 35 was asked when it was heard.
            Cell::IfNearer => self.enter(core, LeadState::Quiet, event, now_ns),
            Cell::Anew => {
                self.go(LeadState::Waiting, LeadWhy::HomeHasNoTime, now_ns);
            }
            Cell::AskStill => {
                let (Some(Question::Jump(_)), Some(jump)) = (self.asks, self.waits.jump) else {
                    return;
                };
                if event == Event::H2 && self.has_to_ask(core, &jump) {
                    // The figure of a question is kept as it is now.
                    self.ask(core, Question::Jump(jump), now_ns);
                } else {
                    self.go(LeadState::Waiting, LeadWhy::HomeHasNoTime, now_ns);
                }
            }
        }
    }

    /// Whether a person has to say yes to `jump` first, and has not. Joining the
    /// networks was a yes to their first jump, not to a clock that is in doubt.
    fn has_to_ask(&self, core: &Core, jump: &Jump) -> bool {
        let yes = self.waits(core).yes;
        match jump.doubt {
            Some(_) => yes != Some(Yes::Jump),
            None => core.comes_back == ComesBack::Ask && yes.is_none(),
        }
    }

    /// The other network's time would jump, or may (note c).
    fn jump(&mut self, core: &mut Core, now_ns: i64) {
        let Some(jump) = self.waits(core).jump else {
            return;
        };
        if !self.sends() && core.others_wait(self.me.port, now_ns) {
            // One question and one moment for all the networks led.
            let why = LeadWhy::HomeJumped(jump.ns.unwrap_or(0));
            self.go(LeadState::Waiting, why, now_ns);
            return;
        }
        let holds = self.state == LeadState::Holding;
        let asks = self.has_to_ask(core, &jump);
        let stood = core.lock_stood(now_ns);
        if stood && !asks {
            self.give(core, now_ns);
        } else if holds {
            let why = LeadWhy::HomeJumped(jump.ns.unwrap_or(0));
            self.go(LeadState::Holding, why, now_ns);
            self.asks = asks.then_some(Question::Jump(jump));
        } else if stood {
            self.ask(core, Question::Jump(jump), now_ns);
        } else {
            self.go(LeadState::Waiting, LeadWhy::NotProven, now_ns);
        }
    }

    /// Goes to `state` because of `event`.
    fn enter(&mut self, core: &mut Core, state: LeadState, event: Event, now_ns: i64) {
        match state {
            LeadState::Off => {
                let why = match event {
                    Event::B10 => LeadWhy::OneNetwork,
                    Event::B14 => {
                        LeadWhy::OtherDomain(self.clocks.other_domain(now_ns).unwrap_or(0))
                    }
                    Event::C6 => LeadWhy::Refused(LeadRefusal::OtherSubnet),
                    Event::M6 => LeadWhy::Refused(LeadRefusal::Wireless),
                    _ => LeadWhy::Ended,
                };
                self.stop(core, now_ns);
                self.waits.yes = None;
                self.go(LeadState::Off, why, now_ns);
            }
            LeadState::Looking => {
                if event == Event::M4 {
                    match self.asks {
                        // From a jump straight on: only the lock has to stand.
                        Some(Question::Jump(_)) => {
                            self.waits.yes = Some(Yes::Jump);
                            self.go(LeadState::Waiting, LeadWhy::NotProven, now_ns);
                            return;
                        }
                        Some(Question::OtherNotKnown) => self.other_known = true,
                        Some(Question::HomeNotKnown) => core.home_known = true,
                        Some(Question::PassesTimeOn(port)) => {
                            let replaced = &mut self.seen.replaced;
                            NetworkSeen::learn(replaced, port.clock, true, |_| false);
                        }
                        _ => {}
                    }
                    self.first &= self.asks.is_none();
                    let (known, yes) = (self.other_known, self.waits.yes);
                    self.look(core, now_ns);
                    self.other_known = known;
                    // Still the join that was agreed to.
                    self.waits.yes = yes.filter(|yes| *yes == Yes::Join);
                } else {
                    self.look(core, now_ns);
                }
            }
            LeadState::Waiting => {
                self.go(LeadState::Waiting, LeadWhy::HomeHasNoTime, now_ns);
            }
            LeadState::Giving => self.give(core, now_ns),
            LeadState::Holding => {
                let jump = self.jump_ns(now_ns).unwrap_or(0);
                let why = match event {
                    Event::H7 => LeadWhy::StepHeld,
                    Event::H14 => LeadWhy::Circle,
                    Event::H2 | Event::H6 | Event::H10 => LeadWhy::HomeJumped(jump),
                    _ => LeadWhy::HomeLost,
                };
                self.hold(core, why, now_ns);
            }
            LeadState::Quiet => {
                let port = self.there(now_ns).and_then(|(_, port)| port);
                self.stop(core, now_ns);
                self.waits.yes = None;
                self.first = false;
                self.unjudged = false;
                let why = self.quiet_why(event, port.unwrap_or(self.me));
                self.go(LeadState::Quiet, why, now_ns);
                self.note_quiet(now_ns);
            }
            LeadState::Asking => {
                let port = self.there(now_ns).and_then(|(_, port)| port);
                let question = match (event, port) {
                    (Event::B13, Some(port)) => Question::PassesTimeOn(port),
                    _ => Question::NameTaken,
                };
                self.ask(core, question, now_ns);
            }
        }
    }

    fn quiet_why(&self, event: Event, port: PortIdentity) -> LeadWhy {
        match event {
            Event::B8 => LeadWhy::FalseName(port),
            Event::B6 => LeadWhy::BetterClock(port),
            _ => LeadWhy::SameClock(port),
        }
    }

    /// The time-out of the clock it is quiet for starts again: with up to a
    /// second more, so that two that wait do not begin together.
    fn note_quiet(&mut self, now_ns: i64) {
        let more = mix(self.seed ^ self.change_sequence) % S as u64;
        self.quiet_until = Some(now_ns + more as i64);
    }

    /// The state stays; its reason may be another one now.
    fn say_again(&mut self, event: Event, now_ns: i64) {
        match (self.state, event) {
            (LeadState::Quiet, Event::B4 | Event::B5 | Event::B6 | Event::B8) => {
                if let Some((_, Some(port))) = self.there(now_ns) {
                    let why = self.quiet_why(event, port);
                    self.go(LeadState::Quiet, why, now_ns);
                    self.note_quiet(now_ns);
                }
            }
            (LeadState::Holding, Event::H4) => {
                self.asks = None;
                self.go(LeadState::Holding, LeadWhy::HomeLost, now_ns);
            }
            (LeadState::Holding, Event::H7) => {
                self.asks = None;
                self.go(LeadState::Holding, LeadWhy::StepHeld, now_ns);
            }
            (LeadState::Holding, Event::H14) => {
                self.asks = None;
                self.go(LeadState::Holding, LeadWhy::Circle, now_ns);
            }
            (LeadState::Waiting, Event::H3 | Event::H4 | Event::H7 | Event::H14) => {
                self.go(LeadState::Waiting, LeadWhy::HomeHasNoTime, now_ns);
            }
            _ => {}
        }
    }

    fn ask(&mut self, core: &mut Core, question: Question, now_ns: i64) {
        self.stop(core, now_ns);
        self.go(LeadState::Asking, LeadWhy::Asked(question), now_ns);
        self.asks = Some(question);
    }

    /// Begins to look at the network anew. A yes to a jump is void then; that
    /// to joining holds until a look has ended.
    fn look(&mut self, core: &mut Core, now_ns: i64) {
        self.stop(core, now_ns);
        if !self.first {
            self.waits.yes = None;
        }
        self.clocks.clear();
        self.judged.clear();
        self.twin_ns.clear();
        self.unjudged = false;
        self.other_known = self.seen.is_empty();
        let cable = self.cable == Some(true);
        self.look_since = cable.then_some(now_ns);
        let why = if cable {
            LeadWhy::Listening
        } else {
            LeadWhy::NoCable
        };
        self.go(LeadState::Looking, why, now_ns);
    }

    /// Gives home's time from now on, and with it all who give time.
    fn give(&mut self, core: &mut Core, now_ns: i64) {
        if !self.sends() && core.others_wait(self.me.port, now_ns) {
            let ns = core.jump_ns(now_ns).unwrap_or(0);
            self.go(LeadState::Waiting, LeadWhy::HomeJumped(ns), now_ns);
            return;
        }
        let waits = self.waits(core);
        let yes = (waits.yes, waits.jump);
        if !core.give(self.me.port, yes, now_ns) {
            return;
        }
        if !self.sends() {
            self.next_announce = now_ns;
            self.next_sync = now_ns;
        }
        self.take_given(core, now_ns);
        self.proven = true;
        self.waits.yes = None;
        self.first = false;
        self.unjudged = false;
        self.asks = None;
        self.go(LeadState::Giving, giving_why(core), now_ns);
    }

    /// Goes on with the time it gives, in its own name.
    fn hold(&mut self, core: &mut Core, why: LeadWhy, now_ns: i64) {
        if self.state != LeadState::Holding {
            core.hold(why, now_ns);
            if core.held.is_none() {
                return;
            }
            self.take_given(core, now_ns);
            self.next_announce = now_ns;
            self.asks = None;
        }
        self.go(LeadState::Holding, why, now_ns);
    }

    /// While it gives home's time: the time and the name as they are now.
    fn go_on(&mut self, core: &mut Core, now_ns: i64) {
        if self.state != LeadState::Giving || core.source(now_ns) != Source::Good {
            return;
        }
        if core.go_on() {
            self.take_given(core, now_ns);
            self.go(LeadState::Giving, giving_why(core), now_ns);
        }
    }

    /// Nothing is given here any more. The other network goes on with the time
    /// it had last.
    fn stop(&mut self, core: &mut Core, now_ns: i64) {
        if self.sends() {
            self.waits = core.waits.clone();
            self.losses = core.losses;
            if let Some(given) = &self.given {
                self.line_there = Some(ClockModel {
                    local_ref: now_ns,
                    ptp_ref: given.line.ptp_ns(now_ns),
                    drift: core.drift,
                });
            }
            core.leave(self.me.port);
        }
        self.given = None;
        self.asks = None;
    }

    fn go(&mut self, state: LeadState, why: LeadWhy, now_ns: i64) {
        let moved = self.state != state;
        if moved {
            self.since_ns = now_ns;
            self.asks = None;
        }
        // A figure that moves is no new reason.
        let same = matches!(
            (self.why, why),
            (LeadWhy::HomeJumped(_), LeadWhy::HomeJumped(_))
                | (
                    LeadWhy::Asked(Question::Jump(_)),
                    LeadWhy::Asked(Question::Jump(_))
                )
        );
        let said = moved || (self.why != why && !same);
        self.state = state;
        self.why = why;
        if said {
            // Of several at one moment only the last was ever so.
            if self.changes.back().is_some_and(|last| last.at_ns == now_ns) {
                self.changes.pop_back();
            }
            self.change_sequence += 1;
            if self.changes.len() >= CHANGES_KEPT {
                self.changes.pop_front();
            }
            self.changes.push_back(LeadChange {
                at_ns: now_ns,
                sequence: self.change_sequence,
                state,
                why,
            });
        }
    }

    // ------------------------------------------------------- what goes out

    /// Whether it gives time now.
    pub(crate) fn sends(&self) -> bool {
        matches!(self.state, LeadState::Giving | LeadState::Holding)
    }

    fn header(&self, kind: u8, flags: u16, sequence_id: u16, log_interval: i8) -> Header {
        Header {
            message_type: kind,
            domain: self.domain,
            flags,
            correction: 0,
            source: self.me,
            sequence_id,
            log_interval,
        }
    }

    fn write(&self, header: &Header, message: &Message) -> Option<Vec<u8>> {
        ptp::write(header, message).map(|bytes| with_minor_version(bytes, self.minor_version))
    }

    /// What is due now.
    pub(crate) fn poll(&mut self, now_ns: i64) -> Vec<Transmit> {
        let mut out = Vec::new();
        let Some(given) = self.given.clone().filter(|_| self.sends()) else {
            return out;
        };
        let transmit = |port, bytes, report| Transmit {
            port,
            bytes,
            report,
            group: Group::Primary,
            to: None,
        };
        if now_ns >= self.next_announce {
            self.next_announce = now_ns + ANNOUNCE_NS;
            self.announce_sequence = self.announce_sequence.wrapping_add(1);
            let sequence = self.announce_sequence;
            let header = self.header(ptp::ANNOUNCE, given.name.flags, sequence, 0);
            let message = Message::Announce(given.name.announce);
            if let Some(mut bytes) = self.write(&header, &message) {
                if !given.name.path.clocks().is_empty() {
                    given.name.path.append(&mut bytes);
                }
                if self.sent.len() >= ANNOUNCES_KEPT {
                    self.sent.pop_front();
                }
                self.sent.push_back((sequence, announce_hash(&bytes)));
                out.push(transmit(Port::General, bytes, None));
            }
        }
        if now_ns >= self.next_sync {
            // On the beat, unless it is a whole one behind.
            let next = self.next_sync + SYNC_NS;
            self.next_sync = if next > now_ns {
                next
            } else {
                now_ns + SYNC_NS
            };
            self.sync_sequence = self.sync_sequence.wrapping_add(1);
            let sequence = self.sync_sequence;
            let header = self.header(ptp::SYNC, ptp::FLAG_TWO_STEP, sequence, -3);
            if let Some(bytes) = self.write(&header, &Message::Sync { origin_ns: 0 }) {
                out.push(transmit(Port::Event, bytes, Some(Sent::Sync(sequence))));
            }
        }
        out
    }

    /// The Follow_Up of a Sync that left at `left_ns`: none if it has stopped
    /// giving time since.
    pub(crate) fn sent(&self, sequence: u16, left_ns: i64) -> Option<Vec<u8>> {
        let line = self.given.as_ref().filter(|_| self.sends())?.line;
        let message = Message::FollowUp {
            precise_origin_ns: line.ptp_ns(left_ns),
        };
        self.write(&self.header(ptp::FOLLOW_UP, 0, sequence, -3), &message)
    }

    /// When [`Lead::poll`] next has something to send.
    pub(crate) fn next_due_ns(&self) -> Option<i64> {
        self.sends().then(|| self.next_announce.min(self.next_sync))
    }

    // ------------------------------------------------------- what is said

    pub(crate) fn status(&self, now_ns: i64) -> LeadStatus {
        let ours = self.compared();
        let mut also_gives = None;
        let mut claims = None;
        for (heard, said) in self.clocks.counting(now_ns) {
            let Some(ours) = ours.as_ref().filter(|_| !self.is_own_time(said)) else {
                continue;
            };
            let verdict = self.verdict(heard.port, said, ours);
            let gives = heard.gives_time(now_ns);
            let long = now_ns - heard.first_ns.max(self.since_ns) >= GIVES_WAY_NS;
            if !verdict.wins && gives && long && self.sends() {
                also_gives = Some(heard.port);
            }
            // One that has just begun may be about to send Syncs.
            let begun = now_ns - heard.first_ns >= CLAIMS_NS;
            if verdict.wins && !verdict.same && !gives && begun && self.sends() {
                claims = Some(heard.port);
            }
        }
        LeadStatus {
            state: self.state,
            why: self.why,
            since_ns: self.since_ns,
            asks: self.asks,
            port: self.me,
            announces: self
                .given
                .as_ref()
                .filter(|_| self.sends())
                .map(|given| given.name.announce),
            spread_ns: self.view.spread_ns,
            jump_ns: self.jump_ns(now_ns),
            also_gives,
            claims,
            delay_reqs_refused: self.delay_reqs.refused,
            stands_still_ns: (now_ns - self.passed_ns >= STANDS_STILL_NS).then_some(self.passed_ns),
        }
    }

    /// What was seen of both networks up to now, to be kept with the join.
    pub(crate) fn seen(&self) -> BothSeen {
        BothSeen {
            home: lock(&self.core).seen.clone(),
            other: self.seen.clone(),
        }
    }

    /// The changes since `cursor`, which is moved past them.
    pub(crate) fn changes(&self, cursor: &mut u64) -> Vec<LeadChange> {
        let new = self.changes.iter().filter(|c| c.sequence > *cursor);
        let new: Vec<LeadChange> = new.copied().collect();
        if let Some(last) = new.last() {
            *cursor = last.sequence;
        }
        new
    }
}
