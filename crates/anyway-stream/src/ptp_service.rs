// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Runs an [`OrdinaryClock`] on real sockets, in three background threads:
//! one per PTP port to receive, and one to send what is due.
//!
//! [`PtpService::start_with`] takes a [`PtpConfig`], which says whether this
//! clock may serve ([`Serve`]): by default a host follows the best leader
//! it hears and, on a wired link, serves time itself when it hears none
//! ([`PtpConfig::serve_if_alone`]). [`PtpService::start`] takes the older
//! [`PtpOptions`] and behaves as it always has, except that, as
//! [`PtpConfig`], it now writes PTP 2.1 (minorVersionPTP 1) by default;
//! either writes PTP 2.0 when asked ([`PtpOptions::ptp_minor_version`],
//! [`PtpConfig::ptp_minor_version`]).
//!
//! When serving, it sends Announce (once a second) and two-step Sync and
//! Follow_Up (eight a second) to the PTP group, and answers each Delay_Req
//! with a Delay_Resp: to the group, or to the follower alone when the
//! request came to this machine's own address (a hybrid follower). The
//! same two sockets receive and send, so messages carry the PTP ports as
//! their source.
//!
//! **Hardware timestamps.** On Linux, where the network card has a PTP
//! hardware clock and this program may use it
//! ([`PtpConfig::hardware_timestamps`], on by default where possible),
//! the card stamps event messages both ways instead: arrivals in the
//! socket's control messages, departures read back from its error queue
//! by the number the kernel gives each datagram. The card's stamps are
//! brought onto the local clock through a reading of both clocks taken
//! just after ([`crate::timestamping::PhcMap`]), so the clock below runs
//! on the local clock as ever. An event message from another machine
//! without the card's stamp is not used; one from another PTP program on
//! this machine (heard back over loopback, which no card stamps) is timed
//! in software, and so is a Delay_Req to such a leader, counted apart;
//! one the card's filter is not meant to stamp is timed in software and
//! not counted. The card is asked to stamp every packet where it can, as
//! some cards pass over PTP 2.1 under a filter of "PTP version 2". When 8
//! in a row of the messages this clock times come unstamped, the card's
//! setting is read, and set again if another program changed it or to the
//! filter not yet tried (every packet, or PTP's events where that gave
//! nothing); when none is left, `auto`
//! falls back to software stamps until the card stamps again (`required`
//! keeps refusing and says it is failing), and so it does when the card's
//! clock cannot be read any more. Leading, only the followers of the PTP
//! version passed over are answered in software. The card's setting is the whole card's:
//! one in place is only kept or widened, a one-step one never replaced; it
//! is changed only after every other check has passed
//! ([`crate::timestamping::plan`]), and put back as it was when the last
//! clock of this program on the card ends, unless another program changed it
//! or may use it. A departure whose stamp does not come within 20 ms is
//! counted ([`PtpService::hardware_status`]), and a Sync's Follow_Up then
//! carries its software stamp, as without (IEEE 1588-2019 7.3.8.3 asks
//! for the Follow_Up; mixing the two clocks for that one Sync departs
//! from 7.3.4.3's recommendation). With [`PtpConfig::steer_card_clock`],
//! the card's clock is steered to the time followed and the media clock
//! read from it once held there. Elsewhere, or when the card or the
//! system refuses, the software stamps below are used and
//! [`PtpService::hardware_refusal`] says why.
//!
//! **Timestamps.** Arrivals are stamped by the kernel where it agrees
//! ([`PtpService::kernel_timestamps`]). Departures are software stamps
//! taken by this program: a Sync's departure is the midpoint of two
//! readings of the local clock around the `send_to` call, which the
//! Follow_Up then reports. The packet leaves somewhere inside that call,
//! and later still on the wire, so the stamp is early by up to half the
//! call's length plus the time from the call to the wire. A follower's
//! offset carries that error. Measured on one Linux machine between two
//! processes over loopback (`tests/ptp_leader.rs`, 2026-12-13): `send_to`
//! of a Sync takes 2.4 to 3.0 µs (median), 4 to 6 µs (99th percentile),
//! up to 69 µs, so a stamp is off by about 1 to 3 µs and rarely by 35 µs;
//! the follower's offset stayed within 11 µs. A send that takes longer
//! than [`crate::ordinary_clock::LATE_SEND_NS`] (200 µs) still gets its
//! Follow_Up, as a two-step Sync must, and is counted
//! ([`ClockStatus::late_sync_stamps`]). Loopback hides the wire and
//! the network card (a packet is delivered inside the `send_to` call, so
//! the measured path delay is 0): on a wire, expect tens to a few hundred
//! microseconds, inside the 1 to 2 ms link offsets AES67 receivers use;
//! not yet measured.
//!
//! **When the machine sleeps.** The local clock stops while the machine
//! sleeps, so the time given before is behind by the sleep after it. At
//! the start of every pass, whichever of the three threads wakes first,
//! the service asks the process's record of sleeps ([`sleep::monitor`],
//! which every send session reads too) whether the machine slept
//! ([`crate::sleep`]: Linux and macOS; elsewhere nothing is noticed), and
//! if so tells the clock ([`OrdinaryClock::resumed`]) before handing it
//! anything, and both receiving threads discard what is queued on their
//! sockets, unread ([`ClockStatus::stale_discarded`]). From the end of
//! that pass [`PtpService::try_clock`] gives no time and the snapshot
//! says not locked, until the clock has a time again (a follower relocks,
//! about a second; a serving clock listens again for 6 s, follows any
//! leader it hears and takes the role back from a worse one carrying its
//! time on, or, hearing none, serves its time moved on by the sleep);
//! then the generation is one up. A false report of a sleep costs a
//! serving clock those 6 s of silence: its followers lose it after their
//! receipt time-out, and one that may serve takes over meanwhile (see
//! [`sleep::SLEEP_THRESHOLD_NS`] for why it is unlikely).
//! [`PtpService::events`] says [`crate::ordinary_clock::PtpEvent::Resumed`]
//! first. Between the wake and that first pass (at most the timer's 10 ms
//! and the time the threads take to be scheduled) a reader can still read
//! the old time: a send session reads the same record itself, and holds
//! ([`crate::send_session::SendSession::send_next`]). Verified in
//! simulation and with a faked sleep on loopback; no real suspend has been
//! tried.
//!
//! **Threads and memory.** Nothing here runs on an audio thread; hosts
//! read the time with [`PtpService::try_clock`] and the grandmaster, lock
//! and role with [`PtpService::try_status_snapshot`], which never wait. The
//! three PTP threads allocate: each message received that needs a reply,
//! and each message sent, makes a small vector (the message's bytes and
//! the list of what to send). That is a handful of allocations per message
//! at about 10 messages a second, on threads that do nothing else.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::identity_claim;
use anyway_stream_proto::ptp::{self, Announce, ClockIdentity, PortIdentity};
use socket2::SockRef;

use crate::clock::{ClockModel, ClockSource};
pub use crate::follower::PortIntervals;
pub use crate::follower::{GrandmasterQuality, PtpProfile};
pub use crate::identity_claim::IdentityKey;
use crate::link::{LinkChange, Membership, Retry};
use crate::net::{self, local_now_ns, LinkKind};
pub use crate::ordinary_clock::{AllowedGrandmasters, ClockQuality, Election, TooManyGrandmasters};
use crate::ordinary_clock::{
    ClockConfig, ClockStatus, Group, NotServing, OrdinaryClock, Port, Role, Sent, Steadiness,
    Timed, Transmit,
};
pub use crate::peer_delay::{DelayMechanism, PeerDelayStatus};
use crate::ptp_condition::beside::HeardBeside;
use crate::ptp_neighbour::{self, Neighbour};
use crate::ptp_unicast::{UnicastConfig, UnicastServing, UnicastStatus};
use crate::ring::Snapshot;
use crate::sleep::{self, SleepCursor, SleepMonitor};
use crate::timestamping::departures::{Departure, Departures};
use crate::timestamping::service::{ArrivalTime, DepartureTime, Hardware};
pub use crate::timestamping::DepartureStamps;
pub use crate::timestamping::{
    CardStep, HardwareStatus, HardwareTimestamps, Refusal as HardwareRefusal,
};

mod by_address;
mod leading;

use by_address::ByAddress;
pub use leading::{LeadLine, LeadQuestion, LeadingPort, LeadsStatus, Side};

/// How often the sending thread looks for work at least: time-outs, a new
/// role, a sleep, the interface. What it sends on time it wakes for
/// ([`OrdinaryClock::next_due_ns`]). It looked every 2 ms before, for 6 ms
/// of processor time a second on a desktop; ptp4l takes under 1.
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// And when something due is held up.
const POLL_SOON: Duration = Duration::from_millis(2);

/// How long the sending thread sleeps at `now`, with its next message due
/// at `due`.
fn until_next_pass(due: Option<i64>, now: i64) -> Duration {
    match due {
        Some(due) if due > now => {
            Duration::from_nanos(due.saturating_sub(now) as u64).min(POLL_INTERVAL)
        }
        Some(_) => POLL_SOON,
        None => POLL_INTERVAL,
    }
}

/// How this machine takes part in PTP, for [`PtpService::start`]. Newer
/// hosts use [`PtpConfig`] and [`PtpService::start_with`], which can serve
/// as a clock of last resort and refuse to serve on Wi-Fi. A clock started
/// from these options writes PTP 2.1 (minorVersionPTP 1) by default, as
/// [`PtpConfig`] does (it wrote 2.0 up to 0.1.0-beta.4); set
/// [`PtpOptions::ptp_minor_version`] to 0 for 2.0.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct PtpOptions {
    /// The PTP domain number, 0 to 127 (128 to 255 are reserved, IEEE
    /// 1588-2019 7.1.4, and refused). Domain 0 is the default of AES67
    /// devices.
    pub domain: u8,
    /// Become grandmaster when no better clock is present.
    pub grandmaster: bool,
    /// Lower wins the election. Devices default to 128.
    pub priority1: u8,
    /// This clock's identity, when the default will not do. By default a
    /// clock that may become grandmaster takes its identity from the
    /// network card, as devices do, so that it is the same clock each
    /// time it runs; a clock that only follows is never named by anyone
    /// and takes an identity unique to this run, as does any clock whose
    /// card's address the system will not give. A second clock on one
    /// card on this machine takes the next lasting identity of that card
    /// made from it, never the first's.
    pub identity: Option<ClockIdentity>,
    /// minorVersionPTP to write in every message sent: 1 (IEEE 1588-2019,
    /// PTP 2.1, the default) or 0 (IEEE 1588-2008, PTP 2.0, for older gear
    /// that refuses 2.1), as [`PtpConfig::ptp_minor_version`]. Messages of
    /// PTP version 2 are accepted whatever their minor version either way.
    pub ptp_minor_version: u8,
}

impl Default for PtpOptions {
    /// Domain 0 (AES67's default), not preferring to be grandmaster,
    /// priority1 255 (a clock of last resort: it cannot outrank real
    /// equipment), the identity the library picks, PTP 2.1.
    fn default() -> Self {
        PtpOptions::follow(0)
    }
}

impl PtpOptions {
    /// Follow only, never serve time.
    pub fn follow(domain: u8) -> Self {
        PtpOptions {
            domain,
            grandmaster: false,
            priority1: 255,
            identity: None,
            ptp_minor_version: 1,
        }
    }
}

/// Whether, and how, a clock may serve time to the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Serve {
    /// Follow only, never serve ([`NotServing::FollowOnly`]).
    Never,
    /// Serve as a clock of last resort when no other leader is heard
    /// ([`ClockConfig::last_resort`]: priority1 and priority2 255, so any
    /// configured clock outranks it), and only on a link known to be
    /// wired. On Wi-Fi ([`NotServing::Wireless`]), or a link whose kind
    /// cannot be told ([`NotServing::UnknownLink`]), it only follows.
    IfAlone,
    /// Serve with this priority1 (priority2 128) when no better clock is
    /// heard: for a clock meant to be leader, or to stand behind a chosen
    /// one. Only on a link known to be wired, as for
    /// [`Serve::IfAlone`].
    Prefer {
        /// The priority1 to announce; lower wins. Devices default to 128.
        priority1: u8,
    },
    /// Serve whenever this clock is the best the network has, by the best
    /// timeTransmitter clock algorithm (IEEE 1588-2019 9.3), and follow any better
    /// one ([`ClockConfig::by_quality`]): priority1 250, a computer's
    /// ([`crate::ordinary_clock::COMPUTER_PRIORITY1`]: behind a Dante
    /// unit's 249 and a disciplined grandmaster's 128), priority2 128, and
    /// the clock's true quality ([`ClockQuality::free_running`]: class
    /// 248, accuracy unknown, variance not computed). Any clock at a lower
    /// priority1 leads; among computers running this library, the quality,
    /// then the lower identity. Only on a link known to be wired,
    /// as for [`Serve::IfAlone`]; its identity is the network card's, the
    /// same each run, as any serving clock's is, unless one is given
    /// ([`PtpConfig::identity`]). What the `anyway` command does by
    /// default.
    ByQuality,
}

/// Why a clock asked to `serve` on a link of kind `link` will only follow,
/// or `None` when it may serve.
///
/// The owner's ruling: never serve on Wi-Fi, and never on a link whose
/// kind is not known, whether serving by quality, when alone or by
/// preference.
fn refusal(serve: Serve, link: LinkKind) -> Option<NotServing> {
    match (serve, link) {
        (Serve::Never, _) => Some(NotServing::FollowOnly),
        (_, LinkKind::Wireless) => Some(NotServing::Wireless),
        (_, LinkKind::Wired) => None,
        _ => Some(NotServing::UnknownLink),
    }
}

/// How this machine takes part in PTP, for [`PtpService::start_with`].
/// Make one with [`PtpConfig::serve_by_quality`] (what a host normally
/// wants: the best clock on the network leads), [`PtpConfig::follow`],
/// [`PtpConfig::serve_if_alone`] or [`PtpConfig::prefer`], then change
/// fields if need be; more fields may come.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct PtpConfig {
    /// The PTP domain number, 0 to 127 (128 to 255 are reserved, IEEE
    /// 1588-2019 7.1.4, and refused).
    pub domain: u8,
    /// Whether, and how, this clock may serve time.
    pub serve: Serve,
    /// This clock's identity, when the default will not do. By default a
    /// clock that may serve, in any mode but [`Serve::Never`], takes it
    /// from the network card, as [`PtpOptions::identity`] describes, so
    /// that it is the same clock each run. A second program on this
    /// machine and card takes the next lasting identity made from the same
    /// card, so that two never share one. A clock that only follows takes
    /// an identity unique to its run.
    pub identity: Option<ClockIdentity>,
    /// The time to serve on becoming leader with no followed time to carry
    /// on from. By default the system clock on the PTP timescale (TAI, the
    /// system's UTC plus 37 s), read once at start and then run on the
    /// local clock. A clock that took over from a leader it followed
    /// serves that leader's time instead, so nothing jumps.
    ///
    /// The UTC offset (currentUtcOffsetValid) is announced as valid only
    /// when serving the system's time and the system says its clock is
    /// kept by a time service (on Linux with glibc and on macOS, the
    /// kernel's NTP state, asked again each second); never for a time
    /// given here. The offset, and a leap second at the end of the day, are
    /// the kernel's or the leap second list's (IEEE 1588-2019 9.4). The
    /// kernel's leap second is believed on 30 June and 31 December only,
    /// and not against a list that has not expired: where they conflict
    /// none is announced, and the offset is not announced as valid. While
    /// the time of a lost leader is carried on and only this machine knows
    /// of the leap second, the offset changes up to 60 s after it.
    /// timeSource is INTERNAL_OSCILLATOR: the time is read once, and from
    /// then on no time service keeps it. Known limits: whether macOS reports its
    /// clock as kept while `timed` keeps it has not been checked (if not,
    /// a Mac never announces the offset as valid); on Windows and other
    /// systems it is never announced as valid.
    pub own_time: Option<ClockModel>,
    /// minorVersionPTP to write in every message sent: 1 (IEEE 1588-2019,
    /// PTP 2.1, the default) or 0 (IEEE 1588-2008, PTP 2.0, for older gear
    /// that refuses 2.1); see [`ClockConfig::ptp_minor_version`]. Messages of PTP
    /// version 2 are accepted whatever their minor version either way.
    pub ptp_minor_version: u8,
    /// The profile to follow by: [`PtpProfile::Aes67Media`] by default.
    /// [`PtpProfile::Aes67Defaults`] gives AES67-2018 A.2.2's exact
    /// default values: under it, [`Serve::ByQuality`] serves at priority1
    /// 128 rather than 250, and the clock announces every 2 s.
    /// [`PtpProfile::St2059_2`] is follow-only here: with it, `serve` must
    /// be [`Serve::Never`] and `domain` 0 to 127, or the service refuses
    /// to start ([`PtpService::start_with`]). Give its default domain
    /// with [`PtpProfile::default_domain`].
    pub profile: PtpProfile,
    /// Answer PTP management messages: true by default, as AES67 A.2.3
    /// and ST 2059-2 6.3 ask (read-only; see
    /// [`crate::ordinary_clock::ManagementCounts`]). False for a network
    /// that blocks management ([`ClockConfig::answers_management`]).
    pub answers_management: bool,
    /// Hear PTP only from addresses on a subnet of the interface's own
    /// addresses (as they are now, read again each second) or link-local
    /// ones. Off by default: AES67 lets a leader be routed from another
    /// subnet, and a device that fell back to a link-local address beside
    /// a host with a DHCP one is common. Whether on or off, only what came
    /// in on the service's interface is heard (where the system says;
    /// Windows does not).
    pub on_link_only: bool,
    /// Follow only grandmasters on this list (this clock's own identity
    /// always counts as listed); see
    /// [`ClockConfig::allowed_grandmasters`](crate::ordinary_clock::ClockConfig::allowed_grandmasters).
    /// `None`, the default, follows the best clock heard, as ever. Make one
    /// with [`AllowedGrandmasters::new`]; change it while running with
    /// [`PtpService::set_allowed_grandmasters`].
    pub allowed_grandmasters: Option<AllowedGrandmasters>,
    /// The step guard, in nanoseconds: a step of the time of the
    /// grandmaster followed beyond it, while its identity stays the same,
    /// is held until [`PtpService::accept_step`]; see
    /// [`ClockConfig::max_step_ns`](crate::ordinary_clock::ClockConfig::max_step_ns).
    /// `None`, the default, follows every step. Change it while running
    /// with [`PtpService::set_max_step`].
    pub max_step_ns: Option<i64>,
    /// Whether to use the network card's hardware timestamps
    /// ([`crate::timestamping`]): [`HardwareTimestamps::Auto`] by default,
    /// which uses them where the card offers them and the system allows
    /// it (Linux), and stamps in software otherwise
    /// ([`PtpService::hardware_refusal`] says why).
    pub hardware_timestamps: HardwareTimestamps,
    /// Steer the card's PTP hardware clock to the time followed, and give
    /// the media clock from it once it is held there (within 10 µs of the
    /// time followed; otherwise the time followed is given, as without).
    /// Off by default: the card's clock may be another program's to steer
    /// (ptp4l, phc2sys), and steering it needs write access to
    /// `/dev/ptpN`. Only with hardware timestamps; while this clock serves,
    /// the card's clock is left to run at its last frequency.
    pub steer_card_clock: bool,
    /// How the port measures its path delay: `None` (the default) for
    /// the profile's ([`PtpProfile::default_delay_mechanism`]: the delay
    /// request-response mechanism, E2E, but under
    /// [`PtpProfile::Ieee1588P2P`]), or [`DelayMechanism::P2P`] for the
    /// peer delay mechanism under any profile (AES67-2023 A.2.3 asks that
    /// it be implemented besides E2E; see [`crate::peer_delay`]). A P2P
    /// port joins the peer delay group 224.0.0.107 too, answers its
    /// peer's Pdelay_Reqs whether following or serving, and answers no
    /// Delay_Req; an E2E port answers no Pdelay_Req. One mechanism a link:
    /// a P2P follower of an E2E leader, or the reverse, gets no path delay
    /// and does not lock.
    pub delay_mechanism: Option<DelayMechanism>,
    /// portDS.logMinPdelayReqInterval for a P2P port: `None` (the default)
    /// for the profile's, 0 (a Pdelay_Req a second), or the Sync interval
    /// under ST 2059-2 (6.5.2). 0 to 5 (IEEE 1588-2008 J.4.2; AES67-2023
    /// Table A.1), or the Sync interval to 5 more under ST 2059-2; another
    /// value is refused ([`PtpService::start_with`]).
    pub log_min_pdelay_req_interval: Option<i8>,
    /// priority1 of a clock that only follows ([`Serve::Never`]), which its
    /// data sets say and which weighs nothing: 128 by default. Where the
    /// clock may serve, [`PtpConfig::serve`] gives it.
    pub priority1: Option<u8>,
    /// priority2 (IEEE 1588-2019 7.6.2.4), any value: `None` (the default)
    /// for 128, or 255 with [`Serve::IfAlone`]. Compared after priority1
    /// and the clock's quality, so it ranks clocks alike in both; lower
    /// wins.
    pub priority2: Option<u8>,
    /// portDS.logAnnounceInterval, logSyncInterval, logMinDelayReqInterval
    /// and announceReceiptTimeout under the AES67 profiles, within the
    /// ranges AES67-2023 A.2.2 gives, and under IEEE 1588's default
    /// profiles ([`PtpProfile::Ieee1588E2E`], [`PtpProfile::Ieee1588P2P`]),
    /// within those of IEEE 1588-2008 J.3.2 and J.4.2: each `None` (the
    /// default) for the profile's default; under ST 2059-2 within those of
    /// 6.5.2, where this clock only follows. A value out of its range is
    /// refused
    /// ([`PortIntervals::refusal`], [`PtpService::start_with`]).
    pub intervals: PortIntervals,
    /// How the clock takes and gives up the leader's role
    /// ([`Election::ANYWAY`] by default; [`Election::STANDARD`] under
    /// `--conformance strict`). See [`ClockConfig::election`].
    pub election: Election,
    /// Follow clocks by address, on networks that pass no multicast, or
    /// serve others so ([`crate::ptp_unicast`]). Off by default. To serve,
    /// `serve` must allow it; the clock's multicast messages go on as they
    /// were; and the service does not start while another program holds a
    /// PTP port, whose messages it would take. With addresses given, the
    /// service neither joins nor sends to the PTP groups; it needs the two
    /// PTP ports to itself on this machine, and refuses to start when
    /// another program holds one; [`PtpConfig::on_link_only`] says nothing
    /// (only those addresses are heard); and the network card's stamps are
    /// not used.
    pub unicast: UnicastConfig,
}

impl PtpConfig {
    /// Follow the best leader heard; never serve ([`Serve::Never`]).
    pub fn follow(domain: u8) -> Self {
        PtpConfig {
            domain,
            serve: Serve::Never,
            identity: None,
            own_time: None,
            ptp_minor_version: 1,
            profile: PtpProfile::Aes67Media,
            answers_management: true,
            on_link_only: false,
            allowed_grandmasters: None,
            max_step_ns: None,
            hardware_timestamps: HardwareTimestamps::Auto,
            steer_card_clock: false,
            delay_mechanism: None,
            log_min_pdelay_req_interval: None,
            priority1: None,
            priority2: None,
            intervals: PortIntervals::default(),
            election: Election::ANYWAY,
            unicast: UnicastConfig::default(),
        }
    }

    /// Follow the best leader heard, and serve whenever this clock is the
    /// best on the network, at a computer's priority1 (250) with its true
    /// quality, on a wired link only ([`Serve::ByQuality`]). What a host
    /// normally wants: the most accurate clock leads.
    pub fn serve_by_quality(domain: u8) -> Self {
        PtpConfig {
            serve: Serve::ByQuality,
            ..PtpConfig::follow(domain)
        }
    }

    /// Follow the best leader heard, and serve as a clock of last resort
    /// when none is, on a wired link only ([`Serve::IfAlone`]): at
    /// priority1 and priority2 255, it yields to any clock however poor.
    /// For a clock that must never lead another; a host that should let
    /// the best clock lead uses [`PtpConfig::serve_by_quality`].
    pub fn serve_if_alone(domain: u8) -> Self {
        PtpConfig {
            serve: Serve::IfAlone,
            ..PtpConfig::follow(domain)
        }
    }

    /// Serve at `priority1` when no better clock is heard, on a wired link
    /// only ([`Serve::Prefer`]).
    pub fn prefer(domain: u8, priority1: u8) -> Self {
        PtpConfig {
            serve: Serve::Prefer { priority1 },
            ..PtpConfig::follow(domain)
        }
    }
}

/// The clock a service is to run, decided before any socket is opened.
struct Plan {
    clock: ClockConfig,
    /// Why the link keeps this clock from serving, when it does; shown in
    /// [`PtpService::status`] in place of the clock's own
    /// [`NotServing::FollowOnly`].
    refused: Option<NotServing>,
    own_time: ClockModel,
    /// The link's kind as read at start.
    link: LinkKind,
    /// [`PtpConfig::on_link_only`].
    on_link_only: bool,
    /// Whether the UTC offset is announced as valid by whether the system
    /// clock is kept by a time service, read again each second
    /// ([`SYNC_RECHECK_NS`]): when the clock serves the system's time.
    tracks_system_sync: bool,
    /// [`PtpConfig::hardware_timestamps`].
    hardware_timestamps: HardwareTimestamps,
    /// [`PtpConfig::steer_card_clock`].
    steer_card_clock: bool,
}

/// How often a clock serving the system's time asks again whether the
/// system clock is kept by a time service: once a second. The call
/// (`ntp_adjtime` where there is one) costs a system call and nothing else.
const SYNC_RECHECK_NS: i64 = 1_000_000_000;

/// The system clock's time now, on the PTP timescale, as a model.
fn system_time() -> ClockModel {
    ClockModel::fixed(local_now_ns(), net::system_tai_ns())
}

impl Plan {
    /// As [`PtpService::start`] has always run a clock.
    fn legacy(options: &PtpOptions, identity: PortIdentity) -> Plan {
        let mut clock = if options.grandmaster {
            ClockConfig::preferred(options.domain, identity, options.priority1, 128)
        } else {
            ClockConfig::follow_only(options.domain, identity)
        };
        // As this has always announced it; whether the system clock is
        // kept to UTC is not asked.
        clock.utc_offset_valid = true;
        // PTP 2.1 unless asked for 2.0 (it wrote 2.0 up to 0.1.0-beta.4).
        clock.ptp_minor_version = options.ptp_minor_version;
        Plan {
            clock,
            refused: None,
            // Not asked here; `PtpService::start` reads it, only to say it.
            link: LinkKind::Unknown,
            // If this becomes grandmaster with nothing to carry on from, it
            // serves the system clock's idea of the time.
            own_time: system_time(),
            on_link_only: false,
            tracks_system_sync: false,
            hardware_timestamps: HardwareTimestamps::Auto,
            steer_card_clock: false,
        }
    }

    /// The clock `config` asks for on a link of kind `link`;
    /// `synchronised` is whether the system clock is kept to UTC.
    /// `synchronised`: whether the system clock is kept to UTC; `tai`:
    /// TAI − UTC as this machine knows it. The offset is announced as
    /// valid only when both hold (IEEE 1588-2019 8.2.4.3).
    fn new(
        config: &PtpConfig,
        link: LinkKind,
        identity: PortIdentity,
        synchronised: bool,
        tai: net::TaiOffset,
    ) -> Plan {
        let refused = refusal(config.serve, link);
        let utc_offset_valid = config.own_time.is_none() && synchronised && tai.known;
        let clock = match (config.serve, refused) {
            (Serve::IfAlone, None) => {
                ClockConfig::last_resort(config.domain, identity, utc_offset_valid)
            }
            (Serve::ByQuality, None) => {
                let mut clock = ClockConfig::by_quality(config.domain, identity, utc_offset_valid);
                // AES67-2018 A.2.2, IEEE 1588-2008 J.3.2 and J.4.2:
                // defaultDS.priority1 128 by default.
                if config.profile.serves_by_quality_at_128() {
                    clock.priority1 = crate::ordinary_clock::DEFAULT_PRIORITY;
                }
                clock
            }
            (Serve::Prefer { priority1 }, None) => {
                let mut clock = ClockConfig::preferred(config.domain, identity, priority1, 128);
                clock.utc_offset_valid = utc_offset_valid;
                clock
            }
            _ => {
                let mut clock = ClockConfig::follow_only(config.domain, identity);
                clock.priority1 = config.priority1.unwrap_or(clock.priority1);
                clock
            }
        };
        let clock = ClockConfig {
            priority2: config.priority2.unwrap_or(clock.priority2),
            ptp_minor_version: config.ptp_minor_version,
            profile: config.profile,
            allowed_grandmasters: config.allowed_grandmasters,
            max_step_ns: config.max_step_ns,
            answers_management: config.answers_management,
            delay_mechanism: config.delay_mechanism,
            log_min_pdelay_req_interval: config.log_min_pdelay_req_interval,
            intervals: config.intervals,
            election: config.election,
            unicast_leaders: config.unicast.leaders,
            unicast_duration_s: config.unicast.duration_s,
            unicast_serve: config.unicast.serve,
            unicast_clients: config.unicast.clients,
            utc_offset: tai.seconds,
            // A new identity after a clash only for one this program made.
            renew_identity: config.identity.is_none(),
            ..clock
        };
        Plan {
            clock,
            refused: refused.filter(|why| *why != NotServing::FollowOnly),
            link,
            own_time: config.own_time.unwrap_or_else(system_time),
            on_link_only: config.on_link_only,
            tracks_system_sync: config.own_time.is_none(),
            hardware_timestamps: config.hardware_timestamps,
            steer_card_clock: config.steer_card_clock,
        }
    }
}

