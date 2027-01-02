// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Why a clock is not ready, or what to know though it is: one [`Reason`]
//! for each cause, with its fixed code, its sentence and what to do next.
//! The sentences stand here and nowhere else; nothing compares them.

use std::net::IpAddr;

use crate::proto::ptp::ClockIdentity;

/// What a clock's time is wanted for: two different questions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Audio streams: everybody follows the same clock, whatever its date.
    Audio,
    /// The time of day of this computer.
    TimeOfDay,
}

/// What a reason means for one [`Purpose`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Not ready while it stands.
    Stops,
    /// Ready all the same, but worth knowing.
    Note,
    /// Of no matter for this purpose: not said.
    Silent,
}

/// One value a sentence names.
#[derive(Debug, Clone, PartialEq)]
pub enum Field {
    /// A name or an address.
    Text(String),
    /// Several names.
    List(Vec<String>),
    /// A number, in the unit the field's name says; `None` is not known.
    Number(Option<f64>),
}

/// What this computer does while clocks are heard in another domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OurPart {
    /// It listens for a clock to follow.
    Listens,
    /// It gives the time because it heard nobody in its own domain.
    LeadsUnasked,
    /// It was started to give the time.
    LeadsAsAsked,
}

/// Why a clock that leads and sends time is not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotFollowed {
    /// It says that 255 clocks or more stand between it and the source.
    TooManySteps,
    /// This computer ranks above it.
    RanksBelow,
    /// Not known here.
    NotKnown,
}

/// Why a clock is not ready, or what to know though it is. More reasons will
/// come; each keeps its [`Reason::code`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
#[allow(missing_docs)] // Each variant's sentence says what it is.
pub enum Reason {
    InterfaceAway {
        interface: String,
    },
    NoLink {
        interface: String,
    },
    CannotSend {
        event: bool,
        general: bool,
    },
    SyncsUnstamped {
        leader: ClockIdentity,
        permitted: bool,
    },
    StampsGone,
    OwnIdentityUsed {
        identity: ClockIdentity,
    },
    NotAllowed {
        leader: ClockIdentity,
    },
    SyncNoAnnounce {
        clock: ClockIdentity,
        seconds: u32,
    },
    AnnounceNoSync {
        leader: ClockIdentity,
    },
    LeaderSilent {
        leader: ClockIdentity,
        seconds: u32,
    },
    SyncNoFollowUp {
        leader: ClockIdentity,
    },
    HeardNotFollowed {
        clock: ClockIdentity,
        why: NotFollowed,
    },
    OtherDomain {
        clock: ClockIdentity,
        heard: u8,
        domain: u8,
        part: OurPart,
    },
    OnlyVersion1,
    OnlyEthernet,
    OnlyGptp,
    MayNotLead,
    AskedNoAnswer {
        address: IpAddr,
        seconds: u32,
    },
    AskedRefused {
        address: IpAddr,
    },
    AskedWithdrawn {
        address: IpAddr,
    },
    AskedWrongRate {
        address: IpAddr,
    },
    NoLeader {
        domain: u8,
        seconds: u32,
    },
    DelayWayDiffersWeE2e,
    DelayWayMayDiffer {
        leader: String,
    },
    DelayWayDiffersWeP2p,
    WayTooLong {
        leader: String,
        ms: Option<f64>,
    },
    DelayUnanswered {
        leader: String,
    },
    PeerUnanswered,
    DelayOld {
        leader: String,
        seconds: u32,
    },
    WayNotMeasuredSince {
        leader: String,
        seconds: u32,
    },
    LeaderCopied {
        leader: ClockIdentity,
    },
    StepHeld {
        by_ns: i64,
    },
    LeaderMoves {
        off_ns: Option<i64>,
    },
    PathDelayChanged {
        leader: ClockIdentity,
        before_ns: i64,
        now_ns: i64,
        /// Since it changed.
        seconds: u32,
        /// The largest error, if one direction alone changed.
        error_ns: i64,
    },
    Noisy {
        ms: f64,
    },
    Adjusting,
    Gathering {
        count: u64,
    },
    StillListening {
        seconds: u32,
    },
    NotKnownWhy {
        seconds: u32,
        count: u64,
        way: bool,
    },
    SharedClock,
    TimeScaleOwn,
    TimeNotVouched,
    Leader1970 {
        year: i64,
    },
    Leader37 {
        seconds: i64,
    },
    Leader36 {
        seconds: i64,
    },
    StepRefused {
        by_ns: i64,
    },
    UtcOffsetWrong {
        said: i32,
        here: i32,
    },
    UtcOffsetNotKnown,
    AccuracyNotSaid,
    TimeSettling,
    TimeNotSettled {
        seconds: u32,
        off_ns: Option<i64>,
    },
    DateNotChecked {
        by_ns: i64,
    },
    LeaderOff {
        by_ns: i64,
    },
    TwoLeaders {
        clocks: Vec<ClockIdentity>,
        domain: u8,
        followed: Option<ClockIdentity>,
    },
    LeadsAlone,
    EthernetNotLooked,
    AnotherProgram,
    StampsSoft,
    TimeNotCompared,
    LeaderHere,
    CardSettling,
    CardApart {
        seconds: u32,
        off_ns: Option<i64>,
        disagree: bool,
    },
    CardRefuses,
}

/// A length of time in the unit that reads best, without its sign.
pub(super) fn span(ns: i64) -> String {
    let ns = ns.unsigned_abs() as f64;
    let (value, unit) = if ns >= 1e9 {
        (ns / 1e9, "s")
    } else if ns >= 1e6 {
        (ns / 1e6, "ms")
    } else {
        (ns / 1e3, "µs")
    };
    format!("{} {unit}", short(value))
}

/// A number with one decimal below 10, and none where it says nothing.
fn short(value: f64) -> String {
    let tenths = (value * 10.0).round() / 10.0;
    if tenths >= 10.0 || tenths.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{tenths:.1}")
    }
}

