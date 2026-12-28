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

/// Why a clock is not ready, or what to know though it is. More reasons will
/// come; each keeps its [`Reason::code`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
#[allow(missing_docs)] // Each variant's sentence says what it is.
pub enum Reason {
    InterfaceAway {
        interface: String,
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
    OtherDomain {
        heard: u8,
        domain: u8,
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
    LeaderCopied {
        leader: ClockIdentity,
    },
    StepHeld {
        by_ns: i64,
    },
    LeaderMoves {
        off_ns: Option<i64>,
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

impl Reason {
    /// Its fixed code: what programs, metrics and alerts go by. It never
    /// changes.
    pub fn code(&self) -> &'static str {
        match self {
            Reason::InterfaceAway { .. } => "interface_away",
            Reason::StampsGone => "stamps_gone",
            Reason::OwnIdentityUsed { .. } => "own_identity_used",
            Reason::NotAllowed { .. } => "not_allowed",
            Reason::SyncNoAnnounce { .. } => "sync_no_announce",
            Reason::AnnounceNoSync { .. } => "announce_no_sync",
            Reason::LeaderSilent { .. } => "leader_silent",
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
            Reason::DelayWayDiffersWeP2p => "delay_way_differs_we_p2p",
            Reason::WayTooLong { .. } => "way_too_long",
            Reason::DelayUnanswered { .. } => "delay_unanswered",
            Reason::PeerUnanswered => "peer_unanswered",
            Reason::DelayOld { .. } => "delay_old",
            Reason::LeaderCopied { .. } => "leader_copied",
            Reason::StepHeld { .. } => "step_held",
            Reason::LeaderMoves { .. } => "leader_moves",
            Reason::Noisy { .. } => "noisy",
            Reason::Adjusting => "adjusting",
            Reason::Gathering { .. } => "gathering",
            Reason::StillListening { .. } => "still_listening",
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
            Reason::LeaderOff { .. } => "leader_off",
            Reason::TwoLeaders { .. } => "two_leaders",
            Reason::LeadsAlone => "leads_alone",
            Reason::EthernetNotLooked => "ethernet_not_looked",
            Reason::AnotherProgram => "another_program",
            Reason::StampsSoft => "stamps_soft",
            Reason::TimeNotCompared => "time_not_compared",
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
            | Reason::TimeNotCompared => (Note, Note),
            Reason::Leader1970 { .. }
            | Reason::Leader37 { .. }
            | Reason::Leader36 { .. }
            | Reason::UtcOffsetWrong { .. } => (Note, Stops),
            Reason::SharedClock
            | Reason::TimeScaleOwn
            | Reason::TimeNotVouched
            | Reason::StepRefused { .. }
            | Reason::UtcOffsetNotKnown
            | Reason::AccuracyNotSaid
            | Reason::TimeSettling => (Silent, Stops),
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
            Reason::StampsGone => "The network card stopped stamping, and this clock may use only \
                 the card's stamps. It takes no time from the leader."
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
                 arrive."
            ),
            Reason::LeaderSilent { leader, seconds } => {
                format!("Nothing has arrived from the leader {leader} for {seconds} s.")
            }
            Reason::OtherDomain { heard, domain } => format!(
                "PTP clocks are heard in domain {heard}, and this clock listens in domain \
                 {domain}."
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
                 network uses peer to peer, this clock asks the leader."
                .into(),
            Reason::DelayWayDiffersWeP2p => "The two sides measure the way differently: this \
                 clock uses peer to peer, the network asks the leader."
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
            Reason::DelayOld { leader, seconds } => format!(
                "The clock {leader} no longer answers when asked how long the way takes. The last \
                 answer is {seconds} s old and still used."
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
                "The time given is off by about {}, and more is possible: the leader's clock is \
                 being moved, or the way to it changed.",
                span(*off_ns)
            ),
            Reason::LeaderMoves { off_ns: None } => "The time given is off, by how much is not \
                 known: the leader's clock is being moved, or the way to it changed."
                .into(),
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
            Reason::SharedClock => "Another program sets this computer's clock too.".into(),
            Reason::TimeScaleOwn => "The leader counts its own time, which has nothing to do with \
                 the time of day. For audio that does not matter."
                .into(),
            Reason::TimeNotVouched => "The leader does not say that its time is true. For audio \
                 that does not matter."
                .into(),
            Reason::Leader1970 { year } => format!(
                "The leader's clock stands in the year {year}. It was never set. For audio that \
                 does not matter."
            ),
            Reason::Leader37 { seconds } => format!(
                "The leader's time is {seconds} s behind PTP time. It seems to send UTC, where \
                 PTP counts without leap seconds. For audio that does not matter."
            ),
            Reason::Leader36 { seconds } => format!(
                "The leader's time is {seconds} s behind PTP time, one second less than the usual \
                 37 s. Why is not known; an old leap-second table is possible. For audio that \
                 does not matter."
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
            Reason::AnotherProgram => "Another PTP program runs on this computer.".into(),
            Reason::StampsSoft => "The network card stopped stamping. Times are now stamped by \
                 the system, which is less exact."
                .into(),
            Reason::TimeNotCompared => "Whether the leader's time of day is right was not \
                 checked: this computer's own clock is not known to be right."
                .into(),
        }
    }

    /// What to do next.
    pub fn next_step(&self) -> String {
        match self {
            Reason::InterfaceAway { .. } => "Plug in the cable or switch the interface on. The \
                 clock goes on by itself."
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
                 computer. If it is open, look at that device and at the switch."
                .into(),
            Reason::LeaderSilent { .. } => "Wait: if it stays away, another clock takes over. \
                 Look at that device and its cable."
                .into(),
            Reason::OtherDomain { heard, domain } => {
                format!("Start it with --domain {heard}, or set the devices to domain {domain}.")
            }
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
            Reason::NoLeader { .. } => "Switch PTP on at a device (on Dante devices: AES67 mode). \
                 Check that this interface is in the audio network and that the firewall lets in \
                 UDP ports 319 and 320: sudo anyway doctor."
                .into(),
            Reason::DelayWayDiffersWeE2e => "Start this clock with --ptp-delay-mechanism p2p, or \
                 set the device to end to end (E2E)."
                .into(),
            Reason::DelayWayDiffersWeP2p => "Start this clock with --ptp-delay-mechanism e2e, or \
                 set the device to peer to peer (P2P)."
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
            Reason::DelayOld { .. } => "Look at the network between here and that device. If the \
                 way changed, the time is off by the change."
                .into(),
            Reason::LeaderCopied { .. } => "Find the second device with this identity: anyway \
                 doctor names the addresses. Until then the time may be wrong."
                .into(),
            Reason::StepHeld { .. } => "If the new time is right, start this clock again. If not, \
                 look at the leader."
                .into(),
            Reason::LeaderMoves { .. } => {
                "Wait. If it stays, look at the leader's time source.".into()
            }
            Reason::Noisy { .. } => "Use a cable instead of Wi-Fi. Look for a busy switch.".into(),
            Reason::Adjusting => "Wait. It takes up to 10 s.".into(),
            Reason::Gathering { .. } => "Wait. It usually takes 2 to 10 s.".into(),
            Reason::StillListening { .. } => "Wait. It takes 6 s or a little more.".into(),
            Reason::SharedClock => "Stop one of them.".into(),
            Reason::TimeScaleOwn => "Let NTP keep the time of day.".into(),
            Reason::TimeNotVouched => "Let NTP keep the time of day. Only if you know that the \
                 leader is right, start ptp sys with --untraceable."
                .into(),
            Reason::Leader1970 { .. } => "Give the leader a time source (GNSS or NTP), or let NTP \
                 keep the time of day here."
                .into(),
            Reason::Leader37 { .. } => {
                "Correct the time scale at the leader (TAI, not UTC).".into()
            }
            Reason::Leader36 { .. } => {
                "Update the leader and check its UTC offset. It should be 37 s.".into()
            }
            Reason::StepRefused { .. } => "If the leader is right, start this program again. If \
                 not, look at the leader."
                .into(),
            Reason::UtcOffsetWrong { .. } => "Correct the UTC offset at the leader.".into(),
            Reason::UtcOffsetNotKnown => {
                "Install the leap-second file (package tzdata), or give --utc-offset 37.".into()
            }
            Reason::AccuracyNotSaid => "Look at the leader's settings for its accuracy.".into(),
            Reason::TimeSettling => "Wait. It usually takes less than a minute.".into(),
            Reason::LeaderOff { .. } => "Compare both with a third clock.".into(),
            Reason::TwoLeaders { .. } => "They do not hear each other. Look for a firewall, a \
                 VLAN or a switch between them. Until then devices may follow different clocks."
                .into(),
            Reason::LeadsAlone => "This is right if this computer is meant to give the time. If a \
                 device should give it, look at its domain and at the firewall: sudo anyway \
                 doctor."
                .into(),
            Reason::EthernetNotLooked => "To look, run sudo anyway doctor.".into(),
            Reason::AnotherProgram => {
                "Let only one of them take part. Stop the other one, for example ptp4l.".into()
            }
            Reason::StampsSoft => "Nothing at once. If it happens again, run anyway doctor.".into(),
            Reason::TimeNotCompared => {
                "Nothing for audio. For the time of day, compare with NTP.".into()
            }
        }
    }

    /// The values its sentences name, by their fixed names.
    pub fn fields(&self) -> Vec<(&'static str, Field)> {
        let number = |value: f64| Field::Number(Some(value));
        let text = |value: &dyn std::fmt::Display| Field::Text(value.to_string());
        let seconds = |ns: i64| number(ns as f64 / 1e9);
        match self {
            Reason::InterfaceAway { interface } => vec![("interface", text(interface))],
            Reason::OwnIdentityUsed { identity } => vec![("identity", text(identity))],
            Reason::NotAllowed { leader }
            | Reason::AnnounceNoSync { leader }
            | Reason::LeaderCopied { leader } => vec![("leader", text(leader))],
            Reason::LeaderSilent { leader, seconds } => vec![
                ("leader", text(leader)),
                ("seconds", number((*seconds).into())),
            ],
            Reason::SyncNoAnnounce { clock, seconds } => vec![
                ("clock", text(clock)),
                ("seconds", number((*seconds).into())),
            ],
            Reason::OtherDomain { heard, domain } => vec![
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
            Reason::DelayUnanswered { leader } => vec![("leader", text(leader))],
            Reason::DelayOld { leader, seconds } => vec![
                ("leader", text(leader)),
                ("seconds", number((*seconds).into())),
            ],
            Reason::StepHeld { by_ns }
            | Reason::StepRefused { by_ns }
            | Reason::LeaderOff { by_ns } => vec![("seconds", seconds(*by_ns))],
            Reason::LeaderMoves { off_ns } => {
                vec![("us", Field::Number(off_ns.map(|ns| ns as f64 / 1e3)))]
            }
            Reason::Noisy { ms } => vec![("ms", number(*ms))],
            Reason::Gathering { count } => vec![("count", number(*count as f64))],
            Reason::StillListening { seconds } => vec![("seconds", number((*seconds).into()))],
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
            Reason::StampsGone,
            Reason::OwnIdentityUsed { identity: clock },
            Reason::NotAllowed { leader: clock },
            Reason::SyncNoAnnounce { clock, seconds: 7 },
            Reason::AnnounceNoSync { leader: clock },
            Reason::LeaderSilent {
                leader: clock,
                seconds: 3,
            },
            Reason::OtherDomain {
                heard: 1,
                domain: 0,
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
                leader,
                seconds: 40,
            },
            Reason::LeaderCopied { leader: clock },
            Reason::StepHeld {
                by_ns: 5_000_000_000,
            },
            Reason::LeaderMoves {
                off_ns: Some(120_000),
            },
            Reason::LeaderMoves { off_ns: None },
            Reason::Noisy { ms: 4.2 },
            Reason::Adjusting,
            Reason::Gathering { count: 3 },
            Reason::StillListening { seconds: 2 },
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
        ]
    }
}