/// Why `config` cannot run as asked, under its profile: serving under a
/// follow-only profile, or a domain the profile does not allow. Refused
/// rather than run with other parameters than those asked for.
fn profile_refusal(config: &PtpConfig) -> Option<String> {
    let profile = config.profile;
    if profile.follow_only() && config.serve != Serve::Never {
        return Some(format!(
            "the {} profile is follow-only in this version: serving \
             under it is not offered (asked for {:?}); follow only \
             (Serve::Never), or serve under the AES67 media profile",
            profile.name(),
            config.serve
        ));
    }
    if !profile.allows_domain(config.domain) {
        return Some(format!(
            "domain {} is outside the {} profile's domains (0 to 127): 128 to \
             255 are reserved (IEEE 1588-2019 7.1.4)",
            config.domain,
            profile.name()
        ));
    }
    config.intervals.refusal(profile).or_else(|| {
        pdelay_interval_refusal(
            &config.intervals,
            config.log_min_pdelay_req_interval,
            profile,
        )
    })
}

/// Why logMinPdelayReqInterval `log` is refused under `profile`, with the
/// Sync interval `intervals` gives: outside
/// [`PtpProfile::pdelay_req_range`].
pub fn pdelay_interval_refusal(
    intervals: &PortIntervals,
    log: Option<i8>,
    profile: PtpProfile,
) -> Option<String> {
    let log = log?;
    let sync = intervals
        .log_sync_interval
        .unwrap_or_else(|| profile.sync_log_interval());
    let (range, clause) = profile.pdelay_req_range(sync);
    (!range.contains(&log)).then(|| {
        format!(
            "logMinPdelayReqInterval {log} is outside {} to {}, the range {clause} gives",
            range.start(),
            range.end()
        )
    })
}

/// Where a service's messages go: the PTP groups and ports, except in tests.
#[derive(Debug, Clone, Copy)]
struct Network {
    group: Ipv4Addr,
    /// The peer delay mechanism's group: 224.0.0.107 with PTP's primary
    /// group; in a test on a group of its own, that group.
    pdelay_group: Ipv4Addr,
    event_port: u16,
    general_port: u16,
    /// Multicast time to live: 1, so PTP stays on its own link.
    ttl: u32,
}

const PTP_NETWORK: Network = Network {
    group: ptp::MULTICAST,
    pdelay_group: ptp::PDELAY_MULTICAST,
    event_port: ptp::EVENT_PORT,
    general_port: ptp::GENERAL_PORT,
    ttl: 1,
};

/// For tests only, behind the `test-hooks` feature, not a stable
/// interface: where
/// [`PtpService::start_for_test`] runs a clock instead of the PTP group
/// and ports. The peer delay messages go to the peer delay group
/// (224.0.0.107) when `group` is PTP's primary one, and to `group`
/// otherwise.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct TestNetwork {
    pub group: Ipv4Addr,
    pub event_port: u16,
    pub general_port: u16,
    /// Taken as the link's kind instead of asking the system (loopback
    /// reads as `Unknown`, which serving refuses).
    pub link: Option<LinkKind>,
}

/// The clock, and copies of what real-time threads read of it, which can
/// be read without the lock.
struct Shared {
    clock: Mutex<OrdinaryClock>,
    /// The card's hardware stamps and clock, when used.
    hardware: Option<Arc<Hardware>>,
    /// Why hardware stamps are not used, when they are not.
    hardware_refusal: Option<HardwareRefusal>,
    /// When event messages left, where the card does not say.
    departures: Departures,
    /// Whether there is a time to give, then the three parts of the
    /// [`ClockModel`].
    model: Snapshot<4>,
    /// The [`StatusSnapshot`], as words.
    status: Snapshot<4>,
    /// [`PtpService::try_grandmaster_quality`]: 0 for none, else the
    /// quality's word with the top bit set.
    quality: Snapshot<1>,
    /// The follower's jitter ([`crate::follower::Status::jitter_ns`]), as
    /// an `f64`'s bits: read by a receiving thread without the lock.
    jitter: AtomicU64,
    /// When (local time) the clock last locked or relocked (a new
    /// generation), or [`NOT_LOCKED`]: see [`PtpService::locked_since_ns`].
    locked_since: AtomicI64,
    domain: u8,
    /// This service's place in the process's record of sleeps; looked at,
    /// under the clock's lock, at the start of every pass of its threads.
    sleeps: Mutex<SleepCursor>,
    /// The record's count of sleeps this service has acted on: what
    /// [`StatusSnapshot::resumes`] says.
    acked: AtomicU64,
    /// Set by a pass that acted on a sleep: the receiving thread of each
    /// port ([`Port::Event`], [`Port::General`]) discards what is queued
    /// on its socket before it reads again; then those of the sockets at
    /// the interface's own address, beside the groups' ([`Place`]).
    drain: [AtomicBool; 4],
    /// Messages discarded so: [`ClockStatus::stale_discarded`].
    discarded: AtomicU64,
    /// Messages not heard as from another interface or subnet
    /// ([`ClockStatus::off_link_discarded`]).
    off_link: AtomicU64,
    /// Messages heard from another index while the interface could not
    /// be found ([`ClockStatus::arrivals_unchecked`]).
    unchecked: AtomicU64,
    /// Times the interface came back: each receiving thread looks it up
    /// again ([`Arrivals::link_back`]).
    link_backs: AtomicU64,
    /// When another clock's message last came to the primary group and to
    /// the peer delay group, or 0: for their memberships
    /// ([`Membership::heard`]). Where the system does not say where a
    /// message was sent to, it counts for the primary group.
    group_heard: [AtomicI64; 2],
    /// The counts of [`PtpService::receive_counts`] not held above.
    received: AtomicU64,
    malformed: AtomicU64,
    /// What the system refused to send ([`Unsent`]).
    unsent: Unsent,
    version_1: AtomicU64,
    /// The clocks heard in every domain, for [`crate::ptp_condition`]: the
    /// receiving threads only try its lock.
    beside: HeardBeside,
    other_domain: AtomicU64,
    not_for_us: AtomicU64,
    announces: AtomicU64,
    accepted: AtomicU64,
    /// Requests by address dropped before the clock saw them
    /// ([`by_address::Sieve`]): too many, from addresses not listed, and not
    /// for this clock.
    sieved: [AtomicU64; 3],
    stale_read: AtomicU64,
    own_announces: AtomicU64,
    syncs: AtomicU64,
    follow_ups: AtomicU64,
    delay_resps: AtomicU64,
    /// This clock's own identity, as a word (0 when not set).
    own_clock: AtomicU64,
    /// The index of the interface the last message came in on, 0 for none
    /// said.
    last_arrival_index: AtomicU32,
    /// [`Refusal`] of the last message refused, as its code; 0 for none.
    last_refusal: AtomicU8,
    /// The interface's index as found at start, 0 when not found.
    interface_index: AtomicU32,
    /// The event socket among the computer's, where that can be told, and
    /// whether another PTP program runs beside it: 0 not known, 1 none,
    /// 2 one.
    neighbour: Option<Neighbour>,
    another: AtomicU8,
}

/// How many of a clock's own messages in a row the system refused to send,
/// on each port ([`Port::Event`], [`Port::General`]): a firewall that lets
/// none out, no way to the network. What somebody else asked for is not
/// counted. Atomics only.
#[derive(Default)]
struct Unsent([AtomicU32; 2]);

impl Unsent {
    fn note(&self, port: Port, sent: bool) {
        let count = &self.0[port as usize];
        if sent {
            count.store(0, Ordering::Relaxed);
        } else {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn in_a_row(&self) -> [u32; 2] {
        [Port::Event, Port::General].map(|port| self.0[port as usize].load(Ordering::Relaxed))
    }
}

/// Why a `PtpService` last refused a message it received
/// ([`ReceiveCounts::last_refusal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// It came in on another interface than the service's.
    OtherInterface,
    /// With `PtpConfig::on_link_only`, from an address off the interface's
    /// subnets.
    OffLink,
    /// Discarded unread, queued from before a sleep.
    Stale,
    /// Not a PTP message this library can read.
    Malformed,
    /// For another PTP domain than the service's.
    OtherDomain,
    /// Not for a clock like this one (another transportSpecific, or from an
    /// alternate timeTransmitter).
    NotForUs,
    /// Of PTP version 1, which Dante devices use among themselves on the
    /// same group and ports.
    Version1,
}

impl Refusal {
    fn code(self) -> u8 {
        match self {
            Refusal::OtherInterface => 1,
            Refusal::OffLink => 2,
            Refusal::Stale => 3,
            Refusal::Malformed => 4,
            Refusal::OtherDomain => 5,
            Refusal::NotForUs => 6,
            Refusal::Version1 => 7,
        }
    }

    fn from_code(code: u8) -> Option<Refusal> {
        Some(match code {
            1 => Refusal::OtherInterface,
            2 => Refusal::OffLink,
            3 => Refusal::Stale,
            4 => Refusal::Malformed,
            5 => Refusal::OtherDomain,
            6 => Refusal::NotForUs,
            7 => Refusal::Version1,
            _ => return None,
        })
    }

    /// A short phrase for it.
    pub fn as_str(self) -> &'static str {
        match self {
            Refusal::OtherInterface => "came in on another interface",
            Refusal::OffLink => "from an address off the interface's subnets",
            Refusal::Stale => "queued from before a sleep",
            Refusal::Malformed => "not a readable PTP message",
            Refusal::OtherDomain => "for another PTP domain",
            Refusal::NotForUs => "not for this kind of clock",
            Refusal::Version1 => "of PTP version 1",
        }
    }
}

/// What a `PtpService`'s receiving threads did with what came in, for
/// telling "nothing arrived" from "arrived and was refused". More fields
/// may come.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiveCounts {
    /// Datagrams read on the two PTP ports, before any check. Each is
    /// counted once more in exactly one of `off_link_discarded`,
    /// `stale_read`, `malformed`, `version_1`, `other_domain`, `not_for_us`
    /// and `accepted`; so at rest `received` is their sum. A snapshot taken
    /// while messages come in may show `received` ahead of the sum by the
    /// messages in flight (at most one per receiving thread).
    pub received: u64,
    /// Passed every check made here and was handed to the clock.
    pub accepted: u64,
    /// Read, then refused unhandled because a sleep was in progress (see
    /// `stale_discarded`, which also counts what was drained unread).
    pub stale_read: u64,
    /// As [`ClockStatus::off_link_discarded`].
    pub off_link_discarded: u64,
    /// As [`ClockStatus::arrivals_unchecked`].
    pub arrivals_unchecked: u64,
    /// As [`ClockStatus::stale_discarded`]: counts what was drained unread
    /// after a sleep too, which is not in `received`.
    pub stale_discarded: u64,
    /// Heard, but not a message this library can read.
    pub malformed: u64,
    /// Heard, of PTP version 1, which this library does not follow: Dante
    /// devices use it among themselves. Counted in `malformed` up to
    /// 0.1.0-beta.17.
    pub version_1: u64,
    /// Heard, for another domain than the service's.
    pub other_domain: u64,
    /// Heard, but not for this kind of clock ([`Refusal::NotForUs`]).
    pub not_for_us: u64,
    /// Announce messages from another clock that passed those checks
    /// (before the clock decides whether to follow the sender).
    pub announces_heard: u64,
    /// Announces carrying this clock's own identity (heard back from its
    /// own sending, as multicast loopback is on); not in `announces_heard`.
    pub own_announces: u64,
    /// Accepted Syncs of other clocks (Announces without Syncs say the
    /// event port hears nothing).
    pub syncs_heard: u64,
    /// Accepted Follow_Ups of other clocks.
    pub follow_ups_heard: u64,
    /// Accepted Delay_Resps of other clocks.
    pub delay_resps_heard: u64,
    /// The interface index the last message came in on, where the system
    /// said it, and the one the service expects (found from its address;
    /// looked up again when the interface comes back). They differ when
    /// the arrival check refuses. This is the last message's.
    pub last_arrival_index: Option<u32>,
    /// The interface index the service expects messages on.
    pub expected_index: Option<u32>,
    /// The reason for the last refusal of any kind above; `None` if none.
    pub last_refusal: Option<Refusal>,
}

impl Shared {
    fn refuse(&self, why: Refusal) {
        self.last_refusal.store(why.code(), Ordering::Relaxed);
    }

    /// Counts a message heard and not set aside, by the checks the clock
    /// makes first: either one refusal or `accepted`, once. Atomics only.
    fn classify(&self, message: &[u8]) {
        let (header, parsed) = match ptp::parse(message) {
            Err(ptp::PtpError::UnsupportedVersion(1)) => {
                self.version_1.fetch_add(1, Ordering::Relaxed);
                self.refuse(Refusal::Version1);
                self.beside.hear_version_1(local_now_ns());
                return;
            }
            Err(_) => {
                self.malformed.fetch_add(1, Ordering::Relaxed);
                self.refuse(Refusal::Malformed);
                return;
            }
            Ok((header, parsed)) => (header, parsed),
        };
        let own = u64::from_be_bytes(header.source.clock.0);
        let ours = own != 0 && own == self.own_clock.load(Ordering::Relaxed);
        let not_for_us = crate::follower::not_for_us(message, &header);
        if !ours && !not_for_us {
            self.beside.hear(&header, &parsed, local_now_ns);
        }
        if header.domain != self.domain {
            self.other_domain.fetch_add(1, Ordering::Relaxed);
            self.refuse(Refusal::OtherDomain);
        } else if not_for_us {
            self.not_for_us.fetch_add(1, Ordering::Relaxed);
            self.refuse(Refusal::NotForUs);
        } else {
            self.accepted.fetch_add(1, Ordering::Relaxed);
            let counter = match parsed {
                ptp::Message::Announce(_) if ours => &self.own_announces,
                ptp::Message::Announce(_) => &self.announces,
                _ if ours => return,
                ptp::Message::Sync { .. } => &self.syncs,
                ptp::Message::FollowUp { .. } => &self.follow_ups,
                ptp::Message::DelayResp { .. } => &self.delay_resps,
                _ => return,
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Messages a receiving thread discards, at most, when it drains its
/// socket after a sleep: more than a socket holds of PTP at its rates.
#[cfg(any(unix, windows))]
const DRAIN_LIMIT: u64 = 256;

/// Discards what is queued on `socket` without waiting, up to
/// `DRAIN_LIMIT` (Unix and Windows; elsewhere nothing); gives how many.
fn drain_queued(socket: &UdpSocket) -> u64 {
    #[cfg(unix)]
    {
        let socket = SockRef::from(socket);
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 1500];
        let mut discarded = 0;
        while discarded < DRAIN_LIMIT
            && socket.recv_with_flags(&mut buf, libc::MSG_DONTWAIT).is_ok()
        {
            discarded += 1;
        }
        discarded
    }
    #[cfg(windows)]
    {
        crate::windows::socket::drain_queued(socket, DRAIN_LIMIT)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = socket;
        0
    }
}

/// The place of a receiving thread in [`Shared::drain`].
#[derive(Debug, Clone, Copy)]
struct Place(usize);

impl From<Port> for Place {
    fn from(port: Port) -> Self {
        Place(match port {
            Port::Event => 0,
            Port::General => 1,
        })
    }
}

impl Place {
    fn of(port: Port, sockets: &Outgoing) -> Self {
        Place(Place::from(port).0 + if sockets.beside() { 2 } else { 0 })
    }
}

/// What a real-time thread can read of a [`PtpService`] without waiting,
/// by [`PtpService::try_status_snapshot`]: what the clock was at the end of
/// the last pass of its threads that changed it. Small and `Copy`; more
/// fields may come.
///
/// It is what [`PtpService::status`] says of the same things, published by
/// the service's own threads before they let go of the clock's lock, so it
/// is never behind `status()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StatusSnapshot {
    /// The clock the network's time comes from, if one is established:
    /// this one when serving. As [`ClockStatus::grandmaster`]. The SDP of a
    /// stream timed by the service names it.
    pub grandmaster: Option<ClockIdentity>,
    /// The PTP domain the clock follows or serves, as
    /// [`PtpService::domain`]. It does not change while the service runs.
    pub domain: u8,
    /// Whether the clock has a time to give ([`ClockStatus::locked`]):
    /// whether [`PtpService::try_clock`] gives `Some(Some(_))`.
    pub locked: bool,
    /// Whether this clock is the grandmaster, serving time
    /// ([`ClockStatus::serving`]).
    pub serving: bool,
    /// As [`ClockStatus::generation`]: goes up when the time steps, and
    /// when the time is first given again after the machine slept.
    pub generation: u64,
    /// As [`ClockStatus::resumes`] of [`PtpService::status`]: the count of
    /// the process's record of sleeps ([`sleep::monitor`]) up to which the
    /// service has acted on them ([`crate::ordinary_clock::PtpEvent::Resumed`]),
    /// so a stream can tell whether the service has acted on the sleep it
    /// saw itself.
    /// From such a sleep until the clock has a time again, `locked` is
    /// false, `generation` is unchanged, and `grandmaster` is the leader a
    /// follower keeps (or `None` for a clock that was serving, which
    /// listens again); then `locked` comes back with `generation` one up.
    pub resumes: u64,
}

impl StatusSnapshot {
    const HAS_GRANDMASTER: u64 = 1;
    const LOCKED: u64 = 2;
    const SERVING: u64 = 4;

    fn of(status: &ClockStatus, domain: u8) -> Self {
        StatusSnapshot {
            grandmaster: status.grandmaster(),
            domain,
            locked: status.locked(),
            serving: status.serving(),
            generation: status.generation,
            resumes: status.resumes,
        }
    }

    /// Flags and domain, the grandmaster's identity, the generation, the
    /// resumes.
    fn to_words(self) -> [u64; 4] {
        let flags = [
            (self.grandmaster.is_some(), Self::HAS_GRANDMASTER),
            (self.locked, Self::LOCKED),
            (self.serving, Self::SERVING),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold(0, |all, (_, bit)| all | bit);
        let identity = self.grandmaster.map_or(0, |id| u64::from_be_bytes(id.0));
        [
            flags | (self.domain as u64) << 8,
            identity,
            self.generation,
            self.resumes,
        ]
    }

    fn from_words([flags, identity, generation, resumes]: [u64; 4]) -> Self {
        StatusSnapshot {
            grandmaster: (flags & Self::HAS_GRANDMASTER != 0)
                .then(|| ClockIdentity(identity.to_be_bytes())),
            domain: (flags >> 8) as u8,
            locked: flags & Self::LOCKED != 0,
            serving: flags & Self::SERVING != 0,
            generation,
            resumes,
        }
    }
}

/// No lock, in [`Shared`]'s `locked_since`.
const NOT_LOCKED: i64 = i64::MIN;

/// When the clock last locked, from how it was (`old`, `None` if not
/// known) and is (`new`): `now` on a lock or a relock (locked again, or a
/// new generation: the time stepped), `since` while it stays so, and
/// [`NOT_LOCKED`] while it is not locked.
fn locked_since(
    old: Option<StatusSnapshot>,
    new: StatusSnapshot,
    since: i64,
    now: impl FnOnce() -> i64,
) -> i64 {
    if !new.locked {
        return NOT_LOCKED;
    }
    let kept = old.is_some_and(|old| old.locked && old.generation == new.generation);
    if kept && since != NOT_LOCKED {
        since
    } else {
        now()
    }
}

/// A grandmaster's quality as one snapshot word: 0 for none.
fn quality_word(quality: Option<GrandmasterQuality>) -> u64 {
    quality.map_or(0, |q| q.to_word() | 1 << 63)
}

fn quality_of(word: u64) -> Option<GrandmasterQuality> {
    (word & 1 << 63 != 0).then(|| GrandmasterQuality::from_word(word & !(1 << 63)))
}

/// A lock whose holder panicked is taken as it stands: the clock's state
/// is still readable.
fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    #[cfg(test)]
    fn new(clock: OrdinaryClock, domain: u8) -> Shared {
        Shared::new_on(clock, domain, sleep::monitor())
    }

    /// With `monitor` for its record of sleeps (tests give their own).
    fn new_on(clock: OrdinaryClock, domain: u8, monitor: &'static SleepMonitor) -> Shared {
        let sleeps = monitor.cursor();
        let acked = sleeps.seen();
        let mut status = clock.status();
        status.resumes = acked;
        let status = StatusSnapshot::of(&status, domain).to_words();
        Shared {
            clock: Mutex::new(clock),
            hardware: None,
            departures: Departures::default(),
            hardware_refusal: None,
            model: Snapshot::new([0; 4]),
            status: Snapshot::new(status),
            quality: Snapshot::new([0]),
            jitter: AtomicU64::new(0),
            locked_since: AtomicI64::new(NOT_LOCKED),
            domain,
            sleeps: Mutex::new(sleeps),
            acked: AtomicU64::new(acked),
            drain: Default::default(),
            discarded: AtomicU64::new(0),
            off_link: AtomicU64::new(0),
            unchecked: AtomicU64::new(0),
            link_backs: AtomicU64::new(0),
            group_heard: [AtomicI64::new(0), AtomicI64::new(0)],
            received: AtomicU64::new(0),
            malformed: AtomicU64::new(0),
            unsent: Unsent::default(),
            version_1: AtomicU64::new(0),
            beside: HeardBeside::default(),
            other_domain: AtomicU64::new(0),
            not_for_us: AtomicU64::new(0),
            announces: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
            sieved: Default::default(),
            stale_read: AtomicU64::new(0),
            own_announces: AtomicU64::new(0),
            syncs: AtomicU64::new(0),
            follow_ups: AtomicU64::new(0),
            delay_resps: AtomicU64::new(0),
            own_clock: AtomicU64::new(0),
            last_arrival_index: AtomicU32::new(0),
            last_refusal: AtomicU8::new(0),
            interface_index: AtomicU32::new(0),
            neighbour: None,
            another: AtomicU8::new(0),
        }
    }

    fn monitor(&self) -> &'static SleepMonitor {
        recover(&self.sleeps).monitor()
    }

    /// Runs `f` on the clock, then publishes the time it now gives and
    /// its status.
    fn with<R>(&self, f: impl FnOnce(&mut OrdinaryClock) -> R) -> R {
        self.with_at(local_now_ns, f)
    }

    /// Reports a message whose departure was timed in software, and counts
    /// how; gives what must follow. Every such departure is reported here.
    fn left(&self, report: Sent, departure: Departure) -> Vec<Transmit> {
        // A Sync's Follow_Up must go however it was timed (IEEE 1588-2019
        // 7.3.8.3), and so must a Pdelay_Resp's, which its requester waits
        // for. A Delay_Req's or Pdelay_Req's measurement comes round again.
        let must_go = matches!(report, Sent::Sync(_) | Sent::PdelayResp(_));
        if matches!(departure, Departure::Missed(..)) && !must_go {
            self.departures.note_dropped();
            return Vec::new();
        }
        self.departures.note(departure);
        self.with(|clock| match departure {
            Departure::Kernel(at) => clock.sent_stamped(report, at),
            Departure::Between(before, after) | Departure::Missed(before, after) => {
                clock.sent_between(report, before, after)
            }
        })
    }

    /// As [`Shared::with`], but first, if the machine slept since the last
    /// pass, tells the clock so ([`OrdinaryClock::resumed`]) at local time
    /// `now()`. Whichever thread runs first after a wake notices, before it
    /// hands the clock anything, and the stale time is withdrawn from the
    /// snapshots by the end of that pass.
    fn with_at<R>(&self, now: impl FnOnce() -> i64, f: impl FnOnce(&mut OrdinaryClock) -> R) -> R {
        self.pass(now, None, f)
            .expect("a pass not for a message always runs")
    }

    /// As [`Shared::hear_message`], for what `f` does.
    #[cfg(test)]
    fn with_message<R>(
        &self,
        place: impl Into<Place>,
        f: impl FnOnce(&mut OrdinaryClock) -> R,
    ) -> Option<R> {
        self.pass(local_now_ns, Some(place.into()), f)
    }

    /// A message as a socket's thread hands it on: what it is answered with,
    /// and the Sync measured by it, for the servo of the network card's clock.
    /// `None`, and not handed on, if the machine slept since it was queued as far
    /// as can be told (this pass noticed the sleep, or an earlier one did and the
    /// port's socket has not been drained yet).
    fn hear_message(
        &self,
        now: impl FnOnce() -> i64,
        place: impl Into<Place>,
        message: &[u8],
        arrival_ns: i64,
        source: Option<SocketAddrV4>,
    ) -> Option<(Vec<Transmit>, Option<crate::follower::SyncMeasurement>)> {
        self.pass(now, Some(place.into()), |clock| {
            let replies = clock.handle_datagram_from(message, arrival_ns, source);
            (replies, clock.take_sync_measurement())
        })
    }

    fn pass<R>(
        &self,
        now: impl FnOnce() -> i64,
        place: Option<Place>,
        f: impl FnOnce(&mut OrdinaryClock) -> R,
    ) -> Option<R> {
        let mut clock = recover(&self.clock);
        let recording = {
            let mut sleeps = recover(&self.sleeps);
            let told = sleeps.check();
            if let Some(slept) = told {
                clock.resumed(now(), slept);
                for drain in &self.drain {
                    drain.store(true, Ordering::SeqCst);
                }
            }
            self.acked.store(sleeps.seen(), Ordering::SeqCst);
            // A sleep another thread is recording this moment: not told
            // yet (the next pass tells it), but this message may be from
            // before it, so it is not handed to the clock.
            told.is_none() && sleeps.recording()
        };
        let stale =
            place.is_some_and(|place| recording || self.drain[place.0].load(Ordering::SeqCst));
        let result = (!stale).then(|| f(&mut clock));
        let mut status = clock.status();
        if let Some(hardware) = &self.hardware {
            let gives = status.role == Role::Follower && status.step_held.is_none();
            if !gives || clock.clock().is_none() {
                hardware.no_time();
            }
        }
        let model = match &self.hardware {
            Some(hardware) if status.role == Role::Follower => {
                hardware.media_model(clock.clock(), local_now_ns())
            }
            _ => clock.clock(),
        };
        // Still under the lock, so writes to the snapshots take turns.
        self.model.write(ClockModel::to_words(model));
        status.resumes = self.acked.load(Ordering::SeqCst);
        self.jitter
            .store(status.follower.jitter_ns.to_bits(), Ordering::Relaxed);
        let snapshot = StatusSnapshot::of(&status, self.domain);
        let since = locked_since(
            self.status.try_read().map(StatusSnapshot::from_words),
            snapshot,
            self.locked_since.load(Ordering::Relaxed),
            local_now_ns,
        );
        self.locked_since.store(since, Ordering::Relaxed);
        let status = snapshot.to_words();
        // Written only when it changes, so that a reader finds it being
        // written as seldom as can be. Nothing else writes it, and the
        // lock is held, so a read here finds no write under way.
        if self.status.try_read() != Some(status) {
            self.status.write(status);
        }
        let quality = [quality_word(clock.status().grandmaster_quality)];
        if self.quality.try_read() != Some(quality) {
            self.quality.write(quality);
        }
        result
    }

    /// Whether `message` is one of this clock's own, heard back (its
    /// sourcePortIdentity's clock is this one's).
    fn is_own(&self, message: &[u8]) -> bool {
        message.get(20..28).is_some_and(|clock| {
            u64::from_be_bytes(clock.try_into().expect("eight bytes"))
                == self.own_clock.load(Ordering::Relaxed)
        })
    }

    /// For a receiving thread before it reads: discards what is queued on
    /// `socket` if a sleep asked for it.
    fn drain_if_asked(&self, place: impl Into<Place>, socket: &UdpSocket) {
        if self.drain[place.into().0].swap(false, Ordering::SeqCst) {
            self.discarded
                .fetch_add(drain_queued(socket), Ordering::Relaxed);
        }
    }
}

impl ClockSource for PtpService {
    fn clock(&self) -> Option<ClockModel> {
        PtpService::clock(self)
    }