fn ports(event: bool, general: bool) -> &'static str {
    match (event, general) {
        (true, true) => "319 and 320",
        (true, false) => "319",
        _ => "320",
    }
}

/// How a person runs the doctor here: on Windows there is no `sudo`.
const DOCTOR: &str = if cfg!(windows) {
    "anyway doctor"
} else {
    "sudo anyway doctor"
};

impl Reason {
    /// Its fixed code: what programs, metrics and alerts go by. It never
    /// changes.
    pub fn code(&self) -> &'static str {
        match self {
            Reason::InterfaceAway { .. } => "interface_away",
            Reason::NoLink { .. } => "no_link",
            Reason::CannotSend { .. } => "cannot_send",
            Reason::SyncsUnstamped { .. } => "syncs_unstamped",
            Reason::StampsGone => "stamps_gone",
            Reason::OwnIdentityUsed { .. } => "own_identity_used",
            Reason::NotAllowed { .. } => "not_allowed",
            Reason::SyncNoAnnounce { .. } => "sync_no_announce",
            Reason::AnnounceNoSync { .. } => "announce_no_sync",
            Reason::LeaderSilent { .. } => "leader_silent",
            Reason::SyncNoFollowUp { .. } => "sync_no_follow_up",
            Reason::HeardNotFollowed { .. } => "heard_not_followed",
            Reason::OtherDomain { .. } => "other_domain",
            Reason::OnlyVersion1 => "only_version_1",
            Reason::OnlyEthernet => "only_ethernet",
            Reason::OnlyGptp => "only_gptp",
            Reason::MayNotLead => "may_not_lead",
            Reason::AskedNoAnswer { .. } => "asked_no_answer",
            Reason::AskedRefused { .. } => "asked_refused",
            Reason::AskedWithdrawn { .. } => "asked_withdrawn",
            Reason::AskedWrongRate { .. } => "asked_wrong_rate",
            Reason::NoLeader { .. } => "no_leader",
            Reason::DelayWayDiffersWeE2e => "delay_way_differs_we_e2e",
            Reason::DelayWayMayDiffer { .. } => "delay_way_may_differ",
            Reason::DelayWayDiffersWeP2p => "delay_way_differs_we_p2p",
            Reason::WayTooLong { .. } => "way_too_long",
            Reason::DelayUnanswered { .. } => "delay_unanswered",
            Reason::PeerUnanswered => "peer_unanswered",
            Reason::DelayOld { .. } => "delay_old",
            Reason::WayNotMeasuredSince { .. } => "way_not_measured_since",
            Reason::LeaderCopied { .. } => "leader_copied",
            Reason::StepHeld { .. } => "step_held",
            Reason::LeaderMoves { .. } => "leader_moves",
            Reason::PathDelayChanged { .. } => "path_delay_changed",
            Reason::Noisy { .. } => "noisy",
            Reason::Adjusting => "adjusting",
            Reason::Gathering { .. } => "gathering",
            Reason::StillListening { .. } => "still_listening",
            Reason::NotKnownWhy { .. } => "not_known_why",
            Reason::SharedClock => "shared_clock",
            Reason::TimeScaleOwn => "time_scale_own",
            Reason::TimeNotVouched => "time_not_vouched",
            Reason::Leader1970 { .. } => "leader_1970",
            Reason::Leader37 { .. } => "leader_37",
            Reason::Leader36 { .. } => "leader_36",
            Reason::StepRefused { .. } => "step_refused",
            Reason::UtcOffsetWrong { .. } => "utc_offset_wrong",
            Reason::UtcOffsetNotKnown => "utc_offset_not_known",
            Reason::AccuracyNotSaid => "accuracy_not_said",
            Reason::TimeSettling => "time_settling",
            Reason::TimeNotSettled { .. } => "time_not_settled",
            Reason::DateNotChecked { .. } => "date_not_checked",
            Reason::LeaderOff { .. } => "leader_off",
            Reason::TwoLeaders { .. } => "two_leaders",
            Reason::LeadsAlone => "leads_alone",
            Reason::EthernetNotLooked => "ethernet_not_looked",
            Reason::AnotherProgram => "another_program",
            Reason::StampsSoft => "stamps_soft",
            Reason::TimeNotCompared => "time_not_compared",
            Reason::LeaderHere => "leader_here",
            Reason::CardSettling => "card_settling",
            Reason::CardApart { .. } => "card_apart",
            Reason::CardRefuses => "card_refuses",
        }
    }

    /// What it means for `purpose`, by itself.
    pub(super) fn level(&self, purpose: Purpose) -> Level {
        use Level::{Note, Silent, Stops};
        let (audio, time) = match self {
            Reason::DelayOld { seconds, .. } if *seconds <= super::DELAY_KEPT_S => (Note, Note),
            Reason::LeaderOff { .. }
            | Reason::TwoLeaders { .. }
            | Reason::LeadsAlone
            | Reason::EthernetNotLooked
            | Reason::AnotherProgram
            | Reason::StampsSoft
            | Reason::PathDelayChanged { .. }
            | Reason::TimeNotCompared => (Note, Note),
            Reason::Leader1970 { .. }
            | Reason::Leader37 { .. }
            | Reason::Leader36 { .. }
            | Reason::UtcOffsetWrong { .. } => (Note, Stops),
            // Exactly so far behind, and nobody knew the time: that is no
            // chance.
            Reason::DateNotChecked { by_ns } => match super::behind_by_the_leap_seconds(*by_ns) {
                Some(_) => (Silent, Stops),
                None => (Silent, Note),
            },
            Reason::SharedClock
            | Reason::TimeScaleOwn
            | Reason::TimeNotVouched
            | Reason::StepRefused { .. }
            | Reason::UtcOffsetNotKnown
            | Reason::AccuracyNotSaid
            | Reason::TimeSettling
            | Reason::TimeNotSettled { .. } => (Silent, Stops),
            _ => (Stops, Stops),
        };
        match purpose {
            Purpose::Audio => audio,
            Purpose::TimeOfDay => time,
        }
    }

    /// Whether it only says that a clock has begun a moment ago, as every
    /// one does.
    pub fn passes_by_itself(&self) -> bool {
        matches!(
            self,
            Reason::Gathering { .. }
                | Reason::StillListening { .. }
                | Reason::Adjusting
                | Reason::CardSettling
                | Reason::TimeSettling
        )
    }

    /// Whether it is shown only to those who ask for everything.
    pub fn only_on_request(&self) -> bool {
        matches!(self, Reason::TimeNotCompared)
    }

    /// What is so, in one or a few whole sentences.
    pub fn sentence(&self) -> String {
        match self {
            Reason::InterfaceAway { interface } => {
                format!("The network interface {interface} is not there.")
            }
            Reason::NoLink { interface } => format!(
                "The network interface {interface} has no link: the cable is out, or what is at \
                 its other end is off."
            ),
            Reason::CannotSend { event, general } => format!(
                "This computer cannot send its PTP messages: the system refuses them (UDP port \
                 {}).",
                ports(*event, *general)
            ),
            Reason::SyncsUnstamped { leader, .. } => format!(
                "The time messages (Sync) of the clock {leader} arrive, but the network card puts \
                 no stamp on them, so they are not used."
            ),
            Reason::StampsGone => "The network card's stamps do not come, and this clock may use \
                 no others. It cannot keep to the leader."
                .into(),
            Reason::OwnIdentityUsed { identity } => {
                format!("Another clock uses the identity of this one, {identity}.")
            }
            Reason::NotAllowed { leader } => format!(
                "The clock {leader} would lead, but it is not on your list of allowed clocks."
            ),
            Reason::SyncNoAnnounce { clock, seconds } => format!(
                "Time messages (Sync) arrive from {clock}, but in {seconds} s it has not said \
                 that it leads."
            ),
            Reason::AnnounceNoSync { leader } => format!(
                "The clock {leader} says that it leads, but its time messages (Sync) do not \
                 arrive. They come by another UDP port, 319, than what it says of itself, 320."
            ),
            Reason::SyncNoFollowUp { leader } => format!(
                "The time messages (Sync) of the clock {leader} arrive without the second one \
                 (Follow_Up) that says the time."
            ),
            Reason::HeardNotFollowed {
                clock,
                why: NotFollowed::TooManySteps,
            } => format!(
                "The clock {clock} leads and cannot be followed: it says that 255 clocks or more \
                 stand between it and the source of its time."
            ),
            Reason::HeardNotFollowed {
                clock,
                why: NotFollowed::RanksBelow,
            } => format!(
                "The clock {clock} leads. This computer does not follow it, as it ranks above it \
                 itself."
            ),
            Reason::HeardNotFollowed {
                clock,
                why: NotFollowed::NotKnown,
            } => format!(
                "The clock {clock} leads and sends time, and this computer does not follow it. \
                 Why is not known here."
            ),
            Reason::LeaderSilent { leader, seconds } => {
                format!("Nothing has arrived from the leader {leader} for {seconds} s.")
            }
            Reason::OtherDomain {
                clock,
                heard,
                domain,
                part: OurPart::Listens,
            } => format!(
                "The clock {clock} gives the time in domain {heard}. This computer listens in \
                 domain {domain}, and hears nobody there."
            ),
            Reason::OtherDomain {
                clock,
                heard,
                domain,
                ..
            } => format!(
                "The clock {clock} gives the time in domain {heard}, and this computer gives it \
                 in domain {domain}. Devices in the two domains do not run in step."
            ),
            Reason::OnlyVersion1 => "Only PTP version 1 is heard, which this clock cannot \
                 follow. Dante devices use it among themselves."
                .into(),
            Reason::OnlyEthernet => "PTP is heard straight over Ethernet. This clock can follow \
                 only PTP over IP."
                .into(),
            Reason::MayNotLead => "This computer was started to give the time, and does not: its \
                 interface is on Wi-Fi, or is not known to be wired."
                .into(),
            Reason::OnlyGptp => "gPTP (802.1AS, as used by AVB) is heard. This clock cannot \
                 follow it."
                .into(),
            Reason::AskedNoAnswer { address, seconds } => {
                format!("The clock at {address} does not answer. It was asked for {seconds} s.")
            }
            Reason::AskedRefused { address } => {
                format!("The clock at {address} refuses to serve this computer.")
            }
            Reason::AskedWithdrawn { address } => {
                format!("The clock at {address} stopped serving this computer.")
            }
            Reason::AskedWrongRate { address } => format!(
                "The clock at {address} offers a message rate that this clock's profile does not \
                 allow."
            ),
            Reason::NoLeader { domain, seconds } => {
                format!("No PTP clock was heard in domain {domain} for {seconds} s.")
            }
            Reason::DelayWayDiffersWeE2e => "The two sides measure the way differently: the \
                 leader uses peer to peer, this clock asks the leader."
                .into(),
            Reason::DelayWayMayDiffer { leader } => format!(
                "The clock {leader} does not answer when asked how long the way takes. It may \
                 measure that peer to peer, as another device here does."
            ),
            Reason::DelayWayDiffersWeP2p => "This clock measures the way peer to peer, and the \
                 device at the other end of the cable does not answer. Others here ask the leader \
                 instead (end to end)."
                .into(),
            Reason::WayTooLong {
                leader,
                ms: Some(ms),
            } => format!(
                "The way to {leader} takes {} ms. More than 10 ms is not used.",
                short(*ms)
            ),
            Reason::WayTooLong { leader, ms: None } => {
                format!("The way to {leader} takes more than 10 ms. That is not used.")
            }
            Reason::DelayUnanswered { leader } => {
                format!("The clock {leader} does not answer when asked how long the way takes.")
            }
            Reason::PeerUnanswered => "The device at the other end of this cable does not answer \
                 the peer to peer measurement."
                .into(),
            Reason::DelayOld { leader, seconds } if *seconds <= super::DELAY_KEPT_S => format!(
                "How long the way to the leader {leader} takes was last measured {seconds} s ago. \
                 That figure is still used, until it is {} s old.",
                super::DELAY_KEPT_S
            ),
            Reason::DelayOld { leader, seconds } => format!(
                "How long the way to the leader {leader} takes was last measured {seconds} s ago. \
                 More than {} s is too old to rely on.",
                super::DELAY_KEPT_S
            ),
            Reason::WayNotMeasuredSince { leader, seconds } => format!(
                "The leader's time, or the way to the leader {leader}, changed {seconds} s ago, \
                 and the way has not been measured since. The time given may be wrong."
            ),
            Reason::LeaderCopied { leader } => {
                format!("Somebody else sends in the name of the leader {leader}.")
            }
            Reason::StepHeld { by_ns } => format!(
                "The leader's time jumped by {}. This clock did not follow it and runs on alone.",
                span(*by_ns)
            ),
            Reason::LeaderMoves {
                off_ns: Some(off_ns),
            } => format!(
                "The time given may be {} off: the leader's clock is being moved, the way to it \
                 changed, or its messages are held up. What one direction always takes longer \
                 than the other shows in no message and is not in that figure.",
                span(*off_ns)
            ),
            Reason::LeaderMoves { off_ns: None } => "The time given may be off, by how much is \
                 not known: the leader's clock is being moved, the way to it changed, or its \
                 messages are held up."
                .into(),
            Reason::PathDelayChanged {
                leader,
                before_ns,
                now_ns,
                seconds,
                error_ns,
            } => format!(
                "Path delay to the leader {leader}: {} before, {} now, changed {seconds} s ago. \
                 Possible time error: up to {}, if only one direction changed.",
                span(*before_ns),
                span(*now_ns),
                span(*error_ns)
            ),
            Reason::Noisy { ms } => format!(
                "The time messages arrive very unevenly, by {} ms.",
                short(*ms)
            ),
            Reason::Adjusting => {
                "The time given is still being moved to the leader's, by at most 1 ms.".into()
            }
            Reason::Gathering { count } => {
                format!("Still measuring: {count} time messages so far.")
            }
            Reason::StillListening { seconds } => {
                format!("Listening for other PTP clocks: {seconds} s so far.")
            }
            Reason::NotKnownWhy {
                seconds,
                count,
                way,
            } => {
                let way = if *way {
                    "The way to the leader was measured."
                } else {
                    "The way to a leader was not measured."
                };
                format!(
                    "Not ready after {seconds} s, and why is not known here. Time messages \
                     measured: {count}. {way}"
                )
            }
            Reason::SharedClock => "Another program sets this computer's clock too.".into(),
            Reason::TimeScaleOwn => "The leader counts its own time, which has nothing to do with \
                 the time of day."
                .into(),
            Reason::TimeNotVouched => "The leader does not say that its time is true.".into(),
            Reason::Leader1970 { year } => {
                format!("The leader's clock stands in the year {year}. It was never set.")
            }
            Reason::Leader37 { seconds } => format!(
                "The leader's time is {seconds} s behind PTP time. It seems to send UTC, where \
                 PTP counts without leap seconds."
            ),
            Reason::Leader36 { seconds } => format!(
                "The leader's time is {seconds} s behind PTP time, one second less than the usual \
                 37 s. Why is not known; an old leap-second table is possible."
            ),
            Reason::StepRefused { by_ns } => format!(
                "The leader's time is {} away from the computer's clock. It was not taken over.",
                span(*by_ns)
            ),
            Reason::UtcOffsetWrong { said, here } => format!(
                "The leader says that PTP time is {said} s ahead of UTC. Here {here} s are known."
            ),
            Reason::UtcOffsetNotKnown => {
                "How many leap seconds there are is not known on this computer.".into()
            }
            Reason::AccuracyNotSaid => "The leader does not say how far off its time may be. So \
                 how right this computer's clock is, is not known."
                .into(),
            Reason::TimeSettling => "This computer's clock is still being set.".into(),
            Reason::TimeNotSettled {
                seconds,
                off_ns: Some(off_ns),
            } => format!(
                "This computer's clock is still not held close enough to the leader after \
                 {seconds} s. At the last look it was {} off. Why is not known here.",
                span(*off_ns)
            ),
            Reason::TimeNotSettled { seconds, .. } => format!(
                "This computer's clock is still not set after {seconds} s. Why is not known here."
            ),
            Reason::DateNotChecked { by_ns } => {
                let by = span(*by_ns);
                match super::behind_by_the_leap_seconds(*by_ns) {
                    Some(_) => format!(
                        "The leader's date was not checked: this computer did not know the time \
                         itself. The leader was {by} behind this computer's clock, just what a \
                         leader is that sends UTC by mistake."
                    ),
                    None => format!(
                        "The leader's date was not checked: this computer did not know the time \
                         itself. Its clock was {by} off the leader's time, and was set by that."
                    ),
                }
            }
            Reason::LeaderOff { by_ns } => format!(
                "The leader and this computer differ by {}. Which one is right is not known.",
                span(*by_ns)
            ),
            Reason::TwoLeaders {
                clocks,
                domain,
                followed,
            } => {
                let names: Vec<String> = clocks.iter().map(|clock| clock.to_string()).collect();
                let (count, names) = (names.len(), names.join(", "));
                match followed {
                    Some(leader) => format!(
                        "{count} clocks say that they lead in domain {domain}: {names}. This \
                         clock follows {leader}."
                    ),
                    None => format!(
                        "{count} clocks say that they lead in domain {domain}: {names}. This \
                         computer is one of them."
                    ),
                }
            }
            Reason::LeadsAlone => "No other PTP clock was heard.".into(),
            Reason::EthernetNotLooked => "Whether there is PTP straight over Ethernet or gPTP is \
                 not known: this program may not look."
                .into(),
            Reason::AnotherProgram => {
                "Another PTP program, or another Anyway, runs on this computer.".into()
            }
            Reason::StampsSoft => "The network card does not stamp what this clock needs. Times \
                 are stamped by the system, which is less exact."
                .into(),
            Reason::TimeNotCompared => "Whether the leader's time of day is right was not \
                 checked: this computer's own clock is not known to be right."
                .into(),
            Reason::LeaderHere => "The leader is another program on this computer. The network \
                 card does not stamp its messages, so the card's clock does not follow it."
                .into(),
            Reason::CardSettling => {
                "The network card's clock is still being set to the leader's time.".into()
            }
            Reason::CardApart {
                seconds,
                disagree: true,
                ..
            } => format!(
                "The network card's clock has not followed the leader for {seconds} s: the time \
                 messages that come do not agree on the time."
            ),
            Reason::CardApart {
                seconds,
                off_ns: Some(off_ns),
                ..
            } => format!(
                "The network card's clock has not followed the leader for {seconds} s. It was \
                 last {} off. Why is not known here.",
                span(*off_ns)
            ),
            Reason::CardApart { seconds, .. } => format!(
                "The network card's clock has not followed the leader for {seconds} s: no time \
                 message came with the card's stamp."
            ),
            Reason::CardRefuses => "The network card refuses to have its clock set.".into(),
        }
    }

    /// What to do next.
    pub fn next_step(&self) -> String {
        match self {
            Reason::InterfaceAway { .. } => "Plug in the cable or switch the interface on. The \
                 clock goes on by itself."
                .into(),
            Reason::NoLink { .. } => "Plug the cable in, or switch on what is at its other end. \
                 The clock goes on by itself."
                .into(),
            Reason::CannotSend { .. } => "Let UDP ports 319 and 320 out at the firewall of this \
                 computer. If they are open, look at its network settings: it needs a way to \
                 224.0.1.129, or to the clock given by address."
                .into(),
            Reason::SyncsUnstamped {
                permitted: false, ..
            } => "Give this program the right to set the card: anyway doctor names the command. \
                 Or start this clock with --ptp-hardware-timestamps auto."
                .into(),
            Reason::SyncsUnstamped { .. } => "Wait some seconds: the card is set otherwise by \
                 itself, if it can be. If it stays so, start this clock with \
                 --ptp-hardware-timestamps auto, or let that device send PTP 2.0."
                .into(),
            Reason::StampsGone => "Wait: the card is set again by itself. If it stays so, start \
                 this clock with --ptp-hardware-timestamps auto."
                .into(),
            Reason::OwnIdentityUsed { .. } => {
                "Give one of the two its own identity: --clock-id sets this one's.".into()
            }
            Reason::NotAllowed { leader } => format!(
                "If it is the right one, add it to the list (for ptp sys: \
                 --ptp-allowed-grandmaster {leader})."
            ),
            Reason::SyncNoAnnounce { .. } => "If it stays so, let UDP port 320 in at the firewall \
                 of this computer. If it is open, look at that device and at the switch."
                .into(),
            Reason::AnnounceNoSync { .. } => "Let UDP port 319 in at the firewall of this \
                 computer. If it is open, look whether that device has an error, and whether the \
                 switch between has a PTP function of its own: switch that off."
                .into(),
            Reason::SyncNoFollowUp { .. } => "Let UDP port 320 in at the firewall of this \
                 computer. If it is open, the fault is in that device: start it again, or let \
                 another one lead."
                .into(),
            Reason::HeardNotFollowed {
                why: NotFollowed::TooManySteps,
                ..
            } => "Look at that device and at the clock it follows: clocks that follow each other \
                 in a circle count up like this."
                .into(),
            Reason::HeardNotFollowed {
                why: NotFollowed::RanksBelow,
                ..
            } => "To follow it, start this clock with --no-serve.".into(),
            Reason::HeardNotFollowed { .. } => {
                format!("Run {DOCTOR}: it says what that clock sends.")
            }
            Reason::LeaderSilent { .. } => "Wait: if it stays away, another clock takes over. \
                 Look at that device and its cable."
                .into(),
            Reason::OtherDomain {
                heard,
                part: OurPart::LeadsAsAsked,
                ..
            } => format!(
                "Nothing, if the two are meant to be apart. If not, start this clock with \
                 --domain {heard}. Leave the devices as they are."
            ),
            Reason::OtherDomain {
                heard,
                part: OurPart::LeadsUnasked,
                ..
            } => format!(
                "Start this clock again with --domain {heard}, and leave the devices as they \
                 are. Only if this computer is meant to give the time to others in its own \
                 domain, start it with --grandmaster instead."
            ),
            Reason::OtherDomain { heard, .. } => format!(
                "Start this clock again with --domain {heard}, and leave the devices as they are: \
                 changing those stops what runs now."
            ),
            Reason::OnlyVersion1 => "Switch on AES67 mode in one Dante device. It then sends \
                 version 2 as well."
                .into(),
            Reason::OnlyEthernet => {
                "Set the devices to UDP over IPv4, or use another program here.".into()
            }
            Reason::MayNotLead => {
                "Choose a wired interface with --interface, or let a device give \
                 the time."
                    .into()
            }
            Reason::OnlyGptp => "Set a device to ordinary PTP over UDP if it can do that, or use \
                 another program here."
                .into(),
            Reason::AskedNoAnswer { .. } => {
                "Check the address, and that UDP port 320 is open both ways.".into()
            }
            Reason::AskedRefused { .. } => {
                "Allow this computer there, or raise its number of clients.".into()
            }
            Reason::AskedWithdrawn { .. } => {
                "It is asked again. If it stays so, look at that clock.".into()
            }
            Reason::AskedWrongRate { .. } => "Set its rates to the AES67 profile.".into(),
            Reason::NoLeader { .. } if cfg!(windows) => format!(
                "{}. If it has a rule: switch PTP on at a device (on Dante devices: AES67 mode), \
                 and check that this interface is in the audio network.",
                crate::net::windows_firewall_first()
            ),
            Reason::NoLeader { .. } => "Switch PTP on at a device (on Dante devices: AES67 mode). \
                 Check that this interface is in the audio network and that the firewall lets in \
                 UDP ports 319 and 320: sudo anyway doctor."
                .into(),
            Reason::DelayWayDiffersWeE2e => "Start this clock with --ptp-delay-mechanism p2p, or \
                 set the device to end to end (E2E)."
                .into(),
            Reason::DelayWayMayDiffer { .. } => "Look in the leader's settings for \"peer to \
                 peer\" or \"P2P\". Only if that is on, start this clock with \
                 --ptp-delay-mechanism p2p. If not, a firewall or a switch may hold back what this \
                 computer sends to UDP port 319."
                .into(),
            Reason::DelayWayDiffersWeP2p => "If your devices are set to end to end (E2E), start \
                 this clock with --ptp-delay-mechanism e2e."
                .into(),
            Reason::WayTooLong { .. } => "Use a leader that is closer. Over Wi-Fi or a VPN, PTP \
                 does not work well enough."
                .into(),
            Reason::DelayUnanswered { .. } => "Let this computer send to UDP port 319: a firewall \
                 or a switch may hold that back. If it is open, the device may measure the way in \
                 the other manner: look for \"peer to peer\" or \"P2P\" in its settings."
                .into(),
            Reason::PeerUnanswered => "Every switch on the way must support PTP peer to peer. If \
                 yours does not, use --ptp-delay-mechanism e2e."
                .into(),
            Reason::DelayOld { seconds, .. } if *seconds <= super::DELAY_KEPT_S => "Nothing at \
                 once: the clock runs on, and is right as long as the way stays as it was. Do not \
                 start it again, it would not lock. If this stays, look whether that device still \
                 runs well, and at the firewall (UDP port 319)."
                .into(),
            Reason::DelayOld { .. } => "Look at that device, and let this computer send to UDP \
                 port 319. Do not start this clock again: it would not lock. It is ready again by \
                 itself once the way is measured."
                .into(),
            Reason::WayNotMeasuredSince { .. } => "Look at that device, and let this computer \
                 send to UDP port 319. The clock is ready again by itself once the way is \
                 measured."
                .into(),
            Reason::LeaderCopied { .. } => "Find the second device with this identity: anyway \
                 doctor names the addresses. Until then the time may be wrong."
                .into(),
            Reason::StepHeld { .. } => "If the new time is right, start this clock again. If not, \
                 look at the leader."
                .into(),
            Reason::LeaderMoves { .. } => {
                "Wait. If it stays, look at the leader's time source, and at what loads the \
                 network."
                    .into()
            }
            Reason::PathDelayChanged { .. } => "Source: PTP mean path delay, which does not show \
                 the direction. Check the route, switches and load between here and the leader. \
                 Clears after 128 s at the old delay, with another leader, or on restart."
                .into(),
            Reason::Noisy { .. } => "Use a cable instead of Wi-Fi. Look for a busy switch.".into(),
            Reason::Adjusting => "Wait. It takes up to 10 s.".into(),
            Reason::Gathering { .. } => "Wait. It usually takes 2 to 10 s.".into(),
            Reason::StillListening { .. } => "Wait. It takes 6 s or a little more.".into(),
            Reason::NotKnownWhy { .. } => format!(
                "Run {DOCTOR} and look at what it says of ptp. If it finds nothing, start this \
                 clock again."
            ),
            Reason::SharedClock => "Stop one of them.".into(),
            Reason::TimeScaleOwn => "For audio do nothing. Let NTP keep the time of day.".into(),
            Reason::TimeNotVouched => {
                "For audio do nothing. Let NTP keep the time of day. Only if you know that the \
                 leader is right, start ptp sys with --untraceable."
                    .into()
            }
            Reason::Leader1970 { .. } => "For audio do nothing: all devices follow the same \
                 clock. Only if you need the time of day from it, give the leader a time source \
                 (GNSS or NTP)."
                .into(),
            Reason::Leader37 { .. } => "For audio do nothing: all devices follow the same clock. \
                 Only if you need the time of day from it, set the leader to send PTP's own time \
                 (TAI) and not UTC."
                .into(),
            Reason::Leader36 { .. } => "For audio do nothing: all devices follow the same clock. \
                 Only if you need the time of day from it, update the leader and check its UTC \
                 offset: it should be 37 s."
                .into(),
            Reason::StepRefused { .. } => "If the leader is right, start this program again. If \
                 not, look at the leader."
                .into(),
            Reason::UtcOffsetWrong { .. } => "For audio do nothing. Only if you need the time of \
                 day from it, correct the UTC offset at the leader."
                .into(),
            Reason::UtcOffsetNotKnown => {
                "Install the leap-second file (package tzdata), or give --utc-offset 37.".into()
            }
            Reason::AccuracyNotSaid => "Look at the leader's settings for its accuracy.".into(),
            Reason::TimeSettling => "Wait. It can take some minutes.".into(),
            Reason::TimeNotSettled { .. } => "Look at the lines of ptp sys itself: state and \
                 offset_ns. If the offset goes up and down, the network or this computer is too \
                 busy, or the card does not stamp. If it only grows, start ptp sys again."
                .into(),
            Reason::DateNotChecked { by_ns } => match super::behind_by_the_leap_seconds(*by_ns) {
                Some(_) => "Compare this computer's clock with a watch. If it is wrong by \
                                that, set the leader to send PTP's own time (TAI) and not UTC. If \
                                it is right, start ptp sys again."
                    .into(),
                None => "Compare this computer's clock with a watch once.".into(),
            },
            Reason::LeaderOff { .. } => {
                "For audio do nothing. For the time of day, compare both with a third clock.".into()
            }
            Reason::TwoLeaders { .. } => "They do not hear each other. Look for a firewall, a \
                 VLAN or a switch between them. Until then devices may follow different clocks."
                .into(),
            Reason::LeadsAlone => format!(
                "This is right if this computer is meant to give the time. If a device should \
                 give it, look at its domain and at the firewall: {DOCTOR}."
            ),
            Reason::EthernetNotLooked => format!("To look, run {DOCTOR}."),
            Reason::AnotherProgram => {
                "Nothing, if it is in another PTP domain or only follows. Two that may both lead \
                 in one domain do not always hear each other: start one of them so that it only \
                 follows (here: --no-serve)."
                    .into()
            }
            Reason::StampsSoft => "Nothing at once. If it happens again, run anyway doctor.".into(),
            Reason::TimeNotCompared => {
                "Nothing for audio. For the time of day, compare with NTP.".into()
            }
            Reason::LeaderHere => "Let a device in the network lead (on Dante devices: AES67 \
                 mode), or start that program so that it only follows, with --no-serve."
                .into(),
            Reason::CardSettling => "Wait. It usually takes a few seconds.".into(),
            Reason::CardApart { disagree: true, .. } => "Look whether another device sends in the \
                 leader's name: anyway doctor names the addresses. If none does, look whether the \
                 network is very busy."
                .into(),
            Reason::CardApart { .. } => "Look whether another program sets the card's clock, for \
                 example ptp4l or phc2sys, and whether the network is very busy. If neither is \
                 so, start this clock again."
                .into(),
            Reason::CardRefuses => "Look whether the system uses the card's clock for something \
                 else, for example virtual clocks. This program needs the right to write to the \
                 card's file in /dev."
                .into(),
        }
    }

    /// The values its sentences name, by their fixed names.
    pub fn fields(&self) -> Vec<(&'static str, Field)> {
        let number = |value: f64| Field::Number(Some(value));
        let text = |value: &dyn std::fmt::Display| Field::Text(value.to_string());
        let seconds = |ns: i64| number(ns as f64 / 1e9);
        match self {
            Reason::InterfaceAway { interface } | Reason::NoLink { interface } => {
                vec![("interface", text(interface))]
            }
            Reason::CannotSend { event, general } => {
                vec![("ports", text(&ports(*event, *general)))]
            }
            Reason::OwnIdentityUsed { identity } => vec![("identity", text(identity))],
            Reason::NotAllowed { leader }
            | Reason::AnnounceNoSync { leader }
            | Reason::SyncsUnstamped { leader, .. }
            | Reason::SyncNoFollowUp { leader }
            | Reason::LeaderCopied { leader } => vec![("leader", text(leader))],
            Reason::LeaderSilent { leader, seconds } => vec![
                ("leader", text(leader)),
                ("seconds", number((*seconds).into())),
            ],
            Reason::SyncNoAnnounce { clock, seconds } => vec![
                ("clock", text(clock)),
                ("seconds", number((*seconds).into())),
            ],
            Reason::HeardNotFollowed { clock, .. } => vec![("clock", text(clock))],
            Reason::OtherDomain {
                clock,
                heard,
                domain,
                ..
            } => vec![
                ("clock", text(clock)),
                ("heard", number((*heard).into())),
                ("domain", number((*domain).into())),
            ],
            Reason::AskedNoAnswer { address, seconds } => vec![
                ("address", text(address)),
                ("seconds", number((*seconds).into())),
            ],
            Reason::AskedRefused { address }
            | Reason::AskedWithdrawn { address }
            | Reason::AskedWrongRate { address } => vec![("address", text(address))],
            Reason::NoLeader { domain, seconds } => vec![
                ("domain", number((*domain).into())),
                ("seconds", number((*seconds).into())),
            ],
            Reason::WayTooLong { leader, ms } => {
                vec![("leader", text(leader)), ("ms", Field::Number(*ms))]
            }
            Reason::DelayUnanswered { leader } | Reason::DelayWayMayDiffer { leader } => {
                vec![("leader", text(leader))]
            }
            Reason::DelayOld { leader, seconds }
            | Reason::WayNotMeasuredSince { leader, seconds } => vec![
                ("leader", text(leader)),
                ("seconds", number((*seconds).into())),
            ],
            Reason::StepHeld { by_ns }
            | Reason::StepRefused { by_ns }
            | Reason::DateNotChecked { by_ns }
            | Reason::LeaderOff { by_ns } => vec![("seconds", seconds(*by_ns))],
            Reason::LeaderMoves { off_ns } => {
                vec![("us", Field::Number(off_ns.map(|ns| ns as f64 / 1e3)))]
            }
            Reason::PathDelayChanged {
                leader,
                before_ns,
                now_ns,
                seconds,
                error_ns,
            } => vec![
                ("leader", text(leader)),
                ("before_us", number(*before_ns as f64 / 1e3)),
                ("now_us", number(*now_ns as f64 / 1e3)),
                ("seconds", number((*seconds).into())),
                ("error_us", number(*error_ns as f64 / 1e3)),
            ],
            Reason::Noisy { ms } => vec![("ms", number(*ms))],
            Reason::Gathering { count } => vec![("count", number(*count as f64))],
            Reason::StillListening { seconds } => vec![("seconds", number((*seconds).into()))],
            Reason::TimeNotSettled { seconds, off_ns } => vec![
                ("seconds", number((*seconds).into())),
                ("us", Field::Number(off_ns.map(|ns| ns as f64 / 1e3))),
            ],
            Reason::CardApart {
                seconds, off_ns, ..
            } => vec![
                ("seconds", number((*seconds).into())),
                ("us", Field::Number(off_ns.map(|ns| ns as f64 / 1e3))),
            ],
            Reason::NotKnownWhy { seconds, count, .. } => vec![
                ("seconds", number((*seconds).into())),
                ("count", number(*count as f64)),
            ],
            Reason::Leader1970 { year } => vec![("year", number(*year as f64))],
            Reason::Leader37 { seconds } | Reason::Leader36 { seconds } => {
                vec![("seconds", number(*seconds as f64))]
            }
            Reason::UtcOffsetWrong { said, here } => vec![
                ("said", number((*said).into())),
                ("here", number((*here).into())),
            ],
            Reason::TwoLeaders {
                clocks,
                domain,
                followed,
            } => {
                let clocks = clocks.iter().map(|clock| clock.to_string()).collect();
                let mut all = vec![
                    ("clocks", Field::List(clocks)),
                    ("domain", number((*domain).into())),
                ];
                all.extend(followed.map(|leader| ("leader", text(&leader))));
                all
            }
            _ => Vec::new(),
        }
    }

    /// One of each reason, for the tests of this library and its hosts.
    #[doc(hidden)]
    pub fn one_of_each() -> Vec<Reason> {
        let clock = ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, 1]);
        let other = ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, 2]);
        let address = IpAddr::from([192, 0, 2, 7]);
        let leader = clock.to_string();
        vec![
            Reason::InterfaceAway {
                interface: "eth0 (192.0.2.10)".into(),
            },
            Reason::NoLink {
                interface: "eth0 (192.0.2.10)".into(),
            },
            Reason::CannotSend {
                event: true,
                general: true,
            },
            Reason::CannotSend {
                event: true,
                general: false,
            },
            Reason::SyncsUnstamped {
                leader: clock,
                permitted: true,
            },
            Reason::SyncsUnstamped {
                leader: clock,
                permitted: false,
            },
            Reason::StampsGone,
            Reason::OwnIdentityUsed { identity: clock },
            Reason::NotAllowed { leader: clock },
            Reason::SyncNoAnnounce { clock, seconds: 7 },
            Reason::AnnounceNoSync { leader: clock },
            Reason::LeaderSilent {
                leader: clock,
                seconds: 3,
            },
            Reason::SyncNoFollowUp { leader: clock },
            Reason::HeardNotFollowed {
                clock,
                why: NotFollowed::TooManySteps,
            },
            Reason::HeardNotFollowed {
                clock,
                why: NotFollowed::RanksBelow,
            },
            Reason::HeardNotFollowed {
                clock,
                why: NotFollowed::NotKnown,
            },
            Reason::OtherDomain {
                clock,
                heard: 1,
                domain: 0,
                part: OurPart::Listens,
            },
            Reason::OtherDomain {
                clock,
                heard: 1,
                domain: 0,
                part: OurPart::LeadsUnasked,
            },
            Reason::OtherDomain {
                clock,
                heard: 1,
                domain: 0,
                part: OurPart::LeadsAsAsked,
            },
            Reason::OnlyVersion1,
            Reason::OnlyEthernet,
            Reason::OnlyGptp,
            Reason::MayNotLead,
            Reason::AskedNoAnswer {
                address,
                seconds: 9,
            },
            Reason::AskedRefused { address },
            Reason::AskedWithdrawn { address },
            Reason::AskedWrongRate { address },
            Reason::NoLeader {
                domain: 0,
                seconds: 9,
            },
            Reason::DelayWayDiffersWeE2e,
            Reason::DelayWayMayDiffer {
                leader: leader.clone(),
            },
            Reason::DelayWayDiffersWeP2p,
            Reason::WayTooLong {
                leader: leader.clone(),
                ms: Some(12.3),
            },
            Reason::WayTooLong {
                leader: leader.clone(),
                ms: None,
            },
            Reason::DelayUnanswered {
                leader: leader.clone(),
            },
            Reason::PeerUnanswered,
            Reason::DelayOld {
                leader: leader.clone(),
                seconds: 40,
            },
            Reason::DelayOld {
                leader: leader.clone(),
                seconds: 140,
            },
            Reason::WayNotMeasuredSince { leader, seconds: 9 },
            Reason::LeaderCopied { leader: clock },
            Reason::StepHeld {
                by_ns: 5_000_000_000,
            },
            Reason::LeaderMoves {
                off_ns: Some(120_000),
            },
            Reason::LeaderMoves { off_ns: None },
            Reason::PathDelayChanged {
                leader: clock,
                before_ns: 21_000,
                now_ns: 9_521_000,
                seconds: 130,
                error_ns: 9_500_000,
            },
            Reason::Noisy { ms: 4.2 },
            Reason::Adjusting,
            Reason::Gathering { count: 3 },
            Reason::StillListening { seconds: 2 },
            Reason::NotKnownWhy {
                seconds: 20,
                count: 160,
                way: true,
            },
            Reason::NotKnownWhy {
                seconds: 20,
                count: 0,
                way: false,
            },
            Reason::SharedClock,
            Reason::TimeScaleOwn,
            Reason::TimeNotVouched,
            Reason::Leader1970 { year: 1970 },
            Reason::Leader37 { seconds: 37 },
            Reason::Leader36 { seconds: 36 },
            Reason::StepRefused {
                by_ns: 5_000_000_000,
            },
            Reason::UtcOffsetWrong { said: 36, here: 37 },
            Reason::UtcOffsetNotKnown,
            Reason::AccuracyNotSaid,
            Reason::TimeSettling,
            Reason::TimeNotSettled {
                seconds: 400,
                off_ns: Some(-9_000),
            },
            Reason::TimeNotSettled {
                seconds: 400,
                off_ns: None,
            },
            Reason::DateNotChecked {
                by_ns: -5_000_000_000,
            },
            Reason::DateNotChecked {
                by_ns: -37_100_000_000,
            },
            Reason::LeaderOff {
                by_ns: -5_000_000_000,
            },
            Reason::TwoLeaders {
                clocks: vec![clock, other],
                domain: 0,
                followed: Some(clock),
            },
            Reason::TwoLeaders {
                clocks: vec![clock, other],
                domain: 0,
                followed: None,
            },
            Reason::LeadsAlone,
            Reason::EthernetNotLooked,
            Reason::AnotherProgram,
            Reason::StampsSoft,
            Reason::TimeNotCompared,
            Reason::LeaderHere,
            Reason::CardSettling,
            Reason::CardApart {
                seconds: 20,
                off_ns: Some(-40_000),
                disagree: false,
            },
            Reason::CardApart {
                seconds: 20,
                off_ns: None,
                disagree: false,
            },
            Reason::CardApart {
                seconds: 20,
                off_ns: None,
                disagree: true,
            },
            Reason::CardRefuses,
        ]
    }
}