    fn try_clock(&self) -> Option<Option<ClockModel>> {
        PtpService::try_clock(self)
    }
}

/// A PTP clock on one interface. Stops when dropped.
pub struct PtpService {
    clock: Arc<Shared>,
    stop: Arc<AtomicBool>,
    kernel_timestamps: bool,
    domain: u8,
    /// The address it was started on, whether it was started to lead
    /// ([`Serve::Prefer`]), and when (local time).
    interface: Ipv4Addr,
    asked_to_lead: bool,
    started_ns: i64,
    /// See [`PtpConfig::on_link_only`]: a [`LeadingPort`] keeps to it too.
    on_link_only: bool,
    /// See [`Plan::refused`].
    refused: Option<NotServing>,
    link: LinkKind,
    /// Whether its interface is away now, and times its groups were joined
    /// again after it came back (see [`crate::link`]).
    away: Arc<AtomicBool>,
    rejoins: Arc<AtomicU64>,
    /// Its sockets' sending interface set again after it came back.
    resets: Arc<Resets>,
    /// See [`PtpService::identity_is_for_this_run_only`].
    identity_this_run_only: bool,
    /// The hold on this clock's lasting identity, so that no other program
    /// on this machine takes it while this one runs.
    identity_claim: Option<identity_claim::Claim>,
    /// See [`PtpService::dscp_warning`].
    dscp_warning: Option<String>,
    /// See [`Sockets::marking_lost`].
    marking_lost: Arc<AtomicBool>,
    /// See [`PtpService::on_link_warning`].
    on_link_warning: Option<String>,
    /// See [`PtpService::advertised`].
    advertised: Option<Advertised>,
    /// The sockets of a clock that follows by address.
    by_address: Option<Arc<ByAddress>>,
    /// Its ports in other networks: [`PtpService::lead_on`].
    leads: Arc<leading::Leads>,
}

/// How a clock describes itself to the best timeTransmitter clock algorithm when it
/// serves (IEEE 1588-2019 9.3.4 compares priority1, then the quality, then
/// priority2, then the identity): what [`PtpService::advertised`] gives.
/// More fields may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Advertised {
    /// priority1; lower wins.
    pub priority1: u8,
    /// priority2; lower wins, after the quality.
    pub priority2: u8,
    /// clockClass, clockAccuracy, offsetScaledLogVariance and timeSource.
    pub quality: ClockQuality,
}

/// How PTP event messages are timestamped on arrival; with
/// [`Timestamping::Hardware`] on departure too. Otherwise departures are
/// stamped by the kernel where it does (Linux, with most drivers), else
/// taken as the middle of the send call: [`PtpService::departure_stamps`]
/// says how many of each. More kinds may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Timestamping {
    /// The receiving thread reads the clock as the message is read: the
    /// stamp carries the thread's wake-up delay.
    Software,
    /// The kernel stamps each message as it takes it in from the network
    /// card (`SO_TIMESTAMPNS` on Linux and macOS): free of the thread's
    /// delay, not of the network card's and the driver's.
    Kernel,
    /// The network card stamps event messages both ways on its own clock
    /// (its PTP hardware clock), and the stamps are brought onto the local
    /// clock ([`crate::timestamping`]): free of the driver's delays too.
    Hardware,
}

/// What a host shows of this machine's PTP clock, and what an Anyway Route
/// engine reports as its clock property: the role, the clock followed,
/// how close and how steady, how timed. More fields may come.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ClockProperty {
    /// What the clock is doing.
    pub role: Role,
    /// This clock's identity.
    pub identity: ClockIdentity,
    /// The last Announce of the leader followed (its grandmaster's
    /// identity, priorities, quality and steps removed); `None` when not
    /// following.
    pub leader: Option<Announce>,
    /// The port of the leader followed.
    pub leader_port: Option<PortIdentity>,
    /// How far the last Sync taken was from the time followed, ns
    /// ([`ClockStatus::offset_ns`]).
    pub offset_ns: Option<i64>,
    /// The one-way network delay to the leader, ns.
    pub path_delay_ns: Option<i64>,
    /// The scatter of Sync arrivals around the time followed, ns RMS.
    pub jitter_ns: Option<f64>,
    /// How steady this machine's clock is, as measured
    /// ([`crate::ordinary_clock::Steadiness`]).
    pub steadiness: Steadiness,
    /// How arrivals are timestamped.
    pub timestamping: Timestamping,
    /// What it announces when it serves, as [`PtpService::advertised`].
    pub advertised: Option<Advertised>,
}

impl Advertised {
    /// What a clock run as `config` announces, or `None` when it never
    /// serves (follow-only, by its configuration or its profile).
    fn of(config: &ClockConfig) -> Option<Advertised> {
        (config.leader_capable && !config.profile.follow_only()).then_some(Advertised {
            priority1: config.priority1,
            priority2: config.priority2,
            quality: config.quality,
        })
    }
}

/// Whether a clock asked to `serve` on a link of kind `link` takes its
/// identity from the network card: every one that may serve, in any mode.
/// One that only follows is never named and takes one for its run, so
/// that it does not hold a card's identity another program serving from
/// the same card would then lose.
fn takes_card_identity(serve: Serve, link: LinkKind) -> bool {
    refusal(serve, link).is_none()
}

/// This clock's identity on the network: the one `given`, else, when
/// `from_card` (the clock may serve), a lasting one (from `card`, see
/// [`net::clock_card_address`]: the network card's hardware address, or
/// on a Mac's link that is not wired one made from the machine's hardware
/// UUID and the interface's name), shared out between the programs on
/// this machine by [`identity_claim::claim_in`] with `dir` for its lock
/// files, else one unique to this run: both ELIs on the Administrator CID
/// 3A-A3-F8, the lasting one hashed from the card and `domain`, the other
/// with 40 random bits ([`anyway_conformance::identity`]). With it, whether a lasting one
/// was wanted and could not be had, so that the one unique to this run
/// stands in for it, and the claim that keeps the lasting one this
/// program's alone while the claim lives.
fn identity_for(
    given: Option<ClockIdentity>,
    from_card: bool,
    card: impl FnOnce() -> Option<[u8; 6]>,
    domain: u8,
    dir: &std::path::Path,
) -> (PortIdentity, bool, Option<identity_claim::Claim>) {
    let (lasting, claim) = match given {
        None if from_card => card()
            .and_then(|mac| {
                identity_claim::claim_in(dir, mac, domain, identity_claim::install_key().0)
            })
            .unzip(),
        _ => (None, None),
    };
    let stands_in = given.is_none() && from_card && lasting.is_none();
    let clock = given.or(lasting).unwrap_or_else(run_identity);
    (PortIdentity { clock, port: 1 }, stands_in, claim)
}

/// Answers programs on this computer as [`PtpService::answer_management_here`]
/// does while no clock runs, for a host that waits for its network interface:
/// it names itself as its own parent, so nobody is followed.
pub struct Standby(OrdinaryClock);

impl Standby {
    /// Answers as the clock `identity`.
    pub fn new(identity: ClockIdentity) -> Standby {
        let port = PortIdentity {
            clock: identity,
            port: 1,
        };
        let config = ClockConfig::follow_only(0, port);
        Standby(OrdinaryClock::new(config, ClockModel::fixed(0, 0)))
    }

    /// The identity it answers as.
    pub fn identity(&self) -> ClockIdentity {
        self.0.identity().clock
    }

    /// The answer to one management message; `None` when it is no question.
    pub fn answer(&self, request: &[u8]) -> Option<Vec<u8>> {
        self.0.answer_here(request, false, 0)
    }
}

/// A port identity as the ten octets a message carries.
fn port_octets(port: PortIdentity) -> [u8; 10] {
    let mut octets = [0; 10];
    octets[..8].copy_from_slice(&port.clock.0);
    octets[8..].copy_from_slice(&port.port.to_be_bytes());
    octets
}

/// The port identity in those octets.
fn port_of_octets(octets: [u8; 10]) -> PortIdentity {
    let [clock @ .., high, low] = octets;
    PortIdentity {
        clock: ClockIdentity(clock),
        port: u16::from_be_bytes([high, low]),
    }
}

/// For how long a Sync that was passed over in setting the card's clock is
/// told of: 5 s, over twice the slowest Sync interval AES67 allows.
const DISAGREE_NS: i64 = 5_000_000_000;

/// [`PtpService::holds_card_clock`].
fn holds_card_clock(card: &HardwareStatus, status: &ClockStatus) -> bool {
    card.steering
        && card.held
        && !card.fallen_back
        && !card.failing
        && status.role == Role::Follower
        && status.locked()
        && status.step_held.is_none()
}

/// [`PtpService::allow_list_warning`]'s text for `list`.
fn old_form_warning(list: &AllowedGrandmasters) -> Option<String> {
    let old: Vec<String> = list.old_form().map(|id| id.to_string()).collect();
    (!old.is_empty()).then(|| {
        format!(
            "the grandmaster allow-list names {} in the old form (FF-FE in the middle). \
             Anyway clocks have new identities since 0.1.0-beta.9, so if one of these is an \
             Anyway clock it is now refused, and a clock that refuses its leader may serve \
             beside it: read that clock's identity again and list the new one. Another \
             maker's clock keeps its identity",
            old.join(", ")
        )
    })
}

/// An identity unique to this run: an ELI on the Administrator CID
/// 3A-A3-F8 with 40 bits from the system's random source (or, should it
/// give none, its hasher's seeds), locally
/// administered and never a group address, so it cannot pass for a
/// vendor's.
pub fn run_identity() -> ClockIdentity {
    let bits = identity_claim::system_random().unwrap_or_else(|| {
        let seeds = RandomState::new().build_hasher().finish().to_be_bytes();
        [seeds[0], seeds[1], seeds[2], seeds[3], seeds[4]]
    });
    let id = anyway_conformance::identity::from_random(
        anyway_conformance::identity::AdministratorCid::Cid3aa3f8,
        bits,
    );
    ClockIdentity(id.0)
}

/// What a PTP message must have come by to be heard. Always: the
/// interface the service runs on, by the system's index (Linux and macOS
/// say it; Windows does not, and there it is not checked). With
/// `on_link_only` ([`PtpConfig::on_link_only`]), also: from an address on
/// one of the subnets of the addresses that interface holds now (read
/// again at most once a second), or a link-local one (169.254/16), as a
/// device with no DHCP server takes; while the interface holds no address,
/// only a link-local one. The interface check is skipped where the system
/// does not say the interface, the on-link one where it does not say the
/// source.
///
/// An interface made again (a USB adapter or dock plugged in again, a
/// bridge or VLAN rebuilt) may come back under another index: the
/// interface is looked up again by its address when it comes back, and
/// when a message comes in on another index (at most once a second);
/// one found under another index is taken. While it cannot be found, the
/// interface check is not made (fail open), and what it lets through is
/// counted ([`ClockStatus::arrivals_unchecked`]).
#[derive(Debug, Clone)]
struct Arrivals {
    interface: Ipv4Addr,
    index: Option<u32>,
    on_link_only: bool,
    /// The interface's addresses and netmasks, and when last read.
    subnets: Vec<(Ipv4Addr, Ipv4Addr)>,
    read_at_ns: Option<i64>,
    /// How the interface's index is found from its address, given the one
    /// that held it before ([`crate::link::interface_index`]).
    lookup: fn(Ipv4Addr, Option<u32>) -> Option<u32>,
    /// When it was last looked up again, whether it was found, and
    /// whether it is to be looked up at the next message from another
    /// index whenever that was (the link came back).
    looked_up_at: Option<i64>,
    unknown: bool,
    relook: bool,
}

impl Default for Arrivals {
    fn default() -> Self {
        Arrivals {
            interface: Ipv4Addr::UNSPECIFIED,
            index: None,
            on_link_only: false,
            subnets: Vec::new(),
            read_at_ns: None,
            lookup: crate::link::interface_index,
            looked_up_at: None,
            unknown: false,
            relook: false,
        }
    }
}

/// What [`Arrivals::hear`] decides of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heard {
    Yes,
    /// Heard, the interface not checked: it could not be found.
    Unchecked,
    OtherInterface,
    OffLink,
}

impl Arrivals {
    /// For the service on `interface`.
    fn on(interface: Ipv4Addr, on_link_only: bool) -> Self {
        let mut arrivals = Arrivals {
            interface,
            on_link_only,
            ..Arrivals::default()
        };
        arrivals.index = (arrivals.lookup)(interface, None);
        arrivals.refresh(local_now_ns());
        arrivals
    }

    /// The link came back, or the address is on another interface: that is
    /// looked up now, and again at the next message from another index.
    fn link_back(&mut self, now_ns: i64) {
        self.relook = true;
        if let Some(index) = (self.lookup)(self.interface, None) {
            self.index = Some(index);
            self.unknown = false;
            self.read_at_ns = None;
            self.refresh(now_ns);
        }
    }

    /// Whether a message that came in on interface `on` at `now_ns`, as
    /// `addressing` says, is heard; looks the interface up again first
    /// if it came in on another index (see [`Arrivals`]).
    fn hear(&mut self, addressing: net::Addressing, on: Option<u32>, now_ns: i64) -> Heard {
        let other = matches!((self.index, on), (Some(index), Some(on)) if index != on);
        if other {
            let due = self.relook
                || self
                    .looked_up_at
                    .is_none_or(|at| now_ns.saturating_sub(at) >= 1_000_000_000);
            if due {
                self.relook = false;
                self.looked_up_at = Some(now_ns);
                match (self.lookup)(self.interface, self.index) {
                    Some(index) => {
                        self.unknown = false;
                        if Some(index) != self.index {
                            self.index = Some(index);
                            self.read_at_ns = None;
                            self.refresh(now_ns);
                        }
                    }
                    None => self.unknown = true,
                }
            }
        }
        let (same_interface, on_link) = self.check(addressing, on);
        match (on_link, same_interface, self.unknown) {
            (false, _, _) => Heard::OffLink,
            (true, true, _) => Heard::Yes,
            (true, false, true) => Heard::Unchecked,
            (true, false, false) => Heard::OtherInterface,
        }
    }

    /// Reads the interface's addresses again if on-link checking is on
    /// and they were last read over a second ago.
    fn refresh(&mut self, now_ns: i64) {
        let (true, Some(index)) = (self.on_link_only, self.index) else {
            return;
        };
        if self
            .read_at_ns
            .is_some_and(|at| now_ns.saturating_sub(at) < 1_000_000_000)
        {
            return;
        }
        self.subnets = net::interface_addresses(index);
        self.read_at_ns = Some(now_ns);
    }

    /// A warning when on-link checking is on and every address the
    /// interface holds has netmask 0.0.0.0: such an address gives no
    /// subnet, so only link-local sources are heard (see `check`).
    fn unmasked_warning(&self) -> Option<String> {
        let unmasked = self.on_link_only
            && self.index.is_some()
            && !self.subnets.is_empty()
            && self.subnets.iter().all(|(_, mask)| mask.is_unspecified());
        unmasked.then(|| {
            format!(
                "on-link only: every address of the interface at {} has netmask \
                 0.0.0.0, which says nothing of the link; only link-local sources \
                 (169.254/16) are heard",
                self.interface
            )
        })
    }

    /// Whether a message that came in on interface `on`, as `addressing`
    /// says, is heard.
    #[cfg(test)]
    fn admit(&self, addressing: net::Addressing, on: Option<u32>) -> bool {
        let (same_interface, on_link) = self.check(addressing, on);
        same_interface && on_link
    }

    /// Whether a message that came in on interface `on`, as `addressing`
    /// says, came in on the service's interface, and whether from on its
    /// link where that is asked.
    fn check(&self, addressing: net::Addressing, on: Option<u32>) -> (bool, bool) {
        let same_interface = match (self.index, on) {
            (Some(index), Some(on)) => index == on,
            _ => true,
        };
        let on_link = match addressing.source {
            // With no address on the interface (as during DHCP), only
            // link-local sources.
            // An address whose netmask is 0.0.0.0 says nothing of the link
            // (every address would match it): it is passed over, as the
            // mDNS subnet check does. An interface holding only such
            // addresses is treated as holding none: link-local sources
            // alone (security review 2 part 3, F-31).
            Some(source) if self.on_link_only && self.index.is_some() => {
                let source = *source.ip();
                source.is_link_local()
                    || self
                        .subnets
                        .iter()
                        .filter(|(_, mask)| !mask.is_unspecified())
                        .any(|&(address, mask)| {
                            let mask = u32::from(mask);
                            u32::from(address) & mask == u32::from(source) & mask
                        })
            }
            _ => true,
        };
        (same_interface, on_link)
    }
}

/// Where the reply to `message` must go when not to the group: the sender
/// of a Delay_Req that was sent to this machine's own address (a hybrid
/// follower, which asks by unicast and expects its answer so), at
/// `general_port`, and the sender of any management request, at the UDP
/// port it sent from. A Delay_Req sent to the group, or one whose
/// destination the system did not say, is answered to the group, as
/// before.
fn reply_to(
    message: &[u8],
    addressing: net::Addressing,
    general_port: u16,
) -> Option<SocketAddrV4> {
    let kind = message.first().map(|byte| byte & 0x0f);
    match (kind, addressing.destination, addressing.source) {
        // A Delay_Req is answered in its own mode (IEEE 1588-2019 9.5.12).
        // Its Delay_Resp is addressed to a clock: to the general port
        // (1588-2008 D.2; 2019 C.2).
        (Some(ptp::DELAY_REQ), Some(to), Some(from)) if !to.is_multicast() => {
            Some(SocketAddrV4::new(*from.ip(), general_port))
        }
        // A management request is answered by unicast whatever its mode,
        // so that one multicast GET cannot set every clock answering to
        // the group (SMPTE ER 1009:2023 5.8, 5.9). IEEE 1588-2008 15.3
        // sets no addressing for replies and 1588-2019 15.2 lets a
        // response use other addressing than its request, so this is no
        // departure from either. The answer goes to the UDP port the
        // request came from, not to 320: a manager need not hold the
        // general port (1588-2008 D.2; 2019 C.2). With its source, or
        // its source port, unknown it gets no answer ([`Sockets::send`]).
        (Some(ptp::MANAGEMENT), _, Some(from)) if from.port() != 0 => Some(from),
        _ => None,
    }
}

/// `unicastFlag` (flagField octet 0 bit 2; IEEE 1588-2019 13.3.2.8) as
/// this program holds `flagField`, a big-endian `u16`.
const UNICAST_FLAG: u16 = 0x0400;

/// A message about to go to one address: a Delay_Resp or a management
/// answer gets the unicast flag; anything else is as it was.
fn to_unicast(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.len() >= ptp::HEADER_LEN
        && matches!(bytes[0] & 0x0f, ptp::DELAY_RESP | ptp::MANAGEMENT)
    {
        bytes[6] |= (UNICAST_FLAG >> 8) as u8;
    }
    bytes
}

/// Sets up a PTP socket to send on `interface`: multicast with the
/// network's time to live, and unicast (replies to hybrid followers) with
/// a time to live of 1, so that PTP stays on its link and a forged
/// Delay_Req cannot make this machine send beyond it.
fn configure_socket(
    socket: &UdpSocket,
    interface: Ipv4Addr,
    network: Network,
) -> io::Result<Option<String>> {
    let socket = SockRef::from(socket);
    let warning = net::configure_sending(&socket, interface, network.ttl, net::DSCP_CLOCK)?;
    socket.set_ttl_v4(1)?;
    Ok(warning)
}

/// Sets up both PTP sockets, the event one first, to send on `interface`
/// ([`configure_socket`]): the one way it is done, when the service starts
/// and again when its interface comes back or its address has moved.
///
/// The event socket is held to no interface then: see [`hold_while`].
fn configure_sockets(
    sockets: [&UdpSocket; 2],
    interface: Ipv4Addr,
    network: Network,
) -> io::Result<Option<String>> {
    let event = SockRef::from(sockets[0]);
    // Held to another interface, it is refused this one to send by.
    net::let_go_of_interface(&event);
    let mut warning = None;
    for socket in sockets {
        let this = configure_socket(socket, interface, network)?;
        warning = warning.or(this);
    }
    Ok(warning)
}

/// The event socket of a service, held to its interface while it serves,
/// where the system lets it ([`net::hold_to_interface`]).
///
/// Of two services that serve in two networks, the one started last is
/// given what is sent to either's address otherwise, and the followers of
/// the other that ask by unicast get no answer. One that does not serve has
/// no use for what is asked, and held it would take it from a server beside
/// it on the same interface, ptp4l say. Nor is one held that serves while
/// another PTP program runs on the computer ([`crate::ptp_neighbour`]), or
/// may, for all the system says: it would take from that one what it is
/// given now. (Ours does not hear it if it is ptp4l, which keeps its
/// multicast from its own computer.)
///
/// Not the general socket, whose replies would not reach a program on this
/// computer that asks from another interface's address (measured on Linux
/// 7.2). What the event socket sends goes to a group only, by that
/// interface as it is.
///
/// Whether it is as wanted now: false where the interface was not found (to
/// be tried again), so that the caller does not take it for held.
fn hold_while(wanted: bool, event: &UdpSocket, interface: Ipv4Addr) -> bool {
    let event = SockRef::from(event);
    if !wanted {
        net::let_go_of_interface(&event);
        true
    } else if let Some(index) = crate::link::interface_index(interface, None) {
        net::hold_to_interface(&event, index);
        true
    } else {
        false
    }
}

/// Setting the sockets' sending interface again after the interface came
/// back: the tries and those that failed, and, for a test, how many more
/// are to fail and how much faster the waits run.
#[derive(Debug, Default)]
struct Resets {
    attempts: AtomicU64,
    failures: AtomicU64,
    fail_for_test: AtomicU32,
    scale_for_test: AtomicU32,
}

impl Resets {
    /// Sets `sockets`' sending interface again, unless a test says this
    /// try fails.
    fn set_again(&self, sockets: &Sockets, interface: Ipv4Addr) -> io::Result<()> {
        let mut left = self.fail_for_test.load(Ordering::SeqCst);
        while left > 0 {
            match self.fail_for_test.compare_exchange_weak(
                left,
                left - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    return Err(io::Error::from_raw_os_error(
                        crate::link::ADDRESS_NOT_AVAILABLE,
                    ))
                }
                Err(now) => left = now,
            }
        }
        configure_sockets(
            [&sockets.event, &sockets.general],
            interface,
            sockets.network,
        )
        .map(|_| ())
    }
}

struct Sockets {
    event: UdpSocket,
    general: UdpSocket,
    network: Network,
    /// When set, the event socket's departures are stamped by the card.
    hardware: Option<Arc<Hardware>>,
    /// Held over each send on the general socket: a management answer
    /// changes that socket's DSCP marking for its own send
    /// ([`Sockets::send_general`]), and no other message may leave in
    /// between.
    general_marking: Mutex<()>,
    /// The sockets at the interface's own address, of a clock that serves
    /// by address: what goes to one of its clients leaves by them.
    by_address: Option<Arc<ByAddress>>,
    /// The general socket's clock marking could not be put back after a
    /// best-effort send, so clock messages on it leave at DSCP 0 until
    /// it can ([`lowered_send`]; said by [`PtpService::dscp_warning`]).
    marking_lost: Arc<AtomicBool>,
}

impl Sockets {
    /// Sends messages, reporting departure times, until nothing more
    /// follows. With `reply_to`, the general messages among `transmits`
    /// (the replies to one received message) go to that address and port
    /// alone; everything else, and what follows, to the group.
    fn send(&self, clock: &Shared, transmits: Vec<Transmit>, mut reply_to: Option<SocketAddrV4>) {
        let mut pending = transmits;
        while !pending.is_empty() {
            let mut next = Vec::new();
            for transmit in pending {
                if let (Some(_), Some(by_address)) = (transmit.to, &self.by_address) {
                    next.extend(by_address.send_to_one(clock, transmit));
                    continue;
                }
                let (socket, port) = match transmit.port {
                    Port::Event => (&self.event, self.network.event_port),
                    Port::General => (&self.general, self.network.general_port),
                };
                let (to, bytes) = match (transmit.port, reply_to) {
                    (Port::General, Some(address)) => (address, to_unicast(transmit.bytes)),
                    // A management answer goes to its asker or nowhere.
                    _ if transmit.bytes.first().map(|b| b & 0x0f) == Some(ptp::MANAGEMENT) => {
                        continue
                    }
                    _ => {
                        let group = match transmit.group {
                            Group::PeerDelay => self.network.pdelay_group,
                            _ => self.network.group,
                        };
                        (SocketAddrV4::new(group, port), transmit.bytes)
                    }
                };
                let hardware = self
                    .hardware
                    .as_ref()
                    .filter(|_| transmit.port == Port::Event);
                if let Some(hardware) = hardware {
                    // Every send on this socket is numbered by the kernel,
                    // so they are made one at a time, under the lock.
                    let mut keys = recover(&hardware.keys);
                    let (sent, before, after) =
                        clock.departures.time(|| socket.send_to(&bytes, to));
                    clock.unsent.note(Port::Event, sent.is_ok());
                    if sent.is_err() {
                        continue;
                    }
                    let kind = bytes.first().map_or(0, |b| b & 0x0f);
                    let sequence = bytes
                        .get(30..32)
                        .map_or(0, |b| u16::from_be_bytes([b[0], b[1]]));
                    let key = keys.sent(kind, sequence, transmit.report.is_some());
                    let Some(report) = transmit.report else {
                        hardware.drain(socket, &mut keys);
                        continue;
                    };
                    // A Delay_Req to a leader on this machine, whose Syncs
                    // are timed in software (heard back over loopback), is
                    // timed in software too, so that both ways are on one
                    // clock; so are a Pdelay_Req to a peer on this machine
                    // and a Pdelay_Resp to a requester on it.
                    let to_local_leader = !matches!(report, Sent::Sync(_))
                        && hardware.any_local_source(after)
                        && clock
                            .with(|clock| clock.counterpart(report))
                            .is_some_and(|other| {
                                hardware.is_local_source(port_octets(other), after)
                            });
                    match hardware.departure_time(socket, &mut keys, key, before, to_local_leader) {
                        DepartureTime::Card(left) => {
                            clock.departures.note_card();
                            next.extend(clock.with(|clock| clock.sent(report, left)))
                        }
                        DepartureTime::Software(wall) => {
                            next.extend(clock.left(report, software_departure(wall, before, after)))
                        }
                        // Not by the kernel's stamp for what can be asked
                        // again: the card's and the kernel's are not to be
                        // mixed in one filter.
                        DepartureTime::Missed(wall) => {
                            let departure = match report {
                                Sent::Sync(_) | Sent::PdelayResp(_) => {
                                    software_departure(wall, before, after)
                                }
                                _ => Departure::Missed(before, after),
                            };
                            next.extend(clock.left(report, departure))
                        }
                    }
                    continue;
                }
                if transmit.port == Port::General {
                    // Not timed.
                    let sent = self.send_general(&bytes, to);
                    if reply_to.is_none() {
                        clock.unsent.note(Port::General, sent.is_ok());
                    }
                    continue;
                }
                let sent = clock.departures.send(socket, || socket.send_to(&bytes, to));
                clock.unsent.note(Port::Event, sent.is_ok());
                if let (Ok(departure), Some(report)) = (sent, transmit.report) {
                    next.extend(clock.left(report, departure));
                }
            }
            pending = next;
            reply_to = None;
        }
    }
}

/// A departure on a socket the card stamps, timed in software: by the
/// kernel's stamp (wall clock), if it came, of a send between these local
/// times.
fn software_departure(wall_ns: Option<i64>, before: i64, after: i64) -> Departure {
    #[cfg(target_os = "linux")]
    if let Some(left) =
        wall_ns.and_then(|wall| crate::timestamping::departures::to_local(wall, before))
    {
        return Departure::Kernel(left);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = wall_ns;
    Departure::Between(before, after)
}

/// Whether a general message of this type is of AES67-2023 Table 1's
/// clock class. Named one by one: a type not named here (management,
/// signalling, one this engine does not know) is best effort.
fn clock_class(message_type: u8) -> bool {
    matches!(
        message_type,
        ptp::ANNOUNCE | ptp::FOLLOW_UP | ptp::DELAY_RESP | ptp::PDELAY_RESP_FOLLOW_UP
    )
}

/// Sends one general message with `send`, at the socket's clock marking
/// when `clock` and best effort (DSCP 0) otherwise, the marking put back
/// after. `set_tos` sets the socket's TOS byte. A marking that cannot be
/// put back is recorded in `lost`, and tried again before each later
/// send, so that clock messages do not go on leaving at 0 unsaid. (A
/// system that refuses the marking altogether refuses the lowering too:
/// nothing changes there and nothing is recorded; see
/// [`PtpService::dscp_warning`].)
fn marked_send(
    clock: bool,
    lost: &AtomicBool,
    set_tos: impl Fn(u32) -> io::Result<()>,
    send: impl FnOnce() -> io::Result<usize>,
) -> io::Result<usize> {
    let clock_tos = u32::from(net::DSCP_CLOCK) << 2;
    if lost.load(Ordering::Relaxed) && set_tos(clock_tos).is_ok() {
        lost.store(false, Ordering::Relaxed);
    }
    if clock {
        return send();
    }
    let lowered = set_tos(0).is_ok();
    let sent = send();
    if lowered && set_tos(clock_tos).is_err() {
        lost.store(true, Ordering::Relaxed);
    }
    sent
}

/// [`PtpService::dscp_warning`] when the marking was lost while running.
const MARKING_LOST: &str = "the PTP general socket's DSCP marking could not be put back after a \
    best-effort message: Announce, Follow_Up and Delay_Resp leave at DSCP 0 until it can be \
    (tried again at each send)";

impl Sockets {
    /// Sends a general message, marked as AES67-2023 clause 6.2, Table 1
    /// classes it: Announce, Follow_Up, Delay_Resp and
    /// Pdelay_Resp_Follow_Up are of the clock class and go at the
    /// socket's own marking ([`net::DSCP_CLOCK`], EF); every other PTP
    /// message (a management answer today; a signalling message if one
    /// is ever sent) is best effort and goes at
    /// DSCP 0, the socket's marking put back after it. ST 2059-2 clause
    /// 6.9 asks the same or lower than an event message's of any general
    /// one, which both are. One send at a time, so that no clock-class
    /// message leaves while the marking is 0. A marking the system
    /// refuses is left as it is (see [`PtpService::dscp_warning`]).
    fn send_general(&self, bytes: &[u8], to: SocketAddrV4) -> io::Result<usize> {
        let _one_at_a_time = recover(&self.general_marking);
        let socket = SockRef::from(&self.general);
        marked_send(
            bytes.first().is_some_and(|b| clock_class(b & 0x0f)),
            &self.marking_lost,
            |tos| socket.set_tos_v4(tos),
            || self.general.send_to(bytes, to),
        )
    }
}

/// What the host knows of UTC, read again now and then for a clock that
/// gives the host's time.
struct HostTime {
    checked: i64,
    utc: net::HostUtc,
}

impl HostTime {
    fn new() -> Self {
        HostTime {
            checked: local_now_ns(),
            utc: net::HostUtc::default(),
        }
    }

    fn check(&mut self, clock: &Shared) {
        if local_now_ns().saturating_sub(self.checked) < SYNC_RECHECK_NS {
            return;
        }
        self.checked = local_now_ns();
        let synchronised = net::system_clock_synchronised();
        let utc = self.utc.read();
        clock.with(|clock| {
            clock.set_known_leap(utc.leap, local_now_ns());
            clock.set_known_utc_offset(utc.offset);
            clock.set_utc_offset_valid(synchronised && utc.offset.is_some())
        });
    }
}

/// Where a receiving thread's replies go, and its next socket.
enum Outgoing {
    /// The sockets on the PTP groups.
    Groups(Arc<Sockets>),
    /// Those bound to the interface's address.
    Address(Arc<ByAddress>),
    /// The same, of a clock that serves by address: replies go as they do
    /// for what the groups' sockets hear.
    Clients(Arc<Sockets>, Arc<ByAddress>),
}

impl Outgoing {
    fn send(&self, clock: &Shared, transmits: Vec<Transmit>, reply_to: Option<SocketAddrV4>) {
        match self {
            Outgoing::Groups(sockets) | Outgoing::Clients(sockets, _) => {
                sockets.send(clock, transmits, reply_to)
            }
            Outgoing::Address(sockets) => sockets.send(clock, transmits, reply_to),
        }
    }

    fn network(&self) -> Network {
        match self {
            Outgoing::Groups(sockets) | Outgoing::Clients(sockets, _) => sockets.network,
            Outgoing::Address(sockets) => sockets.network(),
        }
    }

    /// The sockets at the interface's address, if these are they.
    fn own(&self) -> Option<&ByAddress> {
        match self {
            Outgoing::Groups(_) => None,
            Outgoing::Address(own) | Outgoing::Clients(_, own) => Some(own),
        }
    }

    /// Whether these are the second sockets of a clock on the groups: the
    /// network card's stamps are read on the first only.
    fn beside(&self) -> bool {
        matches!(self, Outgoing::Clients(..))
    }

    /// Whom the clock serves by address, if it does.
    fn reach(&self) -> Option<&by_address::Reach> {
        match self {
            Outgoing::Groups(sockets) => sockets.by_address.as_ref()?.reach(),
            Outgoing::Clients(_, own) | Outgoing::Address(own) => own.reach(),
        }
    }

    /// Which group (0 the primary, 1 the peer delay one) a message was sent
    /// to.
    fn group(&self, addressing: net::Addressing) -> Option<usize> {
        let network = self.network();
        match (self, addressing.destination) {
            (Outgoing::Address(_), _) => None,
            (_, Some(to)) if to == network.group => Some(0),
            (_, Some(to)) if to == network.pdelay_group => Some(1),
            (_, Some(_)) => None,
            (_, None) => Some(0),
        }
    }
}

/// Says which PTP port could not be opened and, when the system refused it,
/// why and what to do. PTP's ports are fixed by the standard and are below
/// 1024, which Linux keeps for root unless the program is given leave.
fn port_error(error: io::Error, port: u16) -> io::Error {
    let message = if error.kind() == io::ErrorKind::PermissionDenied {
        let remedy = if cfg!(target_os = "linux") {
            " Give this program leave to use them, again after each rebuild: \
             sudo setcap cap_net_bind_service+ep <path to this program> \
             (add ,cap_sys_nice before +ep to keep real-time scheduling)."
        } else {
            " Run with the privilege this system asks for to use them."
        };
        format!(
            "PTP needs UDP ports {} and {}, and this system refused port {port}: \
             ports below 1024 are reserved.{remedy}",
            ptp::EVENT_PORT,
            ptp::GENERAL_PORT
        )
    } else {
        format!("could not open PTP port {port}: {error}")
    };
    io::Error::new(error.kind(), message)
}

impl PtpService {
    /// Starts a clock as [`PtpOptions`] say, exactly as it always has: with
    /// `grandmaster`, it may serve at `priority1` on any link, Wi-Fi and
    /// links of unknown kind included. This path is deliberately not gated
    /// by the link, so its existing callers behave as before. For serving
    /// when alone, and refusing Wi-Fi and unknown links, use
    /// [`PtpService::start_with`]. Like a [`PtpConfig`], it writes PTP 2.1
    /// unless [`PtpOptions::ptp_minor_version`] asks for 2.0. Fails with
    /// [`io::ErrorKind::InvalidInput`] for a domain over 127 (reserved).
    pub fn start(interface: Ipv4Addr, options: PtpOptions) -> io::Result<Self> {
        if !PtpProfile::Aes67Media.allows_domain(options.domain) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "domain {} is outside 0 to 127: 128 to 255 are reserved \
                     (IEEE 1588-2019 7.1.4)",
                    options.domain
                ),
            ));
        }
        let (identity, stands_in, claim) = identity_for(
            options.identity,
            options.grandmaster,
            || net::clock_card_address(interface),
            options.domain,
            &std::env::temp_dir(),
        );
        let mut plan = Plan::legacy(&options, identity);
        plan.link = net::link_kind(interface);
        let mut service = Self::launch(interface, plan, PTP_NETWORK, sleep::monitor())?;
        service.identity_this_run_only = stands_in;
        service.identity_claim = claim;
        service.asked_to_lead = options.grandmaster;
        Ok(service)
    }

    /// Starts a clock as `config` says. Whether it may serve is decided
    /// here, once, from [`net::link_kind`] of `interface`: a link that
    /// changes kind later (the address moved to Wi-Fi) is not noticed.
    /// When the link refuses it, it follows, and [`PtpService::status`]
    /// says why in [`ClockStatus::not_serving`]. Fails as
    /// [`PtpService::start`] does, when the PTP ports cannot be opened,
    /// and with [`io::ErrorKind::InvalidInput`] when the profile does not
    /// allow what `config` asks ([`PtpConfig::profile`]).
    pub fn start_with(interface: Ipv4Addr, config: PtpConfig) -> io::Result<Self> {
        Self::start_on(
            interface,
            config,
            PTP_NETWORK,
            net::link_kind(interface),
            sleep::monitor(),
        )
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: starts a clock as
    /// [`PtpService::start_with`] does, but on the group and ports in
    /// `network`, so that two test processes can serve and follow without
    /// the privilege PTP's own ports need. Refuses any interface but
    /// loopback unless the environment sets
    /// `ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK=1`, since a clock serving on a real
    /// network disturbs every PTP device on it. On loopback its multicast
    /// has a time to live of 0, so it never leaves this machine.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn start_for_test(
        interface: Ipv4Addr,
        config: PtpConfig,
        network: TestNetwork,
    ) -> io::Result<Self> {
        let allowed =
            crate::env_alias::var("ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK").is_ok_and(|v| v == "1");
        if !interface.is_loopback() && !allowed {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "a test PTP clock runs on loopback only, not {interface}; \
                     set ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK=1 to allow it"
                ),
            ));
        }
        let link = network.link.unwrap_or_else(|| net::link_kind(interface));
        let network = Network {
            group: network.group,
            pdelay_group: if network.group == ptp::MULTICAST {
                ptp::PDELAY_MULTICAST
            } else {
                network.group
            },
            event_port: network.event_port,
            general_port: network.general_port,
            ttl: if interface.is_loopback() { 0 } else { 1 },
        };
        // A record of sleeps of its own (real sleeps still show in it), so
        // that a sleep one test fakes reaches only its own service and the
        // sessions timed by it, not other tests' in the same process.
        let monitor = Box::leak(Box::new(SleepMonitor::new()));
        Self::start_on(interface, config, network, link, monitor)
    }

    fn start_on(
        interface: Ipv4Addr,
        config: PtpConfig,
        network: Network,
        link: LinkKind,
        monitor: &'static SleepMonitor,
    ) -> io::Result<Self> {
        if let Some(why) =
            profile_refusal(&config).or_else(|| by_address::refusal(&config, interface))
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
        }
        let (identity, stands_in, claim) = identity_for(
            config.identity,
            takes_card_identity(config.serve, link),
            || net::clock_card_address(interface),
            config.domain,
            &std::env::temp_dir(),
        );
        let plan = Plan::new(
            &config,
            link,
            identity,
            net::system_clock_synchronised(),
            net::tai_offset(),
        );
        let mut service = Self::launch(interface, plan, network, monitor)?;
        service.identity_this_run_only = stands_in;
        service.identity_claim = claim;
        service.asked_to_lead = matches!(config.serve, Serve::Prefer { .. });
        Ok(service)
    }

    fn launch(
        interface: Ipv4Addr,
        plan: Plan,
        network: Network,
        monitor: &'static SleepMonitor,
    ) -> io::Result<Self> {
        if !plan.clock.unicast_leaders.is_empty() {
            return by_address::launch_follower(interface, plan, network, monitor);
        }
        // Before the groups' own sockets hold the ports.
        if plan.clock.unicast_serve {
            by_address::ports_are_free(interface, network)?;
        }
        let open = |port| {
            net::open_receiver(network.group, port, interface, false)
                .map_err(|error| port_error(error, port))
        };
        let event = open(network.event_port)?;
        // Listed as one of ours at once, before anything else is set up: a
        // service that looks meanwhile does not take it for a stranger's.
        let neighbour = Neighbour::of(&event);
        let general = open(network.general_port)?;
        // A P2P port hears its peer on the peer delay group too (IEEE
        // 1588-2008 Annex D, Table D.2), on both ports: Pdelay_Req and
        // Pdelay_Resp are event messages, Pdelay_Resp_Follow_Up general.
        let p2p = plan.clock.delay_mechanism() == DelayMechanism::P2P;
        let pdelay_group =
            (p2p && network.pdelay_group != network.group && network.pdelay_group.is_multicast())
                .then_some(network.pdelay_group);
        if let Some(group) = pdelay_group {
            for socket in [&event, &general] {
                net::join_group(&SockRef::from(socket), &group, &interface, &[])?;
            }
        }
        // Messages leave from the sockets bound to the PTP ports, so they
        // carry those ports as their source. Loopback stays on so that
        // other programs on this machine hear them.
        let dscp_warning = configure_sockets([&event, &general], interface, network)?;
        for socket in [&event, &general] {
            // To tell a request sent to this machine alone from one sent
            // to the group; without it, every reply goes to the group.
            // It also says the interface each message came in on.
            net::enable_destination_address(socket);
            // Only the PTP group joined here, not every group another
            // program joined on these ports (Linux; with no interface named
            // too).
            net::set_multicast_all(&SockRef::from(socket), false);
        }
        let arrivals = Arrivals::on(interface, plan.on_link_only);
        let on_link_warning = arrivals.unmasked_warning();
        let tracks_system_sync = plan.tracks_system_sync;
        // Only event messages are timed, but stamping both costs nothing.
        let kernel_timestamps = net::enable_rx_timestamps(&event);
        net::enable_rx_timestamps(&general);
        // The card's stamps for event messages, where it gives them.
        let (hardware, hardware_refusal) = match crate::timestamping::service::start(
            interface,
            &event,
            plan.hardware_timestamps,
            // Every event message must be stamped, not only Syncs, by a
            // clock that may serve (Delay_Req) or uses the peer delay
            // mechanism (Pdelay_Req and Pdelay_Resp).
            (plan.clock.leader_capable && !plan.clock.profile.follow_only()) || p2p,
            plan.steer_card_clock,
        ) {
            Ok(hardware) => (Some(Arc::new(hardware)), None),
            Err(why) if plan.hardware_timestamps == HardwareTimestamps::Required => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("hardware timestamps were required: {}", why.explain()),
                ))
            }
            Err(why) => (None, Some(why)),
        };

        let mut config = plan.clock;
        // Two processes on one card that start in the same instant still
        // number their Announces apart.
        config.sequence_seed = RandomState::new().build_hasher().finish();
        let mut ordinary = OrdinaryClock::new(config, plan.own_time);
        // For CLOCK_DESCRIPTION (management): the port's addresses.
        ordinary.set_port_addresses(interface, net::hardware_address(interface));
        let mut shared = Shared::new_on(ordinary, config.domain, monitor);
        shared.neighbour = neighbour;
        if hardware.is_none() {
            shared.departures.ask(&event);
        }
        shared.hardware = hardware.clone();
        shared.hardware_refusal = hardware_refusal;
        let clock = Arc::new(shared);
        clock
            .interface_index
            .store(arrivals.index.unwrap_or(0), Ordering::Relaxed);
        clock.own_clock.store(
            u64::from_be_bytes(config.identity.clock.0),
            Ordering::Relaxed,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let marking_lost = Arc::new(AtomicBool::new(false));
        let by_address = plan
            .clock
            .unicast_serve
            .then(|| {
                let who = (config.domain, &plan.clock.unicast_clients);
                ByAddress::beside(interface, network, who, marking_lost.clone())
            })
            .transpose()?
            .map(Arc::new);
        if let Some(by_address) = &by_address {
            by_address::tell_now(by_address, &clock);
        }
        let sockets = Arc::new(Sockets {
            by_address: by_address.clone(),
            event: event.try_clone()?,
            general: general.try_clone()?,
            network,
            hardware,
            general_marking: Mutex::new(()),
            marking_lost: marking_lost.clone(),
        });

        spawn_receiver(
            "ptp-event",
            Port::Event,
            event,
            arrivals.clone(),
            &clock,
            Outgoing::Groups(sockets.clone()),
            &stop,
        )?;
        spawn_receiver(
            "ptp-general",
            Port::General,
            general,
            arrivals,
            &clock,
            Outgoing::Groups(sockets.clone()),
            &stop,
        )?;
        if let Some(by_address) = &by_address {
            by_address.receive_beside(&clock, &sockets, &stop)?;
        }
        let away = Arc::new(AtomicBool::new(false));
        let rejoins = Arc::new(AtomicU64::new(0));
        let resets = Arc::new(Resets::default());
        {
            let (clock, sockets, stop) = (clock.clone(), sockets.clone(), stop.clone());
            let (away, rejoins, resets) = (away.clone(), rejoins.clone(), resets.clone());
            std::thread::Builder::new()
                .name("ptp-timer".into())
                .spawn(move || {
                    // On time, so a Sync's departure is stamped close to when it left.
                    crate::realtime::promote_current_thread(125_000_000, 100_000);
                    // Both ports' groups, joined again when the interface
                    // comes back after going away. The clones share the
                    // receiving threads' sockets, so their memberships.
                    let mut groups = vec![
                        (Membership::joined(network.group, interface), &sockets.event),
                        (
                            Membership::joined(network.group, interface),
                            &sockets.general,
                        ),
                    ];
                    if let Some(group) = pdelay_group {
                        groups.push((Membership::joined(group, interface), &sockets.event));
                        groups.push((Membership::joined(group, interface), &sockets.general));
                    }
                    for (membership, _) in &mut groups {
                        *membership = membership.seldom();
                    }
                    // Back, or its address found on another interface (or
                    // on its own made again) without having been missed,
                    // the sockets' sending interface is set again
                    // (`IP_MULTICAST_IF` names the address, and a system
                    // may have let go of the interface it stood for): at
                    // once, then after 1, 2, 4 s, up to every 30 s, until
                    // it works. Away until then.
                    let mut reset_due = false;
                    // Whether the event socket was last held
                    // ([`hold_while`]); a reset lets go of it.
                    let mut held = false;
                    let mut retry = Retry::new();
                    let mut host_time = tracks_system_sync.then(HostTime::new);
                    let mut card_read = local_now_ns();
                    let mut looks = by_address::Looks::new();
                    while !stop.load(Ordering::Relaxed) {
                        // The card's clock read eight times a second, so
                        // that the media clock read from it stays fresh.
                        if let Some(hardware) = &sockets.hardware {
                            if local_now_ns().saturating_sub(card_read) >= 125_000_000 {
                                card_read = local_now_ns();
                                hardware.refresh(card_read);
                            }
                        }
                        if let Some(host_time) = &mut host_time {
                            host_time.check(&clock);
                        }
                        if let Some(by_address) = &sockets.by_address {
                            looks.look_beside(by_address, &clock);
                        }
                        let (due, own) = clock
                            .with(|clock| (clock.poll(local_now_ns()), clock.identity().clock));
                        // A new identity taken after a clash
                        // (`PtpEvent::IdentityRenewed`): its own messages,
                        // heard back, are known by it from now on.
                        clock
                            .own_clock
                            .store(u64::from_be_bytes(own.0), Ordering::Relaxed);
                        sockets.send(&clock, due, None);
                        let now = local_now_ns();
                        for (n, (membership, socket)) in groups.iter_mut().enumerate() {
                            // Two sockets on the primary group come first.
                            let heard = clock.group_heard[n / 2].load(Ordering::Relaxed);
                            if heard != 0 {
                                membership.heard(heard);
                            }
                            let moves = membership.moves();
                            match membership.poll(socket, now) {
                                Some(LinkChange::Gone) => {}
                                None if membership.moves() == moves => {}
                                Some(LinkChange::Back) | None => {
                                    rejoins.fetch_add(1, Ordering::Relaxed);
                                    // It may be back under another index.
                                    clock.link_backs.fetch_add(1, Ordering::Relaxed);
                                    clock.with(|clock| clock.link_came_back(local_now_ns()));
                                    reset_due = true;
                                    retry.reset();
                                }
                            }
                        }
                        let present = groups.iter().all(|(membership, _)| membership.present());
                        if !present {
                            // Also when its address moved and the join on
                            // the other interface was refused.
                            away.store(true, Ordering::SeqCst);
                        }
                        if present && reset_due && retry.due(now) {
                            retry.set_scale(resets.scale_for_test.load(Ordering::Relaxed));
                            resets.attempts.fetch_add(1, Ordering::SeqCst);
                            match resets.set_again(&sockets, interface) {
                                Ok(()) => {
                                    reset_due = false;
                                    held = false;
                                    retry.reset();
                                }
                                Err(_) => {
                                    resets.failures.fetch_add(1, Ordering::SeqCst);
                                    // It cannot send.
                                    away.store(true, Ordering::SeqCst);
                                    retry.tried(now);
                                }
                            }
                        }
                        if present && !reset_due {
                            away.store(false, Ordering::SeqCst);
                        }
                        let (due, serves) =
                            clock.with(|clock| (clock.next_due_ns(), clock.serves()));
                        let alone = clock.another.load(Ordering::Relaxed) == 1;
                        // Held only where the interface was found: else tried again.
                        if present
                            && !reset_due
                            && held != (serves && alone)
                            && hold_while(!held, &sockets.event, interface)
                        {
                            held = !held;
                        }
                        std::thread::sleep(until_next_pass(due, local_now_ns()));
                    }
                })?;
        }
        Ok(PtpService {
            clock,
            stop,
            kernel_timestamps,
            domain: config.domain,
            interface,
            asked_to_lead: false,
            started_ns: local_now_ns(),
            on_link_only: plan.on_link_only,
            refused: plan.refused,
            link: plan.link,
            away,
            rejoins,
            resets,
            identity_this_run_only: false,
            identity_claim: None,
            dscp_warning,
            marking_lost,
            on_link_warning,
            advertised: Advertised::of(&config),
            by_address,
            leads: Arc::default(),
        })
    }

    /// What each clock address given ([`PtpConfig::unicast`]) is doing;
    /// `None` when none was given.
    pub fn unicast_status(&self) -> Option<UnicastStatus> {
        recover(&self.clock.clock).unicast_status(local_now_ns())
    }

    /// Whom this clock serves by address ([`UnicastConfig::serve`]);
    /// `None` when it was not asked to, or may not serve at all.
    pub fn unicast_serving(&self) -> Option<UnicastServing> {
        let mut serving = recover(&self.clock.clock).unicast_serving(local_now_ns())?;
        let [too_many, not_listed, not_for_us] = &self.clock.sieved;
        serving.ignored_too_many += too_many.load(Ordering::Relaxed);
        serving.ignored_not_listed += not_listed.load(Ordering::Relaxed);
        serving.ignored_not_for_us += not_for_us.load(Ordering::Relaxed);
        Some(serving)
    }

    /// Messages that had no address to go to, and so were not sent, of a
    /// clock that follows by address: none is ever sent to a group. 0, or
    /// there is a fault in this library.
    #[doc(hidden)]
    pub fn unaddressed_for_test(&self) -> u64 {
        self.by_address.as_ref().map_or(0, |own| own.unaddressed())
    }

    /// Whether the interface it runs on is away now (its address no longer
    /// the machine's): its groups are joined again once it is back (see
    /// [`crate::link`]). Meanwhile it hears nothing, and a follower loses
    /// its leader as it would on a quiet network.
    ///
    /// Back, its groups joined again, its sockets' sending interface is set
    /// again too ([`PtpService::interface_resets`]); it is away until that
    /// has worked.
    pub fn interface_away(&self) -> bool {
        self.away.load(Ordering::SeqCst)
    }

    /// Tries at setting its sockets' sending interface again
    /// (`IP_MULTICAST_IF`, with the time to live, loop and marking set at
    /// start) after its interface came back, or its address was found on
    /// another (or on its own made again: a USB adapter plugged in again
    /// within a second). The sockets are bound to the
    /// PTP ports on any address, not to the interface's, so they are kept;
    /// but the sending interface names the address, and a system may have
    /// let go of the interface it stood for while it was away (thought to
    /// be so on macOS: not verified on a Mac). The first try is as soon as
    /// both groups are joined again; one that fails (the address not yet
    /// usable, "address not available") is tried again after 1 s, then 2,
    /// 4, up to every 30 s, until it works or the service is dropped. It
    /// is never given up.
    pub fn interface_resets(&self) -> u64 {
        self.resets.attempts.load(Ordering::SeqCst)
    }

    /// Tries at setting the sending interface again that failed.
    pub fn interface_reset_failures(&self) -> u64 {
        self.resets.failures.load(Ordering::SeqCst)
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: the next `n` tries at setting the sending interface
    /// again fail with "address not available".
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn fail_next_interface_resets_for_test(&self, n: u32) {
        self.resets.fail_for_test.store(n, Ordering::SeqCst);
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: the waits between tries at setting the sending interface
    /// again run `scale` times as fast (1 to 1,000).
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn set_reset_time_scale_for_test(&self, scale: u32) {
        self.resets.scale_for_test.store(scale, Ordering::Relaxed);
    }

    /// Times its groups were joined again after its interface came back, or
    /// its address was found on another
    /// (each of its two ports' counts).
    pub fn interface_rejoins(&self) -> u64 {
        self.rejoins.load(Ordering::Relaxed)
    }

    /// The current map from local time to PTP time: once locked to a
    /// leader, or immediately when this machine is the grandmaster.
    pub fn clock(&self) -> Option<ClockModel> {
        ClockModel::from_words(self.clock.model.read())
    }

    /// The same as [`PtpService::clock`], for a real-time thread: it never
    /// waits. The outer `None` means the clock was being updated at that
    /// instant; carry on with the last answer.
    pub fn try_clock(&self) -> Option<Option<ClockModel>> {
        self.clock.model.try_read().map(ClockModel::from_words)
    }

    /// The clock's grandmaster, domain, lock and role as the service's
    /// threads last left them, for a real-time thread.
    ///
    /// Safe on a real-time thread: no lock, no allocation, no system call;
    /// a few atomic loads, which a writer never makes wait. The service's
    /// threads write the snapshot, while they hold the clock's lock, each
    /// time a pass changes what it says (a message handled, or the timer's
    /// look every 10 ms), so what it says is what [`PtpService::status`]
    /// would say now, and a change is visible at the end of the pass that
    /// made it. The value is never torn: all its fields are from one pass.
    ///
    /// `None` means a write was under way at that instant; carry on with
    /// the last answer and ask again (the next call finds it written: a
    /// write is a few stores). It is never `None` for any other reason: a
    /// service that has no leader gives `Some` with `grandmaster: None`.
    pub fn try_status_snapshot(&self) -> Option<StatusSnapshot> {
        self.clock.status.try_read().map(StatusSnapshot::from_words)
    }

    /// What the followed grandmaster's Announce says of its time
    /// ([`ClockStatus::grandmaster_quality`]), read as
    /// [`PtpService::try_status_snapshot`] is: without waiting, safe on a
    /// real-time thread, `None` if it was being written just then, and
    /// `Some(None)` when no leader is followed (serving included).
    pub fn try_grandmaster_quality(&self) -> Option<Option<GrandmasterQuality>> {
        self.clock.quality.try_read().map(|[word]| quality_of(word))
    }

    /// The lock's jitter as [`PtpService::status`] gives it
    /// (`follower.jitter_ns`), as of the end of the service's last pass,
    /// read without the clock's lock: safe on a real-time thread.
    pub(crate) fn jitter_ns_now(&self) -> f64 {
        f64::from_bits(self.clock.jitter.load(Ordering::Relaxed))
    }

    /// When (local time, as [`crate::net::local_now_ns`]) the clock last
    /// locked or relocked, its time stepping included; `None` while it is
    /// not locked. Read without the clock's lock: safe on a real-time
    /// thread.
    pub(crate) fn locked_since_ns(&self) -> Option<i64> {
        Some(self.clock.locked_since.load(Ordering::Relaxed)).filter(|&at| at != NOT_LOCKED)
    }

    /// Whether arrivals are stamped by the kernel rather than read by this
    /// program after it wakes.
    pub fn kernel_timestamps(&self) -> bool {
        self.kernel_timestamps
    }

    /// The clock's state: following, serving ([`ClockStatus::serving`]),
    /// or neither, and why it does not serve ([`ClockStatus::not_serving`]),
    /// which for a clock the link keeps from serving is
    /// [`NotServing::Wireless`] or [`NotServing::UnknownLink`]. Takes the
    /// clock's lock for a moment: not for a real-time thread.
    pub fn status(&self) -> ClockStatus {
        let mut status = recover(&self.clock.clock).status();
        if self.refused.is_some() {
            status.not_serving = self.refused;
        }
        status.resumes = self.clock.acked.load(Ordering::SeqCst);
        status.stale_discarded = self.clock.discarded.load(Ordering::Relaxed);
        status.off_link_discarded = self.clock.off_link.load(Ordering::Relaxed);
        status.arrivals_unchecked = self.clock.unchecked.load(Ordering::Relaxed);
        status.another_program = self.clock.another.load(Ordering::Relaxed) == 2;
        status
    }

    /// What the receiving threads did with what came in: how much, and how
    /// much was refused and why. Reads atomics; it does not take the
    /// clock's lock.
    pub fn receive_counts(&self) -> ReceiveCounts {
        let c = &self.clock;
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let index = |i: u32| Some(i).filter(|i| *i != 0);
        // `received` last: it is counted before what becomes of a message.
        let mut counts = ReceiveCounts {
            received: 0,
            accepted: l(&c.accepted),
            stale_read: l(&c.stale_read),
            own_announces: l(&c.own_announces),
            syncs_heard: l(&c.syncs),
            follow_ups_heard: l(&c.follow_ups),
            delay_resps_heard: l(&c.delay_resps),
            last_arrival_index: index(c.last_arrival_index.load(Ordering::Relaxed)),
            expected_index: index(c.interface_index.load(Ordering::Relaxed)),
            off_link_discarded: c.off_link.load(Ordering::Relaxed),
            arrivals_unchecked: c.unchecked.load(Ordering::Relaxed),
            stale_discarded: c.discarded.load(Ordering::Relaxed),
            malformed: c.malformed.load(Ordering::Relaxed),
            version_1: l(&c.version_1),
            other_domain: c.other_domain.load(Ordering::Relaxed),
            not_for_us: c.not_for_us.load(Ordering::Relaxed),
            announces_heard: c.announces.load(Ordering::Relaxed),
            last_refusal: Refusal::from_code(c.last_refusal.load(Ordering::Relaxed)),
        };
        counts.received = l(&c.received);
        counts
    }

    /// The index of the interface the service runs on, as found from its
    /// address when it started; `None` when the system did not say. (The
    /// arrival check looks it up again if the interface comes back.)
    pub fn interface_index(&self) -> Option<u32> {
        Some(self.clock.interface_index.load(Ordering::Relaxed)).filter(|i| *i != 0)
    }

    /// The record of sleeps this service reads, for a send session timed
    /// by it to read the same one.
    pub(crate) fn sleep_monitor(&self) -> &'static SleepMonitor {
        self.clock.monitor()
    }

    /// What happened to the clock since `*cursor` (serving, following,
    /// locked, leader lost, slewing, time stepped, not serving), oldest
    /// first, moving `*cursor` past them; start a cursor at 0. Each reader
    /// keeps its own cursor and sees each event once; only the last
    /// [`crate::ordinary_clock::EVENTS_KEPT`] are kept. See
    /// [`OrdinaryClock::events`]. A refusal by the link is not an event:
    /// it holds from the start, and [`PtpService::status`] says it. Takes
    /// the clock's lock for a moment: not for a real-time thread.
    pub fn events(&self, cursor: &mut u64) -> Vec<Timed> {
        recover(&self.clock.clock).events(cursor)
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: makes the record of sleeps this service reads find that
    /// the machine slept for `slept_ns` (over [`sleep::SLEEP_THRESHOLD_NS`]
    /// to count), as if it had, so this service and every send session
    /// timed by it see it. A service from
    /// [`PtpService::start_for_test`] has a record of its own (real sleeps
    /// still show in it), so other tests' services do not; any other reads
    /// the process's ([`sleep::monitor`]). Only
    /// the record is fooled: the local clock did not stop, so a follower
    /// relocks to the same time it had (and still reports the step, of
    /// about 0), and a serving clock serves on with its time moved on by
    /// `slept_ns`.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn fake_sleep_for_test(&self, slept_ns: i64) {
        self.clock.monitor().fake_sleep_for_test(slept_ns);
    }

    /// The kind of link [`net::link_kind`] read for the interface when the
    /// service started, which decided whether it may serve
    /// ([`PtpService::start_with`]); for [`PtpService::start`], only
    /// informative.
    pub fn link(&self) -> LinkKind {
        self.link
    }

    /// Whether this clock was to have the same identity on every run (one
    /// that may serve, with no identity given) and the
    /// system gave nothing lasting to make it from, so that it has one
    /// made up for this run: a host should say so, as other devices will
    /// see a new clock at each start. `false` for an identity that was
    /// given, and for a clock that takes one for the run by design.
    pub fn identity_is_for_this_run_only(&self) -> bool {
        self.identity_this_run_only
    }

    /// How this clock describes itself when it serves: its priorities and
    /// quality, as its Announce states them. `None` when it only follows:
    /// asked to ([`Serve::Never`]), under a follow-only profile, or because
    /// its link is not known to be wired ([`ClockStatus::not_serving`]
    /// says which). priority1 is as started, or as last set by
    /// [`PtpService::set_priority1`]; priority2 and the class, accuracy
    /// and time source are fixed for the run; the offsetScaledLogVariance
    /// is 0xFFFF (not computed) until measured against a better clock,
    /// then as measured ([`OrdinaryClock::quality`]).
    pub fn advertised(&self) -> Option<Advertised> {
        let clock = recover(&self.clock.clock);
        let (quality, priority1) = (clock.quality(), clock.priority1());
        drop(clock);
        self.advertised.map(|advertised| Advertised {
            quality,
            priority1,
            ..advertised
        })
    }

    /// Announces `priority1` from now on, without restarting PTP: for a
    /// host that pins this clock to lead, or to stand behind the clock
    /// that does, while it runs (Anyway Route's clock roles), and unpins
    /// it. A serving clock sends an Announce with it at its next pass (a
    /// pass runs every 10 ms); a follower this makes better than its
    /// leader takes the role over carrying the leader's time on, so
    /// nothing steps. [`OrdinaryClock::set_priority1`] gives the details;
    /// [`PtpEvent::Priority1Changed`](crate::ordinary_clock::PtpEvent::Priority1Changed)
    /// is said. [`PtpService::advertised`] gives the new value at once.
    ///
    /// Refused, with the reason and nothing changed, for a clock that
    /// only follows ([`PtpService::advertised`] is `None`): asked to, under
    /// a follow-only profile, or on a link not known to be wired.
    pub fn set_priority1(&self, priority1: u8) -> Result<(), NotServing> {
        if self.advertised.is_none() {
            return Err(self.refused.unwrap_or(NotServing::FollowOnly));
        }
        self.clock
            .with(|clock| clock.set_priority1(priority1, local_now_ns()));
        Ok(())
    }

    /// Follows only the grandmasters in `list` from now on (this clock's
    /// own identity always counts as listed), without restarting PTP; `None`
    /// turns the allow-list off. A leader followed that the list refuses is
    /// left at once, for the best listed leader already qualified if there
    /// is one, else this clock serves (carrying the followed time on) once
    /// it may, as when a leader is lost; clocks it refuses no longer hold
    /// this clock back from serving. Refused grandmasters are said
    /// ([`PtpEvent::GrandmasterRefused`](crate::ordinary_clock::PtpEvent::GrandmasterRefused))
    /// and listed ([`ClockStatus::refused_grandmasters`]).
    /// [`OrdinaryClock::set_allowed_grandmasters`] gives the details.
    /// Fails, changing nothing, for more than
    /// [`crate::ordinary_clock::MAX_ALLOWED_GRANDMASTERS`] identities.
    pub fn set_allowed_grandmasters(
        &self,
        list: Option<Vec<ClockIdentity>>,
    ) -> Result<(), TooManyGrandmasters> {
        let list = list.map(|ids| AllowedGrandmasters::new(&ids)).transpose()?;
        self.clock
            .with(|clock| clock.set_allowed_grandmasters(list, local_now_ns()));
        Ok(())
    }

    /// Sets the step guard from now on, in nanoseconds; `None` turns it
    /// off, and a step held is then followed. See [`PtpConfig::max_step_ns`]
    /// and [`OrdinaryClock::set_max_step`].
    pub fn set_max_step(&self, max_step_ns: Option<i64>) {
        self.clock
            .with(|clock| clock.set_max_step(max_step_ns, local_now_ns()));
    }

    /// Accepts the step held by the step guard
    /// ([`ClockStatus::step_held`]): the grandmaster's time is followed
    /// from now on, as a step
    /// ([`PtpEvent::TimeStepped`](crate::ordinary_clock::PtpEvent::TimeStepped)).
    /// Does nothing when no step is held.
    pub fn accept_step(&self) {
        self.clock.with(|clock| clock.accept_step(local_now_ns()));
    }

    /// How event messages are timestamped.
    pub fn timestamping(&self) -> Timestamping {
        if self.clock.hardware.is_some() {
            Timestamping::Hardware
        } else {
            self.soft_stamps()
        }
    }

    /// What the network card does for this clock, when its hardware
    /// timestamps are used ([`PtpConfig::hardware_timestamps`]).
    pub fn hardware_status(&self) -> Option<HardwareStatus> {
        self.clock
            .hardware
            .as_ref()
            .map(|hardware| hardware.status())
    }

    /// The steps of the network card's clock numbered above `after`, the
    /// oldest first, where this clock steers it: the last 32 at most. With the
    /// last number it gave, each is told once ([`HardwareStatus::steps`] counts
    /// them all).
    pub fn card_steps(&self, after: u64) -> Vec<CardStep> {
        let hardware = self.clock.hardware.as_ref();
        hardware.map_or_else(Vec::new, |hardware| hardware.steps_after(after))
    }

    /// Whether the network card's clock runs on the leader's time now: this
    /// clock steers it ([`PtpConfig::steer_card_clock`]), follows a leader
    /// that is not on this computer, and holds the card's clock to it. Not so
    /// before the first lock, nor from 5 s after the leader's last Sync.
    pub fn holds_card_clock(&self) -> bool {
        self.hardware_status()
            .is_some_and(|card| holds_card_clock(&card, &self.status()))
    }

    /// What a host shows of the card's clock, if this clock steers it.
    fn card_clock(
        &self,
        status: &ClockStatus,
        now_ns: i64,
    ) -> Option<crate::ptp_condition::CardClock> {
        let hardware = self.clock.hardware.as_ref()?;
        let card = hardware.status_at(now_ns);
        let leader = status.follower.leader;
        card.steering.then(|| crate::ptp_condition::CardClock {
            phc_index: card.phc_index,
            held: holds_card_clock(&card, status),
            leader_here: leader
                .is_some_and(|port| hardware.is_local_source(port_octets(port), now_ns)),
            offset_ns: card.offset_ns,
            disagree: card.passed_over_age_ns.is_some_and(|age| age < DISAGREE_NS),
            steps: card.steps,
            last_step_ns: card.last_step_ns,
            refusals: card.steer_errors,
        })
    }

    /// The answer to one PTP management message (IEEE 1588 clause 15) that a
    /// program on this computer asks, on a local socket of the caller's: the
    /// data sets the network can ask for, read-only, in whatever domain, and
    /// never held back by a rate limit. `None` when `request` is no question.
    ///
    /// While the card's clock is not held to the leader
    /// ([`PtpService::holds_card_clock`]) this clock names itself as its
    /// parent: a program that reads the card's clock, as PipeWire does, then
    /// knows that it runs on nobody's time. Takes the clock's lock for a
    /// moment.
    pub fn answer_management_here(&self, request: &[u8]) -> Option<Vec<u8>> {
        let held = self.holds_card_clock();
        recover(&self.clock.clock).answer_here(request, held, local_now_ns())
    }

    /// How the departures of this clock's event messages (Sync, Delay_Req
    /// and the peer delay messages) were stamped, and how far off those
    /// may be that nothing better than the send call timed.
    pub fn departure_stamps(&self) -> DepartureStamps {
        self.clock.departures.status()
    }

    /// For tests: every send call of an event message ends this much later
    /// than it does, as when the sending thread loses the processor just
    /// after its packet has left.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn end_sends_late_for_test(&self, by_ns: i64) {
        self.clock.departures.end_sends_late(by_ns);
    }

    /// For tests: departures are timed as where the system or the driver
    /// gives no stamps.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn withhold_departure_stamps_for_test(&self) {
        self.clock.departures.withhold_stamps(true);
        if let Some(own) = &self.by_address {
            own.withhold_stamps();
        }
    }

    /// Why the card's hardware timestamps are not used, when they are
    /// not: a host should say it once.
    pub fn hardware_refusal(&self) -> Option<HardwareRefusal> {
        self.clock.hardware_refusal
    }

    /// What a host shows of this clock, and what an Anyway Route engine
    /// reports as its clock property ([`ClockProperty`]).
    pub fn clock_property(&self) -> ClockProperty {
        let status = self.status();
        let following = status.role == Role::Follower;
        ClockProperty {
            role: status.role,
            identity: status.identity,
            leader: status.follower.announce.filter(|_| following),
            leader_port: status.follower.leader.filter(|_| following),
            offset_ns: status.offset_ns,
            path_delay_ns: status.follower.path_delay_ns.filter(|_| following),
            jitter_ns: following.then_some(status.follower.jitter_ns),
            steadiness: status.steadiness,
            timestamping: self.timestamping(),
            advertised: self.advertised(),
        }
    }

    /// Why this clock's packets go out without the DSCP marking AES67
    /// asks for (EF for PTP), if the system refused it when the sockets
    /// were set up, or could not put it back on the general socket after
    /// a best-effort message (which may come and go while running): a
    /// host should show it once. Sending is not affected.
    pub fn dscp_warning(&self) -> Option<&str> {
        if self.marking_lost.load(Ordering::Relaxed) {
            return Some(MARKING_LOST);
        }
        self.dscp_warning.as_deref()
    }

    /// Why, with [`PtpConfig::on_link_only`], only link-local sources are
    /// heard, if so when the service started: every address of its
    /// interface has netmask 0.0.0.0, which says nothing of the link (as
    /// some tunnel and VPN set-ups give). A host should show it once.
    pub fn on_link_warning(&self) -> Option<&str> {
        self.on_link_warning.as_deref()
    }

    /// What keys this clock's lasting identity, made from the network
    /// card's address; `None` for an identity given, and for one made up
    /// for this run. A host should show it: with any but
    /// [`IdentityKey::Machine`] the identity may differ between accounts.
    pub fn identity_key(&self) -> Option<IdentityKey> {
        self.identity_claim
            .as_ref()
            .map(|_| identity_claim::install_key().1)
    }

    /// Why the allow-list ([`PtpConfig::allowed_grandmasters`]) may refuse
    /// a clock it is meant to allow: it lists identities in the old form,
    /// which Anyway clocks had up to 0.1.0-beta.7
    /// ([`AllowedGrandmasters::old_form`]). A host should show it at the
    /// start and when the list is changed. A clock whose leader is refused
    /// may serve itself.
    pub fn allow_list_warning(&self) -> Option<String> {
        let list = self.clock.with(|clock| clock.allowed_grandmasters())?;
        old_form_warning(&list)
    }

    /// The address of the interface it was started on.
    pub fn interface(&self) -> Ipv4Addr {
        self.interface
    }

    /// What this clock's condition is judged by, read in one go; what listens
    /// beside it is added by [`crate::ptp_condition::Watch`]. Takes the
    /// clock's lock for a moment, as [`PtpService::status`] does.
    pub(crate) fn facts(&self, interface: String) -> crate::ptp_condition::Facts {
        let status = self.status();
        let now_ns = local_now_ns();
        let ((slewing, delay_age_ns, long_way_ns), seen_off_ns) = {
            let clock = recover(&self.clock.clock);
            (clock.way_there(now_ns), clock.seen_error_ns())
        };
        let lock = crate::ptp_condition::Lock::of(status.follower.state);
        let given = self.clock().filter(|_| status.role == Role::Follower);
        let card = self.hardware_status();
        let here = net::tai_offset();
        crate::ptp_condition::Facts {
            now_ns,
            started_ns: self.started_ns,
            interface,
            domain: self.domain,
            unicast: self.unicast_status(),
            away: self.interface_away(),
            asked_to_lead: self.asked_to_lead,
            lock,
            off_ns: status.follower.time_error_ns,
            seen_off_ns,
            slewing,
            delay_age_ns,
            long_way_ns,
            stamps: match &card {
                Some(card) if !card.fallen_back => Timestamping::Hardware,
                _ => self.soft_stamps(),
            },
            card_fell_back: card.is_some_and(|card| card.fallen_back),
            card_fails: card.is_some_and(|card| card.failing),
            unstamped: self
                .clock
                .hardware
                .as_ref()
                .and_then(|hardware| hardware.unstamped_sync(now_ns).map(port_of_octets)),
            card_not_permitted: card.is_some_and(|card| {
                matches!(
                    card.why,
                    Some(crate::timestamping::Refusal::ArrivalsNotPermitted { .. })
                )
            }),
            card: self.card_clock(&status, now_ns),
            around: self.clock.beside.around(),
            peers_heard: Default::default(),
            unsent: self.clock.unsent.in_a_row(),
            link_up: None,
            ethernet: Default::default(),
            ethernet_look: Default::default(),
            leaders_time_ns: given.map(|model| model.ptp_ns(now_ns)),
            difference: None,
            utc_offset_here: here.known.then_some(here.seconds.into()),
            sys: None,
            status,
        }
    }

    /// What stamps the messages when the network card does not.
    fn soft_stamps(&self) -> Timestamping {
        if self.kernel_timestamps {
            Timestamping::Kernel
        } else {
            Timestamping::Software
        }
    }

    /// The PTP domain this clock follows (or serves), as it was started.
    pub fn domain(&self) -> u8 {
        self.domain
    }

    /// A service on `domain` with no sockets and no threads, which never
    /// locks: for tests of what refuses an unlocked clock.
    #[cfg(test)]
    pub(crate) fn unstarted(domain: u8) -> PtpService {
        let config = ClockConfig::follow_only(
            domain,
            PortIdentity {
                clock: ClockIdentity([1; 8]),
                port: 1,
            },
        );
        PtpService {
            clock: Arc::new(Shared::new(
                OrdinaryClock::new(config, ClockModel::fixed(0, 0)),
                domain,
            )),
            stop: Arc::new(AtomicBool::new(true)),
            kernel_timestamps: false,
            interface: Ipv4Addr::LOCALHOST,
            asked_to_lead: false,
            started_ns: local_now_ns(),
            on_link_only: false,
            domain,
            refused: None,
            link: LinkKind::Unknown,
            away: Arc::default(),
            rejoins: Arc::default(),
            resets: Arc::default(),
            identity_this_run_only: false,
            identity_claim: None,
            dscp_warning: None,
            marking_lost: Arc::default(),
            on_link_warning: None,
            advertised: None,
            by_address: None,
            leads: Arc::default(),
        }
    }
}

impl Drop for PtpService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // What other clocks granted is given back; no answer is waited for.
        if let Some(sockets) = &self.by_address {
            let last = self.clock.with(|clock| clock.leave(local_now_ns()));
            sockets.send(&self.clock, last, None);
        }
        // Now, not when the threads let go: the program may end before.
        if let Some(hardware) = &self.clock.hardware {
            hardware.leave();
        }
    }
}

fn spawn_receiver(
    name: &str,
    port: Port,
    mut socket: UdpSocket,
    mut arrivals: Arrivals,
    clock: &Arc<Shared>,
    sockets: Outgoing,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    let (clock, stop) = (clock.clone(), stop.clone());
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            // Woken promptly, an arrival timestamp is taken close to the arrival.
            crate::realtime::promote_current_thread(125_000_000, 100_000);
            let mut buf = [0u8; 1500];
            let mut link_backs = clock.link_backs.load(Ordering::Relaxed);
            let mut opened = 0;
            let place = Place::of(port, &sockets);
            let mut sieve = by_address::Sieve::default();
            let mut look_ns = i64::MIN;
            let mut looks = ptp_neighbour::TwoLooks::default();
            while !stop.load(Ordering::Relaxed) {
                // Bound to an address the interface has no more, a socket is
                // replaced by one at its new address.
                if let Some(sockets) = sockets.own() {
                    if let Some((next, address)) = sockets.replaced(port, &mut opened) {
                        socket = next;
                        arrivals = Arrivals::on(address, false);
                    }
                }
                // By this thread, which nothing waits for: general messages
                // are not timed.
                if port == Port::General && !sockets.beside() && local_now_ns() >= look_ns {
                    look_ns = local_now_ns().saturating_add(ptp_neighbour::LOOK_NS);
                    match clock.neighbour.as_ref().and_then(Neighbour::another) {
                        Some(another) => {
                            if let Some(believed) = looks.believe(another) {
                                clock
                                    .another
                                    .store(1 + u8::from(believed), Ordering::Relaxed);
                            }
                        }
                        None => looks.unread(),
                    }
                }
                // After a sleep, what was queued before it is old: Syncs
                // and Delay_Resps that would feed the new fit.
                clock.drain_if_asked(place, &socket);
                arrivals.refresh(local_now_ns());
                let backs = clock.link_backs.load(Ordering::Relaxed);
                if backs != link_backs {
                    link_backs = backs;
                    arrivals.link_back(local_now_ns());
                }
                // The Follow_Ups of Syncs to clients go from here, as their
                // stamps are read off this socket.
                if let (Outgoing::Clients(_, own), Port::Event) = (&sockets, port) {
                    if !own.wait(&clock) {
                        continue;
                    }
                }
                let heard = match net::recv_addressed_on(&socket, &mut buf) {
                    Ok((received, addressing, on)) => {
                        clock.received.fetch_add(1, Ordering::Relaxed);
                        let heard = arrivals.hear(addressing, on, local_now_ns());
                        clock
                            .last_arrival_index
                            .store(on.unwrap_or(0), Ordering::Relaxed);
                        clock
                            .interface_index
                            .store(arrivals.index.unwrap_or(0), Ordering::Relaxed);
                        Ok((received, addressing, heard))
                    }
                    Err(error) => Err(error),
                };
                match heard {
                    Ok((_, _, heard @ (Heard::OtherInterface | Heard::OffLink))) => {
                        clock.off_link.fetch_add(1, Ordering::Relaxed);
                        clock.refuse(if heard == Heard::OffLink {
                            Refusal::OffLink
                        } else {
                            Refusal::OtherInterface
                        });
                    }
                    Ok((received, addressing, heard)) => {
                        if heard == Heard::Unchecked {
                            clock.unchecked.fetch_add(1, Ordering::Relaxed);
                        }
                        let message = &buf[..received.length];
                        let group = sockets.group(addressing);
                        if let Some(group) = group.filter(|_| !clock.is_own(message)) {
                            clock.group_heard[group].store(local_now_ns(), Ordering::Relaxed);
                        }
                        // With the card's stamps, an event message is timed
                        // by the card's stamp (IEEE 1588-2019 7.3.4.3),
                        // brought onto the local clock; one from a PTP
                        // program on this machine, which no card stamps,
                        // in software (see `Hardware::arrival_time`).
                        let hardware = clock.hardware.as_ref().filter(|_| !sockets.beside());
                        let arrival = match (hardware, port) {
                            (Some(hardware), Port::Event) => match hardware.arrival_time(
                                message,
                                received.hardware_ns,
                                received.arrival_ns,
                                addressing.source.map(|from| *from.ip()),
                                clock.is_own(message),
                                || clock.with(|clock| clock.times(message)),
                            ) {
                                ArrivalTime::At(local) => Some(local),
                                ArrivalTime::Drop => None,
                            },
                            _ => Some(received.arrival_ns),
                        };
                        let Some(arrival) = arrival else {
                            clock.discarded.fetch_add(1, Ordering::Relaxed);
                            continue;
                        };
                        // A request for messages is for one clock: sent to a
                        // group, it would be granted by all.
                        if sockets.reach().is_some()
                            && message.first().map(|b| b & 0x0f) == Some(ptp::SIGNALING)
                            && addressing.destination.is_none_or(|to| to.is_multicast())
                        {
                            clock.classify(message);
                            continue;
                        }
                        // Before the clock is held: a flood would keep it from
                        // the thread that sends on time.
                        let reach = sockets
                            .reach()
                            .filter(|_| message.first().map(|b| b & 0x0f) == Some(ptp::SIGNALING));
                        if let Some(reach) = reach {
                            let now = local_now_ns();
                            if let Err(why) = sieve.passes(message, addressing.source, reach, now) {
                                clock.classify(message);
                                let [too_many, not_listed, not_for_us] = &clock.sieved;
                                let count = match why {
                                    by_address::Sieved::NotListed => not_listed,
                                    by_address::Sieved::Unreadable => not_for_us,
                                    by_address::Sieved::TooMany => too_many,
                                };
                                count.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        }
                        let from = addressing.source;
                        match clock.hear_message(local_now_ns, place, message, arrival, from) {
                            Some((replies, measurement)) => {
                                if let (Some(hardware), Some(measurement)) =
                                    (&clock.hardware, measurement)
                                {
                                    hardware.measured(measurement);
                                }
                                clock.classify(message);
                                sockets.send(
                                    &clock,
                                    replies,
                                    reply_to(message, addressing, sockets.network().general_port),
                                )
                            }
                            None => {
                                clock.discarded.fetch_add(1, Ordering::Relaxed);
                                clock.stale_read.fetch_add(1, Ordering::Relaxed);
                                clock.refuse(Refusal::Stale);
                            }
                        }
                    }
                    Err(error) if net::is_timeout(&error) => {}
                    // One datagram's error (Windows: one too long for the
                    // buffer, or a stale ICMP report): read again at once.
                    // A pause here would leave Syncs queued meanwhile to
                    // be stamped late, as they are stamped after the read.
                    Err(error) if net::is_datagram_error(&error) => {
                        if net::is_too_long(&error) {
                            clock.discarded.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::follower::LockState;

    /// Held is said only where the interface was found: a service that did
    /// not find it tries again, and does not take itself for held.
    #[test]
    fn hold_while_says_whether_the_interface_was_found() {
        let event = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        // Documentation address: on no interface of this computer.
        assert!(!hold_while(true, &event, Ipv4Addr::new(192, 0, 2, 77)));
        // Letting go needs no interface.
        assert!(hold_while(false, &event, Ipv4Addr::new(192, 0, 2, 77)));
        assert!(hold_while(false, &event, Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn the_sending_thread_sleeps_until_what_is_due_but_not_long() {
        let ms = |ms: i64| ms * 1_000_000;
        for (due, waits_ms) in [(None, 10), (Some(ms(103)), 3), (Some(ms(125)), 10)] {
            let expected = Duration::from_millis(waits_ms);
            assert_eq!(until_next_pass(due, ms(100)), expected, "{due:?}");
        }
        // Held up (a Delay_Req waiting for the last one's answer).
        assert_eq!(until_next_pass(Some(ms(90)), ms(100)), POLL_SOON);
        assert_eq!(until_next_pass(Some(ms(100)), ms(100)), POLL_SOON);
    }

    /// Review of #161, 5. A marking that cannot be put back after a
    /// best-effort send is recorded, not passed over, and put back at
    /// the next send that can.
    #[test]
    fn a_marking_that_cannot_be_put_back_is_recorded_and_tried_again() {
        use std::cell::RefCell;
        let clock_tos = u32::from(net::DSCP_CLOCK) << 2;
        let lost = AtomicBool::new(false);
        let tos = RefCell::new(clock_tos);
        let refuse_clock = std::cell::Cell::new(false);
        let set = |t: u32| {
            if t != 0 && refuse_clock.get() {
                return Err(io::Error::other("refused"));
            }
            *tos.borrow_mut() = t;
            Ok(())
        };
        let left_at = |clock: bool| {
            let mut at = 0;
            marked_send(clock, &lost, set, || {
                at = *tos.borrow();
                Ok(1)
            })
            .unwrap();
            at
        };
        assert_eq!(left_at(true), clock_tos);
        assert_eq!(left_at(false), 0);
        assert_eq!(
            (left_at(true), lost.load(Ordering::Relaxed)),
            (clock_tos, false)
        );
        // The marking cannot be put back: said, and clock messages are
        // known to leave at 0.
        refuse_clock.set(true);
        assert_eq!(left_at(false), 0);
        assert!(lost.load(Ordering::Relaxed));
        assert_eq!(left_at(true), 0);
        assert!(lost.load(Ordering::Relaxed));
        // It can again: put back before the next send, and no longer said.
        refuse_clock.set(false);
        assert_eq!(
            (left_at(true), lost.load(Ordering::Relaxed)),
            (clock_tos, false)
        );
    }

    /// AES67-2023 clause 6.2, Table 1: of the general messages only the
    /// clock's own are of the clock class. Signalling (0xc) and
    /// management (0xd) are not, nor is a type not known.
    #[test]
    fn only_the_clocks_own_general_messages_are_of_the_clock_class() {
        for t in 0..=0xf_u8 {
            let clock = [0x8, 0x9, 0xa, 0xb].contains(&t);
            assert_eq!(clock_class(t), clock, "type {t:#x}");
        }
    }
    use crate::ordinary_clock::PtpEvent;

    #[test]
    fn an_interface_made_again_under_another_index_is_heard_again_without_restart() {
        // As a USB adapter or dock replugged, or a bridge rebuilt: the
        // interface's address now stands on index 7, not 3.
        static INDEX: AtomicU64 = AtomicU64::new(7);
        let from = net::Addressing {
            source: Some(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 9), 319)),
            destination: Some(Ipv4Addr::new(224, 0, 1, 129)),
            ..Default::default()
        };
        let mut arrivals = Arrivals {
            index: Some(3),
            lookup: |_, _| match INDEX.load(Ordering::SeqCst) {
                0 => None,
                index => Some(index as u32),
            },
            ..Arrivals::default()
        };
        // The first on index 7 looks the interface up again, and adopts it.
        assert_eq!(arrivals.hear(from, Some(7), 0), Heard::Yes);
        assert_eq!(arrivals.index, Some(7));
        assert_eq!(arrivals.hear(from, Some(7), 1), Heard::Yes);
        // Another interface's is still not heard; looked up at most once a
        // second.
        assert_eq!(arrivals.hear(from, Some(4), 2), Heard::OtherInterface);
        assert_eq!(arrivals.hear(from, Some(4), 3), Heard::OtherInterface);
        // Back from away: looked up at once, here to index 9.
        INDEX.store(9, Ordering::SeqCst);
        arrivals.link_back(4);
        assert_eq!(arrivals.hear(from, Some(9), 4), Heard::Yes);
        assert_eq!(arrivals.index, Some(9));
        // The interface not found: heard (this check fails open), counted.
        INDEX.store(0, Ordering::SeqCst);
        assert_eq!(
            arrivals.hear(from, Some(5), 2_000_000_000),
            Heard::Unchecked
        );
        assert_eq!(
            arrivals.hear(from, Some(5), 2_000_000_001),
            Heard::Unchecked
        );
        // Found again: checked again.
        INDEX.store(9, Ordering::SeqCst);
        assert_eq!(
            arrivals.hear(from, Some(5), 4_000_000_000),
            Heard::OtherInterface
        );
        assert_eq!(arrivals.hear(from, Some(9), 4_000_000_001), Heard::Yes);
    }

    #[test]
    fn by_default_only_the_interface_is_checked_and_on_link_only_is_opt_in() {
        let from = |a, b, c, d| net::Addressing {
            source: Some(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), 319)),
            destination: Some(Ipv4Addr::new(224, 0, 1, 129)),
            ..Default::default()
        };
        // The default: the arriving interface only. A device that fell
        // back to a link-local address beside a host with a DHCP one, or a
        // leader routed from another subnet, is heard.
        let here = Arrivals {
            index: Some(3),
            on_link_only: false,
            subnets: vec![(Ipv4Addr::new(192, 0, 2, 3), Ipv4Addr::new(255, 255, 255, 0))],
            read_at_ns: Some(0),
            ..Arrivals::default()
        };
        assert!(here.admit(from(192, 0, 2, 9), Some(3)));
        assert!(here.admit(from(169, 254, 10, 20), Some(3)));
        assert!(here.admit(from(198, 51, 100, 9), Some(3)));
        assert!(!here.admit(from(192, 0, 2, 9), Some(4)));
        // What the system does not say is not held against it.
        assert!(here.admit(from(192, 0, 2, 9), None));
        assert!(here.admit(net::Addressing::default(), Some(3)));
        assert!(Arrivals::default().admit(from(203, 0, 113, 1), Some(9)));

        // Opted in: any subnet of the interface's addresses, and
        // link-local; nothing else.
        let strict = Arrivals {
            on_link_only: true,
            subnets: vec![
                (Ipv4Addr::new(192, 0, 2, 3), Ipv4Addr::new(255, 255, 255, 0)),
                (
                    Ipv4Addr::new(198, 51, 100, 1),
                    Ipv4Addr::new(255, 255, 255, 128),
                ),
            ],
            ..here.clone()
        };
        assert!(strict.admit(from(192, 0, 2, 9), Some(3)));
        assert!(strict.admit(from(198, 51, 100, 9), Some(3)));
        assert!(strict.admit(from(169, 254, 10, 20), Some(3)));
        assert!(!strict.admit(from(198, 51, 100, 200), Some(3)));
        assert!(!strict.admit(from(203, 0, 113, 1), Some(3)));
        // While the interface holds no address (as during DHCP): only
        // link-local sources.
        let bare = Arrivals {
            subnets: Vec::new(),
            ..strict.clone()
        };
        assert!(bare.admit(from(169, 254, 10, 20), Some(3)));
        assert!(!bare.admit(from(192, 0, 2, 9), Some(3)));
        // F-31: a netmask of 0.0.0.0 matched every source, voiding the
        // option. It is passed over: alone, as no address; beside a real
        // one, that one's subnet.
        let unmasked = Arrivals {
            subnets: vec![(Ipv4Addr::new(192, 0, 2, 3), Ipv4Addr::UNSPECIFIED)],
            ..strict.clone()
        };
        assert!(!unmasked.admit(from(203, 0, 113, 1), Some(3)));
        // Said (review round 1, M-8), and only then.
        assert!(unmasked
            .unmasked_warning()
            .is_some_and(|w| w.contains("0.0.0.0") && w.contains("link-local")));
        assert_eq!(strict.unmasked_warning(), None);
        assert_eq!(bare.unmasked_warning(), None);
        assert_eq!(
            Arrivals {
                on_link_only: false,
                ..unmasked.clone()
            }
            .unmasked_warning(),
            None
        );
        assert!(!unmasked.admit(from(192, 0, 2, 9), Some(3)));
        assert!(unmasked.admit(from(169, 254, 10, 20), Some(3)));
        let mixed = Arrivals {
            subnets: vec![
                (Ipv4Addr::new(198, 51, 100, 1), Ipv4Addr::UNSPECIFIED),
                (Ipv4Addr::new(192, 0, 2, 3), Ipv4Addr::new(255, 255, 255, 0)),
            ],
            ..strict.clone()
        };
        assert!(mixed.admit(from(192, 0, 2, 9), Some(3)));
        assert!(!mixed.admit(from(203, 0, 113, 1), Some(3)));

        // Loopback, as the tests run: its index, and 127/8 when opted in.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let loopback = Arrivals::on(Ipv4Addr::LOCALHOST, true);
            assert!(loopback.index.is_some());
            assert!(loopback.admit(from(127, 0, 0, 1), loopback.index));
            assert!(!loopback.admit(from(192, 0, 2, 9), loopback.index));
            assert!(
                Arrivals::on(Ipv4Addr::LOCALHOST, false).admit(from(192, 0, 2, 9), loopback.index)
            );
        }
    }

    #[test]
    fn a_lock_is_timed_from_when_it_was_taken_and_again_from_a_relock() {
        let snapshot = |locked: bool, generation: u64| StatusSnapshot {
            grandmaster: None,
            domain: 0,
            locked,
            serving: false,
            generation,
            resumes: 0,
        };
        let now = || 500;
        // Locked now, from unlocked or from nothing known.
        assert_eq!(
            locked_since(Some(snapshot(false, 1)), snapshot(true, 1), NOT_LOCKED, now),
            500
        );
        assert_eq!(locked_since(None, snapshot(true, 1), 100, now), 500);
        // Kept.
        assert_eq!(
            locked_since(Some(snapshot(true, 1)), snapshot(true, 1), 100, now),
            100
        );
        // A step or relock: a new generation.
        assert_eq!(
            locked_since(Some(snapshot(true, 1)), snapshot(true, 2), 100, now),
            500
        );
        // Unlocked.
        assert_eq!(
            locked_since(Some(snapshot(true, 1)), snapshot(false, 1), 100, now),
            NOT_LOCKED
        );
    }

    #[test]
    fn the_jitter_is_read_without_the_lock_as_the_status_gives_it() {
        let own = PortIdentity {
            clock: ClockIdentity([1; 8]),
            port: 1,
        };
        let shared = Shared::new(
            OrdinaryClock::new(ClockConfig::follow_only(0, own), ClockModel::fixed(0, 0)),
            0,
        );
        shared.jitter.store(1.5f64.to_bits(), Ordering::Relaxed);
        shared.with_message(Port::General, |clock| {
            clock.handle_message(&[0; 4], local_now_ns())
        });
        let said = f64::from_bits(shared.jitter.load(Ordering::Relaxed));
        assert_eq!(
            said,
            shared.clock.lock().unwrap().status().follower.jitter_ns
        );
    }

    #[test]
    fn the_grandmasters_quality_is_read_without_the_lock() {
        let own = PortIdentity {
            clock: ClockIdentity([1; 8]),
            port: 1,
        };
        let shared = Shared::new(
            OrdinaryClock::new(ClockConfig::follow_only(0, own), ClockModel::fixed(0, 0)),
            0,
        );
        assert_eq!(
            shared.quality.try_read().map(|[w]| quality_of(w)),
            Some(None)
        );
        // An Announce of a traceable grandmaster, class 6, GNSS.
        let leader = PortIdentity {
            clock: ClockIdentity([0xaa, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            port: 1,
        };
        let header = ptp::Header {
            message_type: ptp::ANNOUNCE,
            domain: 0,
            flags: 0x023c,
            correction: 0,
            source: leader,
            sequence_id: 1,
            log_interval: 0,
        };
        let announce = ptp::Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 128,
            clock_class: 6,
            clock_accuracy: 0x21,
            variance: 0x4e5d,
            priority2: 128,
            grandmaster: leader.clock,
            steps_removed: 0,
            time_source: 0x20,
        };
        // Two Announces with distinct sequenceIds: the first leader is
        // followed once it qualifies (IEEE 1588-2019 9.3.2.5).
        for sequence_id in [1, 2] {
            let header = ptp::Header {
                sequence_id,
                ..header
            };
            let bytes = ptp::write(&header, &ptp::Message::Announce(announce)).unwrap();
            shared.with_message(Port::General, |clock| {
                clock.handle_message(&bytes, local_now_ns())
            });
        }
        let quality = shared
            .quality
            .try_read()
            .map(|[w]| quality_of(w))
            .expect("not being written")
            .expect("a leader followed");
        assert!(quality.time_traceable && quality.frequency_traceable);
        assert!(quality.ptp_timescale && quality.utc_offset_valid);
        assert_eq!(
            (
                quality.utc_offset,
                quality.clock_class,
                quality.clock_accuracy,
                quality.time_source
            ),
            (37, 6, 0x21, 0x20)
        );
        assert_eq!(
            shared.clock.lock().unwrap().status().grandmaster_quality,
            Some(quality)
        );
    }

    #[test]
    fn a_refused_ptp_port_says_which_port_and_what_to_do() {
        let refused = io::Error::from(io::ErrorKind::PermissionDenied);
        let error = port_error(refused, ptp::EVENT_PORT);
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let message = error.to_string();
        assert!(message.contains("319"), "{message}");
        assert!(message.contains("below 1024"), "{message}");
        if cfg!(target_os = "linux") {
            assert!(message.contains("setcap cap_net_bind_service"), "{message}");
        }
    }

    #[test]
    fn status_survives_a_poisoned_lock() {
        let own_time = ClockModel::fixed(0, 0);
        let config = ClockConfig::follow_only(
            0,
            PortIdentity {
                clock: ClockIdentity([1; 8]),
                port: 1,
            },
        );
        let shared = Arc::new(Shared::new(OrdinaryClock::new(config, own_time), 0));
        let poisoner = shared.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.clock.lock().unwrap();
            panic!("a holder of the clock lock panics");
        })
        .join();
        assert!(shared.clock.is_poisoned());
        let service = PtpService {
            clock: shared,
            stop: Arc::new(AtomicBool::new(true)),
            kernel_timestamps: false,
            interface: Ipv4Addr::LOCALHOST,
            asked_to_lead: false,
            started_ns: local_now_ns(),
            on_link_only: false,
            domain: 0,
            refused: None,
            link: LinkKind::Unknown,
            away: Arc::default(),
            rejoins: Arc::default(),
            resets: Arc::default(),
            identity_this_run_only: false,
            identity_claim: None,
            dscp_warning: None,
            marking_lost: Arc::default(),
            on_link_warning: None,
            advertised: None,
            by_address: None,
            leads: Arc::default(),
        };
        let _ = service.status();
        // Updates through the lock carry on too.
        let _ = service.clock.with(|clock| clock.status());
    }

    #[test]
    fn serving_is_refused_on_wireless() {
        let prefer = Serve::Prefer { priority1: 100 };
        for serve in [Serve::ByQuality, Serve::IfAlone, prefer] {
            assert_eq!(
                refusal(serve, LinkKind::Wireless),
                Some(NotServing::Wireless)
            );
            assert_eq!(refusal(serve, LinkKind::Wired), None);
        }
        // Serving needs a link known to be wired, by quality and by
        // preference too.
        for link in [LinkKind::Unknown, LinkKind::Absent] {
            for serve in [Serve::ByQuality, Serve::IfAlone, prefer] {
                assert_eq!(refusal(serve, link), Some(NotServing::UnknownLink));
            }
        }
        for link in [
            LinkKind::Wired,
            LinkKind::Wireless,
            LinkKind::Unknown,
            LinkKind::Absent,
        ] {
            assert_eq!(refusal(Serve::Never, link), Some(NotServing::FollowOnly));
        }
    }

    fn port_identity(byte: u8) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([byte; 8]),
            port: 1,
        }
    }

    #[test]
    fn priority1_is_set_at_run_time_only_on_a_clock_that_may_serve() {
        let follower = PtpService::unstarted(0);
        assert_eq!(follower.set_priority1(2), Err(NotServing::FollowOnly));
        let mut refused = PtpService::unstarted(0);
        refused.refused = Some(NotServing::Wireless);
        assert_eq!(refused.set_priority1(2), Err(NotServing::Wireless));

        let plan = Plan::new(
            &PtpConfig::serve_by_quality(0),
            LinkKind::Wired,
            port_identity(3),
            true,
            TAI,
        );
        let mut serving = PtpService::unstarted(0);
        serving.clock = Arc::new(Shared::new(
            OrdinaryClock::new(plan.clock, ClockModel::fixed(0, 0)),
            0,
        ));
        serving.advertised = Advertised::of(&plan.clock);
        assert_eq!(serving.advertised().map(|a| a.priority1), Some(250));
        assert_eq!(serving.set_priority1(2), Ok(()));
        assert_eq!(serving.advertised().map(|a| a.priority1), Some(2));
        assert_eq!(serving.advertised().map(|a| a.priority2), Some(128));
        let mut cursor = 0;
        assert!(serving
            .events(&mut cursor)
            .iter()
            .any(|t| t.event == PtpEvent::Priority1Changed { from: 250, to: 2 }));
    }

    #[test]
    fn the_allow_list_and_step_guard_are_off_by_default_and_reach_the_clock() {
        for config in [
            PtpConfig::follow(0),
            PtpConfig::serve_by_quality(0),
            PtpConfig::serve_if_alone(0),
            PtpConfig::prefer(0, 1),
        ] {
            assert!(config.allowed_grandmasters.is_none());
            assert!(config.max_step_ns.is_none());
            let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
            assert!(plan.clock.allowed_grandmasters.is_none());
            assert!(plan.clock.max_step_ns.is_none());
        }
        let mut config = PtpConfig::serve_by_quality(0);
        let listed = ClockIdentity([7; 8]);
        config.allowed_grandmasters = Some(AllowedGrandmasters::new(&[listed]).unwrap());
        config.max_step_ns = Some(5_000_000);
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
        let list = plan
            .clock
            .allowed_grandmasters
            .expect("the list reaches the clock");
        assert_eq!(list.as_slice(), &[listed]);
        assert_eq!(plan.clock.max_step_ns, Some(5_000_000));
        assert!(plan.clock.allows(listed));
        assert!(plan.clock.allows(port_identity(3).clock));
        assert!(!plan.clock.allows(ClockIdentity([8; 8])));
    }

    /// Review of #160, B4: a list from before the new identities refuses
    /// the clocks it was made to allow, so it is said.
    #[test]
    fn an_allow_list_with_old_identities_is_said() {
        let old = ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0x33, 0x44, 0x55]);
        let new = ClockIdentity([0x3a, 0xa3, 0xf8, 1, 2, 3, 4, 5]);
        let warn =
            |ids: &[ClockIdentity]| old_form_warning(&AllowedGrandmasters::new(ids).unwrap());
        assert_eq!(warn(&[new]), None);
        let said = warn(&[new, old]).expect("said");
        assert!(
            said.contains(&old.to_string()) && !said.contains(&new.to_string()),
            "{said}"
        );
        // From the running service, and after a change.
        let service = PtpService::unstarted(0);
        assert_eq!(service.allow_list_warning(), None);
        service.set_allowed_grandmasters(Some(vec![old])).unwrap();
        assert!(service.allow_list_warning().is_some());
        service.set_allowed_grandmasters(Some(vec![new])).unwrap();
        assert_eq!(service.allow_list_warning(), None);
    }

    #[test]
    fn the_allow_list_and_step_guard_are_set_at_run_time() {
        let service = PtpService::unstarted(0);
        let too_many: Vec<ClockIdentity> = (0..=crate::ordinary_clock::MAX_ALLOWED_GRANDMASTERS)
            .map(|i| ClockIdentity((i as u64).to_be_bytes()))
            .collect();
        assert_eq!(
            service.set_allowed_grandmasters(Some(too_many)),
            Err(TooManyGrandmasters {
                given: crate::ordinary_clock::MAX_ALLOWED_GRANDMASTERS + 1
            })
        );
        assert_eq!(
            service.set_allowed_grandmasters(Some(vec![ClockIdentity([7; 8])])),
            Ok(())
        );
        assert_eq!(service.set_allowed_grandmasters(None), Ok(()));
        service.set_max_step(Some(1_000_000));
        service.set_max_step(None);
        // Nothing held: nothing to accept, and nothing said.
        service.accept_step();
        let status = service.status();
        assert_eq!(status.step_held, None);
        assert!(status.refused_grandmasters.iter().all(Option::is_none));
        let mut cursor = 0;
        assert!(service.events(&mut cursor).is_empty());
    }

    #[test]
    fn the_minor_version_asked_reaches_the_clock() {
        for config in [
            PtpConfig::follow(0),
            PtpConfig::serve_by_quality(0),
            PtpConfig::serve_if_alone(0),
            PtpConfig::prefer(0, 100),
        ] {
            // IEEE 1588-2019 (PTP 2.1) unless asked otherwise.
            assert_eq!(config.ptp_minor_version, 1);
            for link in [LinkKind::Wired, LinkKind::Wireless] {
                let plan = Plan::new(&config, link, port_identity(3), true, TAI);
                assert_eq!(plan.clock.ptp_minor_version, 1);
                let mut asked = config;
                asked.ptp_minor_version = 0;
                let plan = Plan::new(&asked, link, port_identity(3), true, TAI);
                assert_eq!(plan.clock.ptp_minor_version, 0, "{config:?} {link:?}");
            }
        }
        // The older start, from `PtpOptions`, writes PTP 2.1 too unless
        // asked for 2.0, following or serving.
        for mut options in [PtpOptions::follow(0), PtpOptions::default()] {
            assert_eq!(options.ptp_minor_version, 1);
            for grandmaster in [false, true] {
                options.grandmaster = grandmaster;
                options.ptp_minor_version = 1;
                let legacy = Plan::legacy(&options, port_identity(3));
                assert_eq!(legacy.clock.ptp_minor_version, 1, "{options:?}");
                options.ptp_minor_version = 0;
                let legacy = Plan::legacy(&options, port_identity(3));
                assert_eq!(legacy.clock.ptp_minor_version, 0, "{options:?}");
            }
        }
    }

    /// IEEE 1588-2008 J.3.2, J.4.2: the port values configured are taken
    /// on the edges of their ranges and carried into the clock; one past
    /// an edge, or any under another profile, is refused with the reason.
    #[test]
    /// Review M2: the offset is taken from this machine's sources, and
    /// announced as valid only when one of them gave it.
    fn an_offset_not_known_is_never_announced_as_valid() {
        let config = PtpConfig::serve_by_quality(0);
        let known = net::TaiOffset {
            seconds: 37,
            known: true,
        };
        let unknown = net::TaiOffset {
            seconds: 37,
            known: false,
        };
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, known);
        assert!(plan.clock.utc_offset_valid);
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, unknown);
        assert!(!plan.clock.utc_offset_valid, "not known: not valid");
        let later = net::TaiOffset {
            seconds: 38,
            known: true,
        };
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, later);
        assert_eq!(plan.clock.utc_offset, 38);
        // Review M1: a made identity is renewed after a clash, a given one
        // never.
        assert!(plan.clock.renew_identity);
        let mut given = config;
        given.identity = Some(ClockIdentity([0x3a, 0xa3, 0xf8, 1, 2, 3, 4, 5]));
        let plan = Plan::new(&given, LinkKind::Wired, port_identity(3), true, later);
        assert!(!plan.clock.renew_identity);
    }

    #[test]
    fn port_intervals_are_checked_and_carried_into_the_clock() {
        for profile in [PtpProfile::Ieee1588E2E, PtpProfile::Ieee1588P2P] {
            let mut config = PtpConfig::follow(0);
            config.profile = profile;
            config.intervals.log_announce_interval = Some(4);
            config.intervals.log_sync_interval = Some(-1);
            config.intervals.log_min_delay_req_interval = Some(5);
            config.intervals.announce_receipt_timeout = Some(2);
            assert_eq!(profile_refusal(&config), None);
            let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
            assert_eq!(plan.clock.intervals, config.intervals);
            assert_eq!(plan.clock.log_announce_interval(), 4);
            assert_eq!(plan.clock.log_sync_interval(), -1);
            assert_eq!(plan.clock.log_min_delay_req_interval(), 5);
            assert_eq!(plan.clock.announce_receipt_timeout(), 2);
            let mut past = config;
            past.intervals.log_sync_interval = Some(2);
            let why = profile_refusal(&past).expect("refused");
            assert!(
                why.contains("logSyncInterval 2 is outside -1 to 1"),
                "{why}"
            );
            let mut past = config;
            past.intervals.announce_receipt_timeout = Some(11);
            let why = profile_refusal(&past).expect("refused");
            assert!(
                why.contains("announceReceiptTimeout 11 is outside 2 to 10"),
                "{why}"
            );
        }
        // Under the AES67 profiles: AES67-2023 A.2.2's ranges.
        for profile in [PtpProfile::Aes67Media, PtpProfile::Aes67Defaults] {
            let mut aes67 = PtpConfig::follow(0);
            aes67.profile = profile;
            aes67.intervals.log_announce_interval = Some(4);
            aes67.intervals.log_sync_interval = Some(-4);
            aes67.intervals.log_min_delay_req_interval = Some(1);
            aes67.intervals.announce_receipt_timeout = Some(10);
            assert_eq!(profile_refusal(&aes67), None, "{profile:?}");
            let plan = Plan::new(&aes67, LinkKind::Wired, port_identity(3), true, TAI);
            assert_eq!(plan.clock.log_sync_interval(), -4);
            assert_eq!(plan.clock.log_min_delay_req_interval(), 1);
            let mut past = aes67;
            past.intervals.log_sync_interval = Some(-5);
            let why = profile_refusal(&past).expect("refused");
            assert!(
                why.contains("logSyncInterval -5 is outside -4 to 1, the range AES67-2023 A.2.2"),
                "{why}"
            );
            let mut past = aes67;
            past.intervals.log_min_delay_req_interval = Some(2);
            let why = profile_refusal(&past).expect("refused");
            assert!(
                why.contains("logMinDelayReqInterval 2 is outside -3 to 1")
                    && why.contains("with logSyncInterval -4"),
                "{why}"
            );
        }
        let mut st = PtpConfig::follow(127);
        st.profile = PtpProfile::St2059_2;
        st.intervals.log_sync_interval = Some(0);
        let why = profile_refusal(&st).expect("refused");
        assert!(why.contains("outside -7 to -1"), "{why}");
        // logMinPdelayReqInterval by the Sync interval in force (6.5.2).
        st.intervals.log_sync_interval = Some(-7);
        for (log, taken) in [(-8, false), (-7, true), (-2, true), (-1, false)] {
            st.log_min_pdelay_req_interval = Some(log);
            let why = profile_refusal(&st);
            assert_eq!(why.is_none(), taken, "{log}: {why:?}");
        }
        let mut other = PtpConfig::follow(0);
        for (log, taken) in [(-1, false), (0, true), (5, true), (6, false)] {
            other.log_min_pdelay_req_interval = Some(log);
            assert_eq!(profile_refusal(&other).is_none(), taken, "{log}");
        }
    }

    /// IEEE 1588-2019 7.6.2.4: priority2 is any value, in every way of
    /// serving, 128 by default; and ST 2059-2 6.5.2's priority1 for a clock
    /// that only follows.
    #[test]
    fn priority2_is_carried_into_the_clock() {
        let planned = |config: &PtpConfig| {
            let clock = Plan::new(config, LinkKind::Wired, port_identity(3), true, TAI).clock;
            (clock.priority1, clock.priority2)
        };
        for (mut config, default) in [
            (PtpConfig::serve_by_quality(0), (250, 128)),
            (PtpConfig::prefer(0, 7), (7, 128)),
            (PtpConfig::serve_if_alone(0), (255, 255)),
            (PtpConfig::follow(0), (128, 128)),
        ] {
            assert_eq!(planned(&config), default);
            for priority2 in [0, 1, 254, 255] {
                config.priority2 = Some(priority2);
                assert_eq!(planned(&config), (default.0, priority2));
            }
        }
        let mut follower = PtpConfig::follow(127);
        follower.profile = PtpProfile::St2059_2;
        (follower.priority1, follower.priority2) = (Some(0), Some(255));
        assert_eq!(planned(&follower), (0, 255));
    }

    /// 9.2.6.9: a state decision at least once an Announce interval. Every
    /// pass makes one, with no message heard; passes are 10 ms apart at
    /// most, whatever is due, and the shortest interval is 125 ms.
    #[test]
    fn a_state_decision_is_made_at_every_pass() {
        for due in [None, Some(-5), Some(0), Some(1), Some(i64::MAX)] {
            assert!(until_next_pass(due, 0) <= Duration::from_millis(10));
        }
        let mut clock = OrdinaryClock::new(
            ClockConfig::by_quality(0, port_identity(3), true),
            ClockModel::fixed(0, 0),
        );
        clock.poll(0);
        clock.poll(5_999_999_999);
        assert_eq!(clock.status().role, Role::Listening);
        clock.poll(6_000_000_000);
        assert_eq!(clock.status().role, Role::Leader);
    }

    #[test]
    fn the_st_2059_2_profile_follows_only_and_refuses_to_be_asked_to_serve() {
        let mut config = PtpConfig::follow(PtpProfile::St2059_2.default_domain());
        config.profile = PtpProfile::St2059_2;
        assert_eq!(config.domain, 127);
        assert_eq!(profile_refusal(&config), None);
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
        assert_eq!(plan.clock.profile, PtpProfile::St2059_2);
        assert_eq!(plan.clock.domain, 127);
        assert!(!plan.clock.leader_capable);
        // Asked to serve, alone or by preference: refused, not run with
        // other parameters.
        for serve in [
            Serve::ByQuality,
            Serve::IfAlone,
            Serve::Prefer { priority1: 100 },
        ] {
            let asked = PtpConfig { serve, ..config };
            let why = profile_refusal(&asked).expect("refused");
            assert!(why.contains("ST 2059-2 profile is follow-only"), "{why}");
        }
        // Domains 0 to 127 only.
        for (domain, allowed) in [(0, true), (127, true), (128, false), (255, false)] {
            let asked = PtpConfig { domain, ..config };
            assert_eq!(profile_refusal(&asked).is_none(), allowed, "{domain}");
        }
        // AES67: any way of serving, in domains 0 to 127.
        for serve in [
            Serve::Never,
            Serve::ByQuality,
            Serve::IfAlone,
            Serve::Prefer { priority1: 1 },
        ] {
            let mut asked = PtpConfig::follow(127);
            asked.serve = serve;
            assert_eq!(asked.profile, PtpProfile::Aes67Media);
            assert_eq!(profile_refusal(&asked), None);
        }
    }

    /// AES67-2018 A.2.2: defaultDS.priority1 128 by default. Under
    /// [`PtpProfile::Aes67Defaults`] serving by quality is at 128; the
    /// default mode keeps a computer's 250 (a declared departure); asked
    /// for a priority1, either takes it.
    #[test]
    fn under_the_annex_a_defaults_serving_by_quality_is_at_priority1_128() {
        use crate::ordinary_clock::{COMPUTER_PRIORITY1, DEFAULT_PRIORITY};
        for (profile, priority1) in [
            (PtpProfile::Aes67Defaults, DEFAULT_PRIORITY),
            (PtpProfile::Aes67Media, COMPUTER_PRIORITY1),
        ] {
            let mut config = PtpConfig::serve_by_quality(profile.default_domain());
            config.profile = profile;
            assert_eq!(profile_refusal(&config), None);
            let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
            assert_eq!(plan.clock.priority1, priority1, "{profile:?}");
            assert_eq!(plan.clock.priority2, DEFAULT_PRIORITY, "{profile:?}");
            assert_eq!(plan.clock.domain, 0, "{profile:?}");
            assert!(plan.clock.leader_capable, "{profile:?}");
            config.serve = Serve::Prefer { priority1: 100 };
            let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
            assert_eq!(plan.clock.priority1, 100, "{profile:?}");
        }
    }

    /// IEEE 1588-2019 I.3.2 and I.4.2: priority1 and priority2 are 128
    /// unless set, read back from a clock that serves by its quality under
    /// either default profile, and from one that only follows.
    #[test]
    fn under_the_ieee_1588_default_profiles_the_priorities_are_128_unless_set() {
        use ptp::management::{self, action, id, DefaultDs, Management, Tlv};
        let read_back = |clock: ClockConfig| {
            let mut clock = OrdinaryClock::new(clock, ClockModel::fixed(0, 0));
            let request = management::write(&Management {
                header: ptp::Header {
                    message_type: ptp::MANAGEMENT,
                    domain: 0,
                    flags: 0,
                    correction: 0,
                    source: port_identity(9),
                    sequence_id: 1,
                    log_interval: management::LOG_INTERVAL_NONE,
                },
                target: PortIdentity::ALL,
                starting_boundary_hops: 1,
                boundary_hops: 1,
                action: action::GET,
                tlv: Tlv::Management {
                    id: id::DEFAULT_DATA_SET,
                    data: &[],
                },
            })
            .unwrap();
            let reply = clock.handle_message(&request, 0);
            match management::parse(&reply[0].bytes).unwrap().tlv {
                Tlv::Management { data, .. } => DefaultDs::parse(data).unwrap(),
                other => panic!("{other:?}"),
            }
        };
        for profile in [PtpProfile::Ieee1588E2E, PtpProfile::Ieee1588P2P] {
            for (config, follow_only) in [
                (PtpConfig::serve_by_quality(0), false),
                (PtpConfig::follow(0), true),
            ] {
                let config = PtpConfig { profile, ..config };
                assert_eq!(profile_refusal(&config), None);
                let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
                let default = read_back(plan.clock);
                assert_eq!(default.slave_only, follow_only, "{profile:?}");
                assert_eq!(
                    (default.priority1, default.priority2),
                    (128, 128),
                    "{profile:?}, follow-only {follow_only}"
                );
            }
        }
    }

    /// IEEE 1588-2019 7.1.4 (Table 2): the older start, from
    /// [`PtpOptions`], refuses the reserved domains too, before it opens
    /// anything.
    #[test]
    fn the_options_start_refuses_the_reserved_domains_128_to_255() {
        for domain in [128, 255] {
            let err = PtpService::start(Ipv4Addr::LOCALHOST, PtpOptions::follow(domain))
                .err()
                .expect("refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{domain}");
            assert!(err.to_string().contains("reserved"), "{err}");
        }
    }

    /// IEEE 1588-2019 7.1.4 (Table 2): with sdoId 0, domains 128 to 255
    /// are reserved. The AES67 media profile refuses them as the ST 2059-2
    /// profile does, whether following or serving.
    #[test]
    fn the_aes67_profile_refuses_the_reserved_domains_128_to_255() {
        for serve in [Serve::Never, Serve::ByQuality] {
            for (domain, allowed) in [
                (0, true),
                (127, true),
                (128, false),
                (200, false),
                (255, false),
            ] {
                let mut asked = PtpConfig::follow(domain);
                asked.serve = serve;
                assert_eq!(asked.profile, PtpProfile::Aes67Media);
                let why = profile_refusal(&asked);
                assert_eq!(why.is_none(), allowed, "{domain} {serve:?}");
                if let Some(why) = why {
                    assert!(why.contains("0 to 127"), "{why}");
                    assert!(why.contains("reserved"), "{why}");
                }
            }
        }
    }

    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_service_asked_to_serve_under_st_2059_2_does_not_start() {
        let mut config = PtpConfig::serve_if_alone(127);
        config.profile = PtpProfile::St2059_2;
        let network = TestNetwork {
            group: Ipv4Addr::new(239, 255, 80, 9),
            event_port: 41990,
            general_port: 41991,
            link: Some(LinkKind::Wired),
        };
        // Refused before any socket is opened.
        let error = PtpService::start_for_test(Ipv4Addr::LOCALHOST, config, network)
            .err()
            .expect("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("follow-only"), "{error}");
    }

    #[test]
    fn serving_by_quality_is_at_the_computer_priority1_with_the_true_quality() {
        use crate::ordinary_clock::{COMPUTER_PRIORITY1, DEFAULT_PRIORITY};
        let config = PtpConfig::serve_by_quality(7);
        assert_eq!(config.serve, Serve::ByQuality);
        assert_eq!((config.domain, config.ptp_minor_version), (7, 1));
        assert_eq!(config.profile, PtpProfile::Aes67Media);
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
        assert!(plan.clock.leader_capable);
        assert_eq!(plan.clock.domain, 7);
        assert_eq!(
            (plan.clock.priority1, plan.clock.priority2),
            (COMPUTER_PRIORITY1, DEFAULT_PRIORITY)
        );
        assert_eq!((COMPUTER_PRIORITY1, DEFAULT_PRIORITY), (250, 128));
        assert_eq!(plan.clock.quality, ClockQuality::free_running());
        assert_eq!(plan.refused, None);
        assert_eq!(
            Advertised::of(&plan.clock),
            Some(Advertised {
                priority1: 250,
                priority2: 128,
                quality: ClockQuality::free_running(),
            })
        );
        // The UTC offset as for a clock of last resort.
        assert!(plan.clock.utc_offset_valid);
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), false, TAI);
        assert!(!plan.clock.utc_offset_valid);
        // Off a wired link it only follows, says why, and advertises
        // nothing: no leading on Wi-Fi.
        for (link, why) in [
            (LinkKind::Wireless, NotServing::Wireless),
            (LinkKind::Unknown, NotServing::UnknownLink),
            (LinkKind::Absent, NotServing::UnknownLink),
        ] {
            let plan = Plan::new(&config, link, port_identity(3), true, TAI);
            assert!(!plan.clock.leader_capable, "{link:?}");
            assert_eq!(plan.refused, Some(why));
            assert_eq!(Advertised::of(&plan.clock), None);
        }
        // Its identity is the card's, as any serving clock's.
        assert!(takes_card_identity(Serve::ByQuality, LinkKind::Wired));
        assert!(takes_card_identity(Serve::IfAlone, LinkKind::Wired));
        assert!(!takes_card_identity(Serve::Never, LinkKind::Wired));
        // Follow-only clocks advertise nothing.
        let never = Plan::new(
            &PtpConfig::follow(0),
            LinkKind::Wired,
            port_identity(3),
            true,
            TAI,
        );
        assert_eq!(Advertised::of(&never.clock), None);
        let mut st2059 = ClockConfig::by_quality(0, port_identity(3), false);
        st2059.profile = PtpProfile::St2059_2;
        assert_eq!(Advertised::of(&st2059), None);
    }

    #[test]
    fn serve_if_alone_options_are_last_resort() {
        let config = PtpConfig::serve_if_alone(7);
        assert_eq!(config.serve, Serve::IfAlone);
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), true, TAI);
        let last_resort = ClockConfig::last_resort(7, port_identity(3), true);
        assert!(plan.clock.leader_capable);
        assert_eq!(plan.clock.domain, 7);
        assert_eq!(plan.clock.priority1, last_resort.priority1);
        assert_eq!(plan.clock.priority2, last_resort.priority2);
        assert_eq!((plan.clock.priority1, plan.clock.priority2), (255, 255));
        assert!(plan.clock.utc_offset_valid);
        assert_eq!(plan.refused, None);
        // Not kept to UTC, or serving a time the host gave: not valid.
        let plan = Plan::new(&config, LinkKind::Wired, port_identity(3), false, TAI);
        assert!(!plan.clock.utc_offset_valid);
        let mut given = config;
        given.own_time = Some(ClockModel::fixed(5, 1_000_000_000));
        let plan = Plan::new(&given, LinkKind::Wired, port_identity(3), true, TAI);
        assert!(!plan.clock.utc_offset_valid);
        assert_eq!(plan.own_time.ptp_ns(5), 1_000_000_000);
        // Refused: follows only, and says why.
        for (link, why) in [
            (LinkKind::Wireless, NotServing::Wireless),
            (LinkKind::Unknown, NotServing::UnknownLink),
        ] {
            let plan = Plan::new(&config, link, port_identity(3), true, TAI);
            assert!(!plan.clock.leader_capable, "{link:?}");
            assert_eq!(plan.refused, Some(why));
        }
        let prefer = Plan::new(
            &PtpConfig::prefer(0, 100),
            LinkKind::Unknown,
            port_identity(3),
            false,
            TAI,
        );
        assert!(!prefer.clock.leader_capable);
        assert_eq!(prefer.refused, Some(NotServing::UnknownLink));
        let prefer = Plan::new(
            &PtpConfig::prefer(0, 100),
            LinkKind::Wired,
            port_identity(3),
            false,
            TAI,
        );
        assert!(prefer.clock.leader_capable);
        assert_eq!((prefer.clock.priority1, prefer.clock.priority2), (100, 128));
        let never = Plan::new(
            &PtpConfig::follow(0),
            LinkKind::Wired,
            port_identity(3),
            true,
            TAI,
        );
        assert!(!never.clock.leader_capable);
        // Configured so: the clock's own status says it.
        assert_eq!(never.refused, None);
    }

    #[test]
    fn old_options_keep_their_meaning() {
        let mut options = PtpOptions::follow(4);
        let plan = Plan::legacy(&options, port_identity(2));
        assert!(!plan.clock.leader_capable);
        options.grandmaster = true;
        options.priority1 = 254;
        let plan = Plan::legacy(&options, port_identity(2));
        assert!(plan.clock.leader_capable);
        assert_eq!((plan.clock.priority1, plan.clock.priority2), (254, 128));
        assert!(plan.clock.utc_offset_valid);
        // Never refused by the link: the old way never asked.
        assert_eq!(plan.refused, None);
    }

    /// TAI − UTC known, as on a machine with a current leap second list.
    const TAI: net::TaiOffset = net::TaiOffset {
        seconds: 37,
        known: true,
    };

    fn claim_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("anyway-ptp-id-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_clock_that_may_serve_takes_the_cards_identity() {
        let dir = claim_dir("modes");
        let card = || Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let from_card = identity_claim::identity_in_slot(
            [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
            7,
            0,
            identity_claim::install_key().0,
        );
        let (id, stands_in, _claim) = identity_for(None, true, card, 7, &dir);
        assert_eq!(id.clock, from_card);
        assert!(!stands_in);
        // One that only follows is never named, and takes one for the run.
        assert_ne!(identity_for(None, false, card, 7, &dir).0.clock, from_card);
        let given = ClockIdentity([9; 8]);
        assert_eq!(
            identity_for(Some(given), true, card, 7, &dir).0.clock,
            given
        );
        assert_eq!(
            identity_for(Some(given), false, card, 7, &dir).0.clock,
            given
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn serving_modes_take_the_cards_identity_and_following_does_not() {
        for (serve, link, takes) in [
            (Serve::ByQuality, LinkKind::Wired, true),
            (Serve::IfAlone, LinkKind::Wired, true),
            (Serve::Prefer { priority1: 1 }, LinkKind::Wired, true),
            (Serve::Never, LinkKind::Wired, false),
            (Serve::ByQuality, LinkKind::Wireless, false),
            (Serve::ByQuality, LinkKind::Unknown, false),
        ] {
            assert_eq!(
                takes_card_identity(serve, link),
                takes,
                "{serve:?} {link:?}"
            );
        }
    }

    #[test]
    fn two_clocks_on_one_card_never_share_an_identity() {
        let dir = claim_dir("two");
        let card = || Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let (one, _, held_one) = identity_for(None, true, card, 0, &dir);
        let (two, stands_in, held_two) = identity_for(None, true, card, 0, &dir);
        assert_ne!(one.clock, two.clock);
        // The second is lasting too, so it is not told as made up.
        assert!(!stands_in);
        assert!(held_one.is_some() && held_two.is_some());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_run_identity_standing_in_for_a_lasting_one_is_told() {
        let dir = claim_dir("stands");
        let none = || None;
        let card = || Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        // Wanted and not to be had: told.
        assert!(identity_for(None, true, none, 0, &dir).1);
        // Had, given, or not wanted: nothing to tell.
        assert!(!identity_for(None, true, card, 0, &dir).1);
        assert!(!identity_for(Some(ClockIdentity([9; 8])), true, none, 0, &dir).1);
        assert!(!identity_for(None, false, none, 0, &dir).1);
        // Wanted, a card address given, but no slot can be checked: told.
        let missing = dir.join("not-there");
        assert!(identity_for(None, true, card, 0, &missing).1);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A service with no sockets and no threads, run by hand.
    /// A record of sleeps of a test's own, which only it fakes.
    fn private_monitor() -> &'static SleepMonitor {
        Box::leak(Box::new(SleepMonitor::new()))
    }

    /// The card's clock is on the leader's time only while each of these is
    /// so: whoever reads it is told a leader's name by it.
    #[test]
    fn the_card_is_held_only_while_nothing_speaks_against_it() {
        use crate::follower::LockState;
        let (hardware, _) = crate::timestamping::service::tests::card(0.0, 0.0, true);
        let card = HardwareStatus {
            held: true,
            ..hardware.status()
        };
        let plan = Plan::new(
            &PtpConfig::follow(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let mut status = by_hand(plan).status();
        status.role = Role::Follower;
        status.follower.state = LockState::Locked;
        assert!(holds_card_clock(&card, &status));
        for change in [
            (|card: &mut HardwareStatus| card.steering = false) as fn(&mut HardwareStatus),
            |card| card.held = false,
            |card| card.fallen_back = true,
            |card| card.failing = true,
        ] {
            let mut card = card;
            change(&mut card);
            assert!(!holds_card_clock(&card, &status), "{card:?}");
        }
        for change in [
            (|status: &mut ClockStatus| status.role = Role::Leader) as fn(&mut ClockStatus),
            |status| status.follower.state = LockState::Locking,
            |status| status.step_held = Some(5_000_000_000),
        ] {
            let mut status = status;
            change(&mut status);
            assert!(!holds_card_clock(&card, &status), "{status:?}");
        }
    }

    fn by_hand(plan: Plan) -> PtpService {
        PtpService {
            clock: Arc::new(Shared::new_on(
                OrdinaryClock::new(plan.clock, plan.own_time),
                plan.clock.domain,
                private_monitor(),
            )),
            stop: Arc::new(AtomicBool::new(true)),
            kernel_timestamps: false,
            interface: Ipv4Addr::LOCALHOST,
            asked_to_lead: false,
            started_ns: local_now_ns(),
            on_link_only: false,
            domain: plan.clock.domain,
            refused: plan.refused,
            link: plan.link,
            away: Arc::default(),
            rejoins: Arc::default(),
            resets: Arc::default(),
            identity_this_run_only: false,
            identity_claim: None,
            dscp_warning: None,
            marking_lost: Arc::default(),
            on_link_warning: None,
            advertised: None,
            by_address: None,
            leads: Arc::default(),
        }
    }

    /// On a socket the card stamps, what the card does not is counted for
    /// how it was timed, and said: by the kernel, by the middle of the send
    /// call, or not at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn departures_the_card_does_not_stamp_are_counted_for_how_they_were_timed() {
        let plan = Plan::new(
            &PtpConfig::prefer(101, 100),
            LinkKind::Wired,
            port_identity(0x31),
            false,
            TAI,
        );
        let service = by_hand(plan);
        let clock = &service.clock;
        let to = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = to.local_addr().unwrap().port();
        // The card that never stamps: this socket asks it for nothing.
        let (hardware, _) = crate::timestamping::service::tests::card(0.0, 0.0, false);
        let sockets = |kernel: bool, hardware: &Arc<Hardware>| {
            let event = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            if kernel {
                crate::timestamping::linux::enable_timestamping(&event, false).unwrap();
            }
            Sockets {
                by_address: None,
                event,
                general: UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
                network: Network {
                    group: Ipv4Addr::LOCALHOST,
                    pdelay_group: Ipv4Addr::LOCALHOST,
                    event_port: port,
                    general_port: port,
                    ttl: 0,
                },
                hardware: Some(hardware.clone()),
                general_marking: Mutex::new(()),
                marking_lost: Default::default(),
            }
        };
        let send = |sockets: &Sockets, report: Sent| {
            let mut bytes = vec![0u8; 44];
            bytes[0] = match report {
                Sent::Sync(_) => ptp::SYNC,
                _ => ptp::DELAY_REQ,
            };
            let transmit = Transmit {
                port: Port::Event,
                bytes,
                report: Some(report),
                group: Group::Primary,
                to: None,
            };
            sockets.send(clock, vec![transmit], None);
            let s = service.departure_stamps();
            (s.card, s.kernel, s.middle, s.dropped)
        };
        let hardware = Arc::new(hardware);
        let bare = sockets(false, &hardware);
        // A Sync's Follow_Up goes, on the middle of its call.
        assert_eq!(send(&bare, Sent::Sync(1)), (0, 0, 1, 0));
        assert!(service.departure_stamps().uncertainty_ns.is_some());
        // A Delay_Req is asked again instead.
        assert_eq!(send(&bare, Sent::DelayReq(1)), (0, 0, 1, 1));
        // Until the service has fallen back from the card.
        let mut n = 2;
        while !hardware.status().fallen_back {
            send(&bare, Sent::DelayReq(n));
            n += 1;
            assert!(n < 100);
        }
        let before = service.departure_stamps();
        let after = send(&bare, Sent::DelayReq(n));
        assert_eq!(after, (0, 0, 2, before.dropped));
        // And where the kernel stamps, by that.
        let kernel = sockets(true, &hardware);
        *recover(&hardware.keys) = Default::default();
        assert_eq!(
            send(&kernel, Sent::DelayReq(n + 1)),
            (0, 1, 2, before.dropped)
        );
    }

    #[test]
    fn the_clock_property_says_how_this_clock_stands_before_any_leader() {
        let plan = Plan::new(
            &PtpConfig::serve_by_quality(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let advertised = Advertised::of(&plan.clock);
        let mut service = by_hand(plan);
        service.advertised = advertised;
        let property = service.clock_property();
        assert_eq!(property.role, Role::Listening);
        assert_eq!(property.identity, port_identity(5).clock);
        assert!(property.leader.is_none() && property.leader_port.is_none());
        assert_eq!((property.offset_ns, property.jitter_ns), (None, None));
        assert_eq!(property.steadiness, Steadiness::default());
        assert_eq!(property.timestamping, Timestamping::Software);
        let advertised = property.advertised.unwrap();
        assert_eq!((advertised.priority1, advertised.priority2), (250, 128));
        // Not measured: not computed; accuracy unknown (no hardware
        // timestamps).
        assert_eq!(advertised.quality, ClockQuality::free_running());
        service.kernel_timestamps = true;
        assert_eq!(service.clock_property().timestamping, Timestamping::Kernel);
    }

    #[test]
    fn the_clock_property_while_following_a_better_clock_and_once_measured() {
        let plan = Plan::new(
            &PtpConfig::serve_by_quality(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let advertised = Advertised::of(&plan.clock);
        let mut service = by_hand(plan);
        service.advertised = advertised;
        // A grandmaster at priority1 128, wired to the service by hand.
        let grandmaster = port_identity(1);
        let mut leader = OrdinaryClock::new(
            ClockConfig::preferred(0, grandmaster, 128, 128),
            ClockModel::fixed(0, 2_000_000_000_000),
        );
        let mut now = 0i64;
        let mut step = |now: i64| {
            let mut to_service: Vec<Vec<u8>> = Vec::new();
            let mut due = leader.poll(now);
            while let Some(transmit) = due.pop() {
                if let Some(report) = transmit.report {
                    due.extend(leader.sent(report, now));
                }
                to_service.push(transmit.bytes);
            }
            let mut replies = service.clock.with_at(|| now, |c| c.poll(now));
            for bytes in to_service {
                let at = now + 100_000;
                replies.extend(
                    service
                        .clock
                        .with_at(|| at, |c| c.handle_message(&bytes, at)),
                );
            }
            {
                let at = now + 100_000;
                for reply in replies {
                    if let Some(report) = reply.report {
                        service
                            .clock
                            .with_at(|| at, |c| c.sent_between(report, at, at + 4_000));
                    }
                    for answer in leader.handle_message(&reply.bytes, at + 100_000) {
                        let at = at + 200_000;
                        service
                            .clock
                            .with_at(|| at, |c| c.handle_message(&answer.bytes, at));
                    }
                }
            }
        };
        for _ in 0..150 {
            now += 100_000_000;
            step(now);
        }
        let property = service.clock_property();
        assert_eq!(property.role, Role::Follower);
        assert_eq!(
            property.leader.map(|a| a.grandmaster),
            Some(grandmaster.clock)
        );
        assert_eq!(property.leader_port, Some(grandmaster));
        assert!(property.path_delay_ns.is_some());
        assert!(property.jitter_ns.is_some() && property.offset_ns.is_some());
        // Locked, not yet measured for half a minute: not computed.
        assert_eq!(
            property
                .advertised
                .unwrap()
                .quality
                .offset_scaled_log_variance,
            0xffff
        );
        for _ in 0..600 {
            now += 100_000_000;
            step(now);
        }
        let property = service.clock_property();
        let variance = property
            .advertised
            .unwrap()
            .quality
            .offset_scaled_log_variance;
        assert!(variance < 0x8000, "{variance:#x}");
        assert_eq!(
            property.steadiness.measured_against,
            Some(grandmaster.clock)
        );
        // The departures (4 µs calls) count: at least (2 µs)².
        assert!(property.steadiness.kept_s2.unwrap() >= 4e-12);
    }

    /// Follows a leader with 8 Syncs a second and as many Delay_Reqs, each
    /// message handed on as the sockets' threads do it, for `seconds`. The way
    /// takes 10 us, and `late(ns, towards the leader)` ns more; our own `call(n)`th
    /// send call takes so long, and the message leaves as it begins. Gives, at every
    /// 10 ms: the time, s; the state; how far off the time given is; and how far
    /// it is said to be.
    fn followed_through_the_service(
        seconds: i64,
        late: impl Fn(i64, bool) -> i64,
        call: impl Fn(i64) -> i64,
    ) -> Vec<(f64, LockState, Option<i64>, Option<i64>)> {
        const AHEAD_NS: i64 = 2_000_000_000_000;
        let plan = Plan::new(
            &PtpConfig::follow(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let service = by_hand(plan);
        let mut leader = OrdinaryClock::new(
            ClockConfig::preferred(0, port_identity(1), 128, 128),
            ClockModel::fixed(0, AHEAD_NS),
        );
        // What is on its way: when it is there, to the leader, the message.
        let mut under_way: Vec<(i64, bool, Vec<u8>)> = Vec::new();
        let mut looks = Vec::new();
        let (mut calls, mut ended) = (0, 0);
        for tick in 0..seconds * 100 {
            let now = tick * 10_000_000;
            let mut sent: Vec<(i64, bool, Vec<u8>)> = Vec::new();
            loop {
                under_way.sort_by_key(|(at, ..)| *at);
                if under_way.first().is_none_or(|(at, ..)| *at > now) {
                    break;
                }
                let (at, to_leader, message) = under_way.remove(0);
                // Read, and stamped, once the call is over.
                let at = if to_leader { at } else { at.max(ended + 2_000) };
                let replies = if to_leader {
                    leader.handle_message(&message, at)
                } else {
                    let kind = message[0] & 0x0f;
                    let general = kind == ptp::ANNOUNCE || kind == ptp::DELAY_RESP;
                    let port = if general { Port::General } else { Port::Event };
                    let heard = service.clock.hear_message(|| at, port, &message, at, None);
                    heard.expect("no sleep").0
                };
                sent.extend(replies.into_iter().map(|t| (at, !to_leader, t.bytes)));
                for (at, to_leader, mut message) in sent.drain(..) {
                    if message[0] & 0x0f == ptp::DELAY_RESP {
                        message[33] = -3i8 as u8;
                    }
                    let there = at + 10_000 + late(at, to_leader);
                    under_way.push((there, to_leader, message));
                }
            }
            let mut due: Vec<_> = leader.poll(now).into_iter().map(|t| (false, t)).collect();
            let own = service.clock.with_at(|| now, |clock| clock.poll(now));
            due.extend(own.into_iter().map(|t| (true, t)));
            while let Some((to_leader, transmit)) = due.pop() {
                if let Some(report) = transmit.report {
                    let more = if to_leader {
                        calls += 1;
                        let after = now + call(calls);
                        ended = after;
                        service
                            .clock
                            .with_at(|| now, |clock| clock.sent_between(report, now, after))
                    } else {
                        leader.sent(report, now)
                    };
                    due.extend(more.into_iter().map(|t| (to_leader, t)));
                }
                let message = transmit.bytes;
                under_way.push((now + 10_000 + late(now, to_leader), to_leader, message));
            }
            let status = service.clock.with_at(|| now, |clock| clock.status());
            let given = service.clock.with_at(|| now, |clock| clock.clock());
            let off = given.map(|given| given.ptp_ns(now) - now - AHEAD_NS);
            let follower = status.follower;
            looks.push((
                now as f64 / 1e9,
                follower.state,
                off,
                follower.time_error_ns,
            ));
        }
        looks
    }

    /// The way to the leader held up by 26 ms, through the service: a right time
    /// is kept, and one is had again. Before, no path delay was ever taken again
    /// ("locking" for good), as the service reads every measurement of a Sync.
    #[test]
    fn a_lock_is_had_again_after_a_way_that_was_too_long() {
        const S: i64 = 1_000_000_000;
        // For 5 s, once locked.
        let held_up = |at: i64, to_leader| {
            if to_leader && (20 * S..25 * S).contains(&at) {
                26_000_000
            } else {
                0
            }
        };
        for (t, state, off, _) in followed_through_the_service(60, held_up, |_| 2_000) {
            if t > 15.0 {
                assert_eq!(state, LockState::Locked, "{t} s");
                assert!(off.unwrap().abs() < 10_000, "{t} s: {off:?} ns");
            }
        }
        // From the start: no path delay to use until it is over.
        let at_first = |at: i64, to_leader| {
            if to_leader && at < 30 * S {
                26_000_000
            } else {
                0
            }
        };
        for (t, state, off, _) in followed_through_the_service(60, at_first, |_| 2_000) {
            if (15.0..30.0).contains(&t) {
                assert_eq!(state, LockState::Locking, "{t} s");
            } else if t > 32.0 {
                assert_eq!(state, LockState::Locked, "{t} s");
                assert!(off.unwrap().abs() < 10_000, "{t} s: {off:?} ns");
            }
        }
    }

    /// A computer whose send stamps are taken at the middle of the call: one call
    /// that was held up makes its Delay_Req look quicker than any was. The time is
    /// right, and stays locked. And where every call is a long one, it locks too.
    #[test]
    fn a_long_send_call_does_not_make_it_unsure() {
        let jitter = |at: i64, _| at / 10_000 % 7 * 500;
        let now_and_then = |n| {
            if n % 97 == 0 {
                500_000
            } else {
                4_000 + n % 5 * 1_000
            }
        };
        let always = |n| 30_000 + n % 7 * 10_000;
        type Call = Box<dyn Fn(i64) -> i64>;
        let calls: [(&str, i64, Call); 2] = [
            ("one in 97 of 0.5 ms", 15_000, Box::new(now_and_then)),
            ("30 to 90 us each", 40_000, Box::new(always)),
        ];
        for (name, most, call) in calls {
            for (t, state, off, said) in followed_through_the_service(400, jitter, call) {
                if t > 15.0 {
                    assert_eq!(state, LockState::Locked, "{name}: {t} s, {said:?}");
                    assert!(off.unwrap().abs() < most, "{name}: {t} s: {off:?} ns");
                    assert!(off.unwrap().abs() < said.unwrap() + 5_000, "{name}: {t} s");
                }
            }
        }
    }

    /// Longer by 0.4 to 12 ms, through the service: never off by more than it
    /// says, but for the first Syncs that show it, and locked again.
    #[test]
    fn a_longer_way_is_said_through_the_service() {
        for (by, both_ways) in [
            (400_000, true),
            (3_000_000, true),
            (12_000_000, true),
            (3_000_000, false),
        ] {
            let longer = |at: i64, to_leader: bool| {
                let on = (20_000_000_000..60_000_000_000).contains(&at);
                if on && (both_ways || !to_leader) {
                    by
                } else {
                    0
                }
            };
            let mut short = Vec::new();
            let mut wrong = Vec::new();
            let looks = followed_through_the_service(240, longer, |_| 2_000);
            for &(t, state, off, said) in &looks {
                let Some(off) = off.filter(|_| t > 15.0) else {
                    continue;
                };
                if state == LockState::Locked && off.abs() > 500_000 {
                    wrong.push((t, off));
                }
                if off.abs() > said.unwrap_or(0) + 20_000 {
                    short.push((t, state, off, said));
                }
            }
            // Nor with a lock that is claimed again after it.
            assert!(wrong.is_empty(), "locked, {by} {both_ways}: {wrong:?}");
            // At the change and at the change back, four Syncs each.
            assert!(
                short.len() <= 100,
                "{by} {both_ways}: {} {:?}",
                short.len(),
                &short[..20]
            );
            let &(_, state, off, _) = looks.last().unwrap();
            assert_eq!(state, LockState::Locked, "{by} {both_ways}");
            assert!(off.unwrap().abs() < 10_000, "{by} {both_ways}: {off:?}");
        }
    }

    /// Polls the service's clock every 100 ms for `seconds`, from `*now`.
    fn run(service: &PtpService, now: &mut i64, seconds: i64) {
        for _ in 0..seconds * 10 {
            *now += 100_000_000;
            let at = *now;
            let _ = service.clock.with_at(|| at, |clock| clock.poll(at));
        }
    }

    #[test]
    fn after_a_sleep_a_queued_message_is_discarded_and_the_socket_drained() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = socket.local_addr().unwrap();
        for _ in 0..5 {
            socket.send_to(b"stale", to).unwrap();
        }
        let plan = Plan::new(
            &PtpConfig::follow(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let service = by_hand(plan);
        let handed = std::cell::Cell::new(0);
        let hand = || {
            service
                .clock
                .with_message(Port::Event, |_| handed.set(handed.get() + 1))
        };
        assert!(hand().is_some());
        service.clock.monitor().fake_sleep_for_test(276_000_000_000);
        // The pass that notices: the message it came with is not handed on,
        // nor any other on either port until its socket is drained.
        assert!(hand().is_none());
        assert!(hand().is_none());
        assert!(service.clock.with_message(Port::General, |_| ()).is_none());
        std::thread::sleep(Duration::from_millis(20));
        service.clock.drain_if_asked(Port::Event, &socket);
        assert_eq!(service.clock.discarded.load(Ordering::Relaxed), 5);
        assert!(hand().is_some());
        assert_eq!(handed.get(), 2);
        // Drained to the last: the next read waits.
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        assert!(socket.recv_from(&mut [0; 16]).is_err());
        // Asked once: a second look drains nothing more.
        service.clock.drain_if_asked(Port::Event, &socket);
        assert_eq!(service.status().stale_discarded, 5);
    }

    #[test]
    fn what_came_in_is_counted_by_why_it_was_refused() {
        let plan = Plan::new(
            &PtpConfig::follow(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let service = by_hand(plan);
        let delay_req = |domain: u8, first_octet: u8| {
            let mut bytes = ptp::write(
                &ptp::Header {
                    message_type: ptp::DELAY_REQ,
                    domain,
                    flags: 0,
                    correction: 0,
                    source: port_identity(8),
                    sequence_id: 1,
                    log_interval: 0x7f,
                },
                &ptp::Message::DelayReq { origin_ns: 0 },
            )
            .unwrap();
            bytes[0] = first_octet;
            bytes
        };
        let counts = service.receive_counts();
        assert_eq!(counts, ReceiveCounts::default());
        service.clock.classify(&[1, 2, 3]);
        assert_eq!(
            service.receive_counts().last_refusal,
            Some(Refusal::Malformed)
        );
        service.clock.classify(&delay_req(9, ptp::DELAY_REQ));
        assert_eq!(
            service.receive_counts().last_refusal,
            Some(Refusal::OtherDomain)
        );
        service.clock.classify(&delay_req(0, 0x10 | ptp::DELAY_REQ));
        let counts = service.receive_counts();
        assert_eq!(counts.last_refusal, Some(Refusal::NotForUs));
        assert_eq!(
            (counts.malformed, counts.other_domain, counts.not_for_us),
            (1, 1, 1)
        );
        assert_eq!((counts.accepted, counts.announces_heard), (0, 0));
        for code in 1..=6 {
            let why = Refusal::from_code(code).unwrap();
            assert_eq!(why.code(), code);
        }
    }

    /// Datagrams sent to a real service's sockets on loopback, through its
    /// receiving threads: each is counted once, in one place, and the
    /// types and own Announces are told apart.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn every_datagram_is_counted_once_through_the_real_receive_path() {
        let network = TestNetwork {
            group: Ipv4Addr::new(239, 255, 80, 11),
            event_port: 41996,
            general_port: 41997,
            link: Some(LinkKind::Wired),
        };
        let service =
            PtpService::start_for_test(Ipv4Addr::LOCALHOST, PtpConfig::follow(0), network)
                .expect("starts on loopback");
        let own = service.status().identity;
        let header = |kind: u8, domain: u8, source: ClockIdentity| ptp::Header {
            message_type: kind,
            domain,
            flags: 0,
            correction: 0,
            source: PortIdentity {
                clock: source,
                port: 1,
            },
            sequence_id: 1,
            log_interval: 0,
        };
        let announce = |source: ClockIdentity| {
            let body = ptp::Message::Announce(ptp::Announce {
                origin_ns: 0,
                utc_offset: 37,
                priority1: 128,
                clock_class: 6,
                clock_accuracy: 0x21,
                variance: 0x4e5d,
                priority2: 128,
                grandmaster: source,
                steps_removed: 0,
                time_source: 0x20,
            });
            ptp::write(&header(ptp::ANNOUNCE, 0, source), &body).unwrap()
        };
        let other = ClockIdentity([7; 8]);
        let sync = ptp::write(
            &header(ptp::SYNC, 0, other),
            &ptp::Message::Sync { origin_ns: 0 },
        )
        .unwrap();
        let other_domain = ptp::write(
            &header(ptp::DELAY_REQ, 9, other),
            &ptp::Message::DelayReq { origin_ns: 0 },
        )
        .unwrap();
        let mut not_for_us = announce(other);
        not_for_us[0] |= 0x10;
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let event = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 41996);
        let general = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 41997);
        sender.send_to(&sync, event).unwrap();
        sender.send_to(&other_domain, event).unwrap();
        sender.send_to(&[1, 2, 3], event).unwrap();
        sender.send_to(&announce(other), general).unwrap();
        sender.send_to(&announce(own), general).unwrap();
        sender.send_to(&not_for_us, general).unwrap();
        let sent = 6;
        let began = std::time::Instant::now();
        while service.receive_counts().received < sent && began.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Let anything still in flight land, then read.
        std::thread::sleep(Duration::from_millis(300));
        let counts = service.receive_counts();
        // The service may also hear its own Delay_Req sent back (accepted).
        assert!(counts.received >= sent, "{counts:?}");
        assert_eq!(
            counts.received,
            counts.off_link_discarded
                + counts.stale_read
                + counts.malformed
                + counts.other_domain
                + counts.not_for_us
                + counts.accepted,
            "{counts:?}"
        );
        assert_eq!(
            (
                counts.malformed,
                counts.other_domain,
                counts.not_for_us,
                counts.off_link_discarded,
                counts.stale_read
            ),
            (1, 1, 1, 0, 0),
            "{counts:?}"
        );
        assert!(counts.accepted >= 3, "{counts:?}");
        assert_eq!(
            (
                counts.announces_heard,
                counts.own_announces,
                counts.syncs_heard
            ),
            (1, 1, 1),
            "{counts:?}"
        );
        assert_eq!(
            counts.last_arrival_index, counts.expected_index,
            "{counts:?}"
        );
        assert!(counts.expected_index.is_some());
    }

    /// IEEE 1588-2008 D.2 and 1588-2019 C.2 (backlog F68): a unicast
    /// general message to a manager goes to the UDP source port of the
    /// request it answers. A manager on a port of the system's choosing
    /// (not the general port, as linuxptp's pmc holds) gets its answers
    /// there, through a real service's sockets on loopback: a GET of
    /// DEFAULT_DATA_SET, and a SET of NULL_PTP_MANAGEMENT (1588-2008
    /// 15.5.3.1.1), each a RESPONSE with the request's sequenceId.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_manager_on_any_port_gets_its_answer_on_that_port() {
        use ptp::management::{self, action, id, DefaultDs, Management, Tlv};
        let network = TestNetwork {
            group: Ipv4Addr::new(239, 255, 80, 12),
            event_port: 41986,
            general_port: 41987,
            link: Some(LinkKind::Wired),
        };
        let service =
            PtpService::start_for_test(Ipv4Addr::LOCALHOST, PtpConfig::follow(0), network)
                .expect("starts on loopback");
        let own = service.status().identity;
        let manager = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = manager.local_addr().unwrap().port();
        assert_ne!(port, network.general_port);
        manager
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let me = PortIdentity {
            clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x77]),
            port: 1,
        };
        let request = |act: u8, asked: u16, sequence_id: u16| {
            management::write(&Management {
                header: ptp::Header {
                    message_type: ptp::MANAGEMENT,
                    domain: 0,
                    flags: 0,
                    correction: 0,
                    source: me,
                    sequence_id,
                    log_interval: management::LOG_INTERVAL_NONE,
                },
                target: PortIdentity::ALL,
                starting_boundary_hops: 0,
                boundary_hops: 0,
                action: act,
                tlv: Tlv::Management {
                    id: asked,
                    data: &[],
                },
            })
            .unwrap()
        };
        let general = SocketAddrV4::new(Ipv4Addr::LOCALHOST, network.general_port);
        // Asks until answered (the service's threads may not be reading
        // yet), for at most 5 s; returns the answer.
        let ask = |bytes: &[u8], sequence_id: u16| -> Vec<u8> {
            let began = std::time::Instant::now();
            let mut buf = [0u8; 1500];
            while began.elapsed() < Duration::from_secs(5) {
                manager.send_to(bytes, general).unwrap();
                while let Ok((n, _)) = manager.recv_from(&mut buf) {
                    if let Ok(m) = management::parse(&buf[..n]) {
                        if m.header.sequence_id == sequence_id && m.target == me {
                            return buf[..n].to_vec();
                        }
                    }
                }
            }
            panic!(
                "no answer on port {port}: {:?}",
                service.status().management
            );
        };
        let reply = ask(&request(action::GET, id::DEFAULT_DATA_SET, 1), 1);
        let m = management::parse(&reply).unwrap();
        assert_eq!(m.action, action::RESPONSE);
        assert_eq!(m.header.source.clock, own);
        let Tlv::Management { id: asked, data } = m.tlv else {
            panic!("{:?}", m.tlv)
        };
        assert_eq!(asked, id::DEFAULT_DATA_SET);
        let default = DefaultDs::parse(data).unwrap();
        // `PtpConfig::follow`: follow-only, so clockClass 255 (F70).
        assert!(default.slave_only);
        assert_eq!(default.clock_class, 255);

        let reply = ask(&request(action::SET, id::NULL_PTP_MANAGEMENT, 2), 2);
        let m = management::parse(&reply).unwrap();
        assert_eq!(m.action, action::RESPONSE);
        assert_eq!(
            m.tlv,
            Tlv::Management {
                id: id::NULL_PTP_MANAGEMENT,
                data: &[]
            }
        );
    }

    #[test]
    fn a_sleep_is_noticed_on_the_next_pass_and_shown_in_the_snapshot() {
        let plan = Plan::new(
            &PtpConfig::serve_if_alone(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let service = by_hand(plan);
        let mut now = 0;
        run(&service, &mut now, 10);
        let before = service.try_status_snapshot().unwrap();
        assert!(before.serving && before.locked);
        assert_eq!((before.generation, before.resumes), (0, 0));
        let mut cursor = 0;
        let _ = service.events(&mut cursor);

        service.clock.monitor().fake_sleep_for_test(276_000_000_000);
        run(&service, &mut now, 1);
        let asleep = service.try_status_snapshot().unwrap();
        assert!(!asleep.serving && !asleep.locked);
        assert_eq!(asleep.grandmaster, None);
        assert_eq!((asleep.generation, asleep.resumes), (0, 1));
        assert_eq!(service.try_clock(), Some(None));
        assert_eq!(asleep, said_by(&service.status(), 0));
        let events: Vec<PtpEvent> = service
            .events(&mut cursor)
            .iter()
            .map(|t| t.event)
            .collect();
        // The system's own reading moves by a few nanoseconds between reads.
        let near = |ns: i64| (ns - 276_000_000_000).abs() < 1_000_000;
        assert!(
            matches!(events[..], [PtpEvent::Resumed { slept_ns }] if near(slept_ns)),
            "{events:?}"
        );

        // Listens as at start, then serves again, one generation on.
        run(&service, &mut now, 7);
        let after = service.try_status_snapshot().unwrap();
        assert!(after.serving && after.locked);
        assert_eq!((after.generation, after.resumes), (1, 1));
        let events: Vec<PtpEvent> = service
            .events(&mut cursor)
            .iter()
            .map(|t| t.event)
            .collect();
        assert!(
            matches!(
                events[..],
                [
                    PtpEvent::Serving { carried_on: false },
                    PtpEvent::TimeStepped { by_ns }
                ] if near(by_ns)
            ),
            "{events:?}"
        );
    }

    #[test]
    fn events_cursor_sees_each_event_once() {
        let plan = Plan::new(
            &PtpConfig::serve_if_alone(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let service = by_hand(plan);
        let (mut now, mut first, mut second) = (0, 0, 0);
        assert!(service.events(&mut first).is_empty());
        run(&service, &mut now, 10);
        let seen = service.events(&mut first);
        assert_eq!(
            seen.iter().map(|timed| timed.event).collect::<Vec<_>>(),
            vec![PtpEvent::Serving { carried_on: false }]
        );
        assert!(service.events(&mut first).is_empty());
        // Another reader with its own cursor sees them too.
        assert_eq!(service.events(&mut second), seen);
        assert!(service.status().serving());
        assert!(service.clock().is_some());
    }

    #[test]
    fn a_refused_link_says_why_in_status() {
        for (link, why) in [
            (LinkKind::Wireless, NotServing::Wireless),
            (LinkKind::Absent, NotServing::UnknownLink),
        ] {
            let plan = Plan::new(
                &PtpConfig::serve_if_alone(0),
                link,
                port_identity(5),
                false,
                TAI,
            );
            let service = by_hand(plan);
            assert_eq!(service.link(), link);
            let mut now = 0;
            run(&service, &mut now, 10);
            let status = service.status();
            assert!(!status.serving());
            assert_eq!(status.not_serving, Some(why));
            assert!(service.clock().is_none());
            assert!(service.events(&mut 0).is_empty());
        }
        let never = by_hand(Plan::new(
            &PtpConfig::follow(0),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        ));
        assert_eq!(never.status().not_serving, Some(NotServing::FollowOnly));
    }

    #[test]
    fn a_unicast_delay_resp_carries_the_unicast_flag_and_a_multicast_one_does_not() {
        let resp = ptp::write(
            &ptp::Header {
                message_type: ptp::DELAY_RESP,
                domain: 0,
                flags: 0,
                correction: 0,
                source: port_identity(8),
                sequence_id: 1,
                log_interval: 0,
            },
            &ptp::Message::DelayResp {
                receive_ns: 5,
                requesting: port_identity(9),
            },
        )
        .unwrap();
        let (header, _) = ptp::parse(&resp).unwrap();
        assert_eq!(header.flags & UNICAST_FLAG, 0);
        let unicast = to_unicast(resp.clone());
        let (header, message) = ptp::parse(&unicast).unwrap();
        assert_eq!(header.flags, UNICAST_FLAG);
        assert_eq!(unicast[6] & 0x04, 0x04, "octet 0 bit 2");
        assert_eq!(unicast[7], 0);
        assert!(matches!(message, ptp::Message::DelayResp { .. }));
        // Only the flag differs.
        assert_eq!(&unicast[8..], &resp[8..]);
        assert_eq!(&unicast[..6], &resp[..6]);
        // Other messages, and short ones, are left as they are.
        let mut sync = resp.clone();
        sync[0] = (sync[0] & 0xf0) | ptp::SYNC;
        assert_eq!(to_unicast(sync.clone()), sync);
        assert_eq!(to_unicast(vec![0x09]), vec![0x09]);
    }

    #[test]
    fn a_unicast_delay_req_is_answered_unicast() {
        let delay_req = ptp::write(
            &ptp::Header {
                message_type: ptp::DELAY_REQ,
                domain: 0,
                flags: 0,
                correction: 0,
                source: port_identity(8),
                sequence_id: 1,
                log_interval: 0x7f,
            },
            &ptp::Message::DelayReq { origin_ns: 0 },
        )
        .unwrap();
        let follower = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 20), ptp::EVENT_PORT);
        let to = |destination| net::Addressing {
            source: Some(follower),
            destination,
            ..Default::default()
        };
        let here = Ipv4Addr::new(192, 0, 2, 10);
        let general = ptp::GENERAL_PORT;
        // The Delay_Resp goes to the follower's general port (IEEE
        // 1588-2008 D.2; 2019 C.2), not the event port it asked from.
        let delay_resp_to = SocketAddrV4::new(*follower.ip(), general);
        assert_eq!(
            reply_to(&delay_req, to(Some(here)), general),
            Some(delay_resp_to)
        );
        assert_eq!(
            reply_to(&delay_req, to(Some(ptp::MULTICAST)), general),
            None
        );
        // Not told where it was sent: to the group, as always.
        assert_eq!(reply_to(&delay_req, to(None), general), None);
        let mut sync = delay_req.clone();
        sync[0] = (sync[0] & 0xf0) | ptp::SYNC;
        assert_eq!(reply_to(&sync, to(Some(here)), general), None);
        assert_eq!(reply_to(&[], to(Some(here)), general), None);
        // A management request: by unicast to its sender whatever its
        // mode (SMPTE ER 1009:2023 5.8, 5.9), at the port it came from
        // (1588-2008 D.2; 2019 C.2), and with the flag set.
        let mut management = delay_req.clone();
        management[0] = (management[0] & 0xf0) | ptp::MANAGEMENT;
        let manager = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 30), 50_123);
        for destination in [Some(here), Some(ptp::MULTICAST), None] {
            let from = |source| net::Addressing {
                source: Some(source),
                destination,
                ..Default::default()
            };
            assert_eq!(
                reply_to(&management, from(follower), general),
                Some(follower)
            );
            assert_eq!(reply_to(&management, from(manager), general), Some(manager));
        }
        let unknown = net::Addressing {
            source: None,
            destination: Some(ptp::MULTICAST),
            ..Default::default()
        };
        assert_eq!(reply_to(&management, unknown, general), None);
        let no_port = net::Addressing {
            source: Some(SocketAddrV4::new(*manager.ip(), 0)),
            destination: Some(here),
            ..Default::default()
        };
        assert_eq!(reply_to(&management, no_port, general), None);
        assert_eq!(to_unicast(management)[6] & 0x04, 0x04);
    }

    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_test_clock_refuses_an_interface_other_than_loopback() {
        if crate::env_alias::var("ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK").is_ok() {
            return;
        }
        let network = TestNetwork {
            group: Ipv4Addr::new(239, 255, 80, 1),
            event_port: 41990,
            general_port: 41991,
            link: Some(LinkKind::Wired),
        };
        // A documentation address: refused before any socket is opened.
        let refused = PtpService::start_for_test(
            Ipv4Addr::new(192, 0, 2, 1),
            PtpConfig::serve_if_alone(0),
            network,
        );
        let error = refused.err().expect("refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("loopback only"), "{error}");
    }

    #[test]
    fn a_run_unique_identity_is_an_eli_on_the_administrator_cid() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let id = identity_for(None, false, || None, 0, &std::env::temp_dir())
                .0
                .clock
                .0;
            // 3A-A3-F8: locally administered, not a group, the ELI quadrant.
            assert_eq!(id[..3], [0x3a, 0xa3, 0xf8], "{id:02x?}");
            seen.insert(id);
        }
        assert!(seen.len() > 60, "40 random bits a run");
    }

    #[test]
    fn unicast_replies_stay_on_the_link() {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let network = Network {
            ttl: 0,
            ..PTP_NETWORK
        };
        configure_socket(&socket, Ipv4Addr::LOCALHOST, network).unwrap();
        let socket = SockRef::from(&socket);
        assert_eq!(socket.ttl_v4().unwrap(), 1);
        assert_eq!(socket.multicast_ttl_v4().unwrap(), 0);
    }

    #[test]
    fn other_socket_errors_pass_through_with_the_port() {
        let busy = io::Error::from(io::ErrorKind::AddrInUse);
        let error = port_error(busy, ptp::GENERAL_PORT);
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(error.to_string().contains("320"), "{error}");
    }

    /// An Announce from the clock `byte`, better the lower `priority1`.
    fn announce_from(byte: u8, priority1: u8, sequence_id: u16) -> Vec<u8> {
        ptp::write(
            &ptp::Header {
                message_type: ptp::ANNOUNCE,
                domain: 0,
                flags: 0,
                correction: 0,
                source: port_identity(byte),
                sequence_id,
                log_interval: 0,
            },
            &ptp::Message::Announce(ptp::Announce {
                origin_ns: 0,
                utc_offset: 37,
                priority1,
                clock_class: 248,
                clock_accuracy: 0xfe,
                variance: 0xffff,
                priority2: 128,
                grandmaster: ClockIdentity([byte; 8]),
                steps_removed: 0,
                time_source: 0xa0,
            }),
        )
        .unwrap()
    }

    /// What the snapshot should say of what `status()` says.
    fn said_by(status: &ClockStatus, domain: u8) -> StatusSnapshot {
        StatusSnapshot {
            grandmaster: status.grandmaster(),
            domain,
            locked: status.locked(),
            serving: status.serving(),
            generation: status.generation,
            resumes: status.resumes,
        }
    }

    #[test]
    fn the_status_snapshot_follows_a_grandmaster_change_in_one_pass() {
        // A follower, driven one pass at a time: after each, the snapshot
        // says what `status()` says, with no waiting between.
        let follower = by_hand(Plan::new(
            &PtpConfig::follow(0),
            LinkKind::Wired,
            port_identity(0xf0),
            false,
            TAI,
        ));
        let first = follower
            .try_status_snapshot()
            .expect("no write is under way");
        assert_eq!(first, said_by(&follower.status(), 0));
        assert_eq!(first.grandmaster, None);
        assert!(!first.locked && !first.serving);

        let mut now = 0;
        let mut announce = |service: &PtpService, byte: u8, priority1: u8, seq: u16| {
            now += 100_000_000;
            let (bytes, at) = (announce_from(byte, priority1, seq), now);
            service.clock.with(|clock| clock.handle_message(&bytes, at));
            let seen = service.try_status_snapshot().unwrap();
            assert_eq!(seen, said_by(&service.status(), 0));
            seen
        };
        // The first leader too is followed once it qualifies, on its
        // second Announce (IEEE 1588-2019 9.3.2.5).
        let unqualified = announce(&follower, 0x10, 100, 1);
        assert_eq!(unqualified.grandmaster, None);
        let one = announce(&follower, 0x10, 100, 2);
        assert_eq!(one.grandmaster, Some(ClockIdentity([0x10; 8])));
        // A better clock is followed once it qualifies: on its second
        // Announce.
        let held = announce(&follower, 0x20, 50, 1);
        assert_eq!(held.grandmaster, Some(ClockIdentity([0x10; 8])));
        let two = announce(&follower, 0x20, 50, 2);
        assert_eq!(two.grandmaster, Some(ClockIdentity([0x20; 8])));
        // The pass that loses the leader (nothing heard for 10 s) says so.
        let mut at = now;
        for _ in 0..100 {
            at += 100_000_000;
            let _ = follower.clock.with(|clock| clock.poll(at));
            assert_eq!(
                follower.try_status_snapshot().unwrap(),
                said_by(&follower.status(), 0)
            );
        }
        assert_eq!(follower.try_status_snapshot().unwrap().grandmaster, None);
    }

    #[test]
    fn a_serving_clock_is_serving_and_locked_in_the_snapshot() {
        let plan = Plan::new(
            &PtpConfig::serve_if_alone(3),
            LinkKind::Wired,
            port_identity(5),
            false,
            TAI,
        );
        let service = by_hand(plan);
        let before = service.try_status_snapshot().unwrap();
        assert!(!before.serving && !before.locked);
        assert_eq!(before.domain, 3);
        let mut now = 0;
        run(&service, &mut now, 10);
        let after = service.try_status_snapshot().unwrap();
        assert!(after.serving && after.locked);
        assert_eq!(after.grandmaster, Some(ClockIdentity([5; 8])));
        assert_eq!(after, said_by(&service.status(), 3));
    }

    #[test]
    fn a_reader_never_waits_and_never_sees_a_torn_status() {
        // One writer changes the grandmaster, the flags and the generation
        // together, as "all bytes of one number"; a reader that sees any
        // value must see one that was written whole.
        let shared = Arc::new(Shared::new(
            OrdinaryClock::new(
                ClockConfig::follow_only(0, port_identity(1)),
                ClockModel::fixed(0, 0),
            ),
            0,
        ));
        let done = Arc::new(AtomicBool::new(false));
        let writer = {
            let (shared, done) = (shared.clone(), done.clone());
            std::thread::spawn(move || {
                let mut n = 1u64;
                while !done.load(Ordering::Relaxed) {
                    let byte = (n % 250) as u8 + 1;
                    shared.status.write(
                        StatusSnapshot {
                            grandmaster: Some(ClockIdentity([byte; 8])),
                            domain: byte,
                            locked: n.is_multiple_of(2),
                            serving: n.is_multiple_of(3),
                            generation: u64::from_be_bytes([byte; 8]),
                            resumes: u64::from_le_bytes([byte; 8]),
                        }
                        .to_words(),
                    );
                    n += 1;
                }
                n
            })
        };
        let (mut reads, mut busy, mut slow) = (0u64, 0u64, 0u64);
        let mut slowest = std::time::Duration::ZERO;
        let until = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < until {
            let started = std::time::Instant::now();
            let seen = shared.status.try_read().map(StatusSnapshot::from_words);
            let took = started.elapsed();
            slowest = slowest.max(took);
            if took > Duration::from_millis(1) {
                slow += 1;
            }
            match seen {
                // The value it starts with, before the writer's first.
                Some(snapshot) if snapshot.grandmaster.is_none() => reads += 1,
                Some(snapshot) => {
                    reads += 1;
                    let byte = snapshot.domain;
                    assert_eq!(snapshot.grandmaster, Some(ClockIdentity([byte; 8])));
                    assert_eq!(snapshot.generation, u64::from_be_bytes([byte; 8]));
                    assert_eq!(snapshot.resumes, u64::from_le_bytes([byte; 8]));
                }
                None => busy += 1,
            }
        }
        done.store(true, Ordering::Relaxed);
        let writes = writer.join().unwrap();
        eprintln!(
            "{reads} reads whole, {busy} while a write was under way, {writes} writes, \
             slowest read {slowest:?}, {slow} over 1 ms"
        );
        assert!(reads > 1_000, "{reads} reads");
        // A read waits for nothing: it is a few loads, never a sleep or a
        // lock. One slow read proves nothing either way: a shared machine
        // may deschedule the reading thread in the middle of any read
        // (93.9 ms seen on a CI runner). A read that slept or took a lock
        // the writer holds would be slow often, so: fewer than 1 in 1000
        // of the attempts over 1 ms.
        let attempts = reads + busy;
        assert!(
            slow * 1_000 < attempts,
            "{slow} of {attempts} reads over 1 ms (slowest {slowest:?})"
        );
    }
}
