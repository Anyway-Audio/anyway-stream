// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Hardware timestamps for PTP: whether a network card can give them,
//! and the pieces that use them, kept free of I/O so that they can be
//! tested without such a card.
//!
//! **What changes with them.** A software stamp is taken by this program
//! or the kernel some way from the wire, and carries the delays of the
//! driver and the scheduler in between. A card with a PTP hardware clock
//! (PHC, `/dev/ptpN` on Linux: the Raspberry Pi 5, CM4 and CM5 built-in
//! ports, Intel i210 and i226 such as on a TimeHAT) stamps an event
//! message as it passes its own MAC, close to the message timestamp point
//! IEEE 1588-2019 7.3.4.1 names, on its own clock. This module decides
//! whether that can be had ([`plan`], from what the card states it can do,
//! [`Capabilities`]), brings the card's stamps onto this machine's local
//! clock ([`PhcMap`]) so that the rest of the PTP code, which runs on the
//! local clock throughout, is unchanged, and can steer the card's clock to
//! the time followed ([`servo::PiServo`]).
//!
//! **One clock for every stamp.** 1588-2019 7.3.4.3 asks that the stamps
//! of all event messages come from one clock (the timestamping clock).
//! With hardware stamps on, an event message from another machine that
//! arrives without one is not used for timing, and a departure whose stamp
//! does not come back is counted (see [`HardwareStatus`]). Messages
//! between PTP programs on one machine never pass a card, so both ways of
//! them are timed in software here. Not yet the other way: a follower on
//! this machine of this clock serving with the card's stamps gets Syncs
//! whose Follow_Ups carry the card's departure stamps, and Delay_Resps
//! with software ones (a few microseconds of the card's latency, on that
//! follower's offset). A stamp taken before a step of the card's clock is
//! never converted after it.
//!
//! **One-step and two-step.** A one-step leader has the card write the
//! Sync's departure into the Sync itself (9.5.9.4); a two-step one sends
//! it in a Follow_Up (9.5.9.5, 9.5.10). Receiving, both are handled, with
//! or without hardware stamps. Sending, this library is two-step always:
//! a card's one-step mode writes the time of its own clock, so it can only
//! serve while that clock carries the time served, which the
//! [`servo`] does not do when serving. Whether a card could
//! ([`Capabilities::one_step_sync`]) is reported, so that a later version
//! can use it.
//!
//! **Peer to peer.** The card filter asked for ([`plan`]) stamps the peer
//! delay messages (11.4) too, and a departure's stamp is matched by its message type
//! and sequence, not assumed to be a Sync or a Delay_Req; the peer delay
//! mechanism itself is not implemented.
//!
//! Only Linux offers hardware stamps here (Linux's ioctls and socket options); on macOS, iOS,
//! Windows and elsewhere the software path is the only one, and
//! [`plan`] is not asked.

// Its decisions are built and tested everywhere, and called on Linux.
#[cfg(test)]
mod card_cases;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod check;
pub(crate) mod departures;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod keep;
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(all(feature = "test-hooks", target_os = "linux"))]
#[doc(hidden)]
pub mod pretend;
pub(crate) mod service;
pub mod servo;

pub use departures::DepartureStamps;

pub use service::{CardStep, HardwareStatus};

// The Linux interface's numbers (include/uapi/linux/net_tstamp.h), kept
// here so that the decisions below build and are tested everywhere.

/// `SOF_TIMESTAMPING_TX_HARDWARE`: the card can stamp departures.
pub const SOF_TX_HARDWARE: u32 = 1 << 0;
/// `SOF_TIMESTAMPING_TX_SOFTWARE`: the driver stamps departures in
/// software.
pub const SOF_TX_SOFTWARE: u32 = 1 << 1;
/// `SOF_TIMESTAMPING_RX_HARDWARE`: the card can stamp arrivals.
pub const SOF_RX_HARDWARE: u32 = 1 << 2;
/// `SOF_TIMESTAMPING_RX_SOFTWARE`: the kernel stamps arrivals in software.
pub const SOF_RX_SOFTWARE: u32 = 1 << 3;
/// `SOF_TIMESTAMPING_SOFTWARE`: software stamps are reported.
pub const SOF_SOFTWARE: u32 = 1 << 4;
/// `SOF_TIMESTAMPING_RAW_HARDWARE`: hardware stamps are reported, on the
/// card's clock.
pub const SOF_RAW_HARDWARE: u32 = 1 << 6;

/// `HWTSTAMP_TX_OFF`.
pub const TX_OFF: u32 = 0;
/// `HWTSTAMP_TX_ON`: stamp departures that ask (two-step).
pub const TX_ON: u32 = 1;
/// `HWTSTAMP_TX_ONESTEP_SYNC`: also write a Sync's departure into it.
pub const TX_ONESTEP_SYNC: u32 = 2;

/// `HWTSTAMP_FILTER_NONE`.
pub const FILTER_NONE: u32 = 0;
/// `HWTSTAMP_FILTER_ALL`: every packet.
pub const FILTER_ALL: u32 = 1;
/// `HWTSTAMP_FILTER_SOME`: some, the driver says no more.
pub const FILTER_SOME: u32 = 2;
/// `HWTSTAMP_FILTER_PTP_V2_L4_EVENT`: PTPv2 event messages over UDP.
pub const FILTER_PTP_V2_L4_EVENT: u32 = 6;
/// `HWTSTAMP_FILTER_PTP_V2_L4_SYNC`: PTPv2 Syncs over UDP.
pub const FILTER_PTP_V2_L4_SYNC: u32 = 7;
/// `HWTSTAMP_FILTER_PTP_V2_L4_DELAY_REQ`: PTPv2 Delay_Reqs over UDP.
pub const FILTER_PTP_V2_L4_DELAY_REQ: u32 = 8;
/// `HWTSTAMP_FILTER_PTP_V2_EVENT`: PTPv2 event messages, any transport.
pub const FILTER_PTP_V2_EVENT: u32 = 12;
/// `HWTSTAMP_FILTER_PTP_V2_SYNC`: PTPv2 Syncs, any transport.
pub const FILTER_PTP_V2_SYNC: u32 = 13;
/// `HWTSTAMP_FILTER_PTP_V2_DELAY_REQ`: PTPv2 Delay_Reqs, any transport.
pub const FILTER_PTP_V2_DELAY_REQ: u32 = 14;

/// Whether to use a network card's hardware timestamps, for
/// [`crate::ptp_service::PtpConfig::hardware_timestamps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum HardwareTimestamps {
    /// Use them where the card offers them and the system allows them
    /// (Linux; the card set up already, or this program allowed to set it
    /// up, and its clock readable); stamp in software otherwise, saying
    /// why ([`Refusal`]). The default.
    #[default]
    Auto,
    /// Never: software stamps, as before hardware stamps were supported.
    Off,
    /// Only them: the service does not start where they cannot be had,
    /// and says why.
    Required,
}

/// What a network card says it can do for timestamps: Linux's
/// `ethtool -T` (`ETHTOOL_GET_TS_INFO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    /// The `SOF_TIMESTAMPING_*` flags it supports ([`SOF_TX_HARDWARE`]
    /// and the rest).
    pub so_timestamping: u32,
    /// The index of its PTP hardware clock (`/dev/ptpN`), if it has one.
    pub phc_index: Option<u32>,
    /// The `HWTSTAMP_TX_*` modes it supports, as bits (bit 1 << mode).
    pub tx_types: u32,
    /// The `HWTSTAMP_FILTER_*` filters it supports, as bits.
    pub rx_filters: u32,
}

impl Capabilities {
    /// Whether it can stamp arrivals and departures in hardware and report
    /// them on its own clock.
    pub fn hardware(&self) -> bool {
        let needed = SOF_TX_HARDWARE | SOF_RX_HARDWARE | SOF_RAW_HARDWARE;
        self.so_timestamping & needed == needed
            && self.phc_index.is_some()
            && self.tx_types & (1 << TX_ON) != 0
    }

    /// Whether it could write a Sync's departure into the Sync itself
    /// (one-step, IEEE 1588-2019 9.5.9.4). Reported; not used (see the
    /// module's description).
    pub fn one_step_sync(&self) -> bool {
        self.tx_types & (1 << TX_ONESTEP_SYNC) != 0
    }

    fn supports_filter(&self, filter: u32) -> bool {
        filter < 32 && self.rx_filters & (1 << filter) != 0
    }
}

/// How a card's hardware stamping is set: Linux's `hwtstamp_config`, read
/// with `SIOCGHWTSTAMP` and set with `SIOCSHWTSTAMP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardSetting {
    /// `HWTSTAMP_TX_*`.
    pub tx_type: u32,
    /// `HWTSTAMP_FILTER_*`.
    pub rx_filter: u32,
}

/// What the card of the interface holding `interface` can do, and how it
/// is set now when that can be read: for a host to show (as `ethtool -T`
/// and `hwstamp_ctl` would) and to decide with [`plan`]. Linux only;
/// elsewhere an error of kind [`std::io::ErrorKind::Unsupported`].
pub fn card(interface: std::net::Ipv4Addr) -> std::io::Result<(Capabilities, Option<CardSetting>)> {
    #[cfg(target_os = "linux")]
    {
        let name = linux::interface_name(interface)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        Ok((linux::capabilities(&name)?, linux::card_setting(&name).ok()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// Whether the arrivals a card stamps under `filter` include every event
/// message this clock times: Syncs, and Delay_Reqs too when it may serve
/// (`serving`). [`FILTER_SOME`] says nothing of which, so it does not.
pub fn filter_covers(filter: u32, serving: bool) -> bool {
    match filter {
        FILTER_ALL | FILTER_PTP_V2_L4_EVENT | FILTER_PTP_V2_EVENT => true,
        FILTER_PTP_V2_L4_SYNC | FILTER_PTP_V2_SYNC => !serving,
        _ => false,
    }
}

/// Whether a card stamping arrivals under `wide` stamps every message it
/// would under `narrow` too: the filters a setting already in place may be
/// widened to without taking anything from the program that set it.
/// [`FILTER_ALL`] includes every filter; [`FILTER_PTP_V2_EVENT`] every
/// PTPv2 one, over UDP or Ethernet; [`FILTER_PTP_V2_L4_EVENT`] the PTPv2
/// ones over UDP.
pub fn filter_includes(wide: u32, narrow: u32) -> bool {
    const L2_EVENT: u32 = 9;
    const L2_SYNC: u32 = 10;
    const L2_DELAY_REQ: u32 = 11;
    narrow == FILTER_NONE
        || wide == narrow
        || wide == FILTER_ALL
        || (wide == FILTER_PTP_V2_EVENT
            && matches!(
                narrow,
                FILTER_PTP_V2_L4_EVENT
                    | FILTER_PTP_V2_L4_SYNC
                    | FILTER_PTP_V2_L4_DELAY_REQ
                    | L2_EVENT
                    | L2_SYNC
                    | L2_DELAY_REQ
                    | FILTER_PTP_V2_SYNC
                    | FILTER_PTP_V2_DELAY_REQ
            ))
        || (wide == FILTER_PTP_V2_L4_EVENT
            && matches!(narrow, FILTER_PTP_V2_L4_SYNC | FILTER_PTP_V2_L4_DELAY_REQ))
}

/// Whether a card stamping under `filter` is meant to stamp an arriving
/// PTP message of type `message_type` (its low four bits of octet 0): an
/// event message (Sync 0, Delay_Req 1, Pdelay_Req 2, Pdelay_Resp 3) the
/// filter names. One it does not name coming unstamped is no fault of
/// the card.
pub fn filter_stamps(filter: u32, message_type: u8) -> bool {
    match filter {
        FILTER_ALL | FILTER_PTP_V2_L4_EVENT | FILTER_PTP_V2_EVENT => message_type <= 3,
        FILTER_PTP_V2_L4_SYNC | FILTER_PTP_V2_SYNC => message_type == 0,
        FILTER_PTP_V2_L4_DELAY_REQ | FILTER_PTP_V2_DELAY_REQ => message_type == 1,
        _ => false,
    }
}

/// Why hardware timestamps are not used, and software ones are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// [`HardwareTimestamps::Off`] was asked for.
    Off,
    /// The clock follows by address ([`crate::ptp_unicast`]): its messages
    /// are timed in software so far.
    ByAddress,
    /// Not on this system: only Linux offers them here.
    NotOnThisSystem,
    /// The interface is not known, or the system would not say what its
    /// card can do (the error number, when there was one).
    NoCapabilities(Option<i32>),
    /// The card has no PTP hardware clock, or does not stamp in hardware
    /// both ways (as on loopback, Wi-Fi, a USB adapter, a virtual card).
    NotOffered,
    /// The card stamps in hardware, but none of its filters stamps every
    /// event message this clock times ([`filter_covers`]).
    NoFilter,
    /// The card is not set up to stamp and this program may not set it up:
    /// that needs `CAP_NET_ADMIN`.
    NotPermitted,
    /// The driver refused the setting (the error number), or gave a
    /// filter that does not cover what is timed.
    DriverRefused(Option<i32>),
    /// The card's clock (`/dev/ptpN`) could not be opened or read (the
    /// error number): its file's permissions, most often.
    ClockUnreadable(Option<i32>),
    /// The card is set up by another program in a way this clock cannot
    /// use and must not change (the card's setting is the whole card's):
    /// one-step stamping (kept for the program that asked for it), or a
    /// filter that no wider filter the card has includes.
    SetByAnotherProgram(CardSetting),
    /// The card's setting could not be read (`SIOCGHWTSTAMP`, the error
    /// number): it may be another program's, so it is not written over
    /// unseen.
    SettingUnreadable(Option<i32>),
    /// While running: messages of PTP 2.`minor` that must be timed arrive
    /// without the card's stamp, under the widest filter to be had. Linux's
    /// filters name "PTP version 2", and some cards then pass over 2.1.
    ArrivalsUnstamped {
        /// Their minorVersionPTP.
        minor: u8,
    },
    /// While running: as [`Refusal::ArrivalsUnstamped`], where the card has a
    /// filter not yet tried and this program may not set it: that needs
    /// `CAP_NET_ADMIN`.
    ArrivalsNotPermitted {
        /// Their minorVersionPTP.
        minor: u8,
    },
    /// While running: the card's stamps of messages sent do not come.
    DeparturesUnstamped,
}

impl Refusal {
    /// A sentence for a person: why, and what to do.
    pub fn explain(self) -> String {
        match self {
            Refusal::Off => "hardware timestamps were turned off".into(),
            Refusal::ByAddress => "a clock followed by address is timed in software so far; \
                 the network card's stamps are used by multicast only"
                .into(),
            Refusal::NotOnThisSystem => "hardware timestamps are used on Linux only".into(),
            Refusal::NoCapabilities(errno) => format!(
                "the system would not say what this interface's card can stamp{}",
                errno_words(errno)
            ),
            Refusal::NotOffered => "this interface's card has no PTP hardware clock \
                 (ethtool -T shows none), so arrivals and departures are stamped in software"
                .into(),
            Refusal::NoFilter => "this interface's card stamps in hardware, but none of its \
                 receive filters stamps every PTP event message"
                .into(),
            Refusal::NotPermitted => "the card is not set up to stamp PTP messages and this \
                 program may not set it up: give it cap_net_admin (setcap), or set the card \
                 up beforehand (hwstamp_ctl -i IFACE -t 1 -r 1)"
                .into(),
            Refusal::DriverRefused(errno) => format!(
                "the card's driver refused to stamp PTP messages{}",
                errno_words(errno)
            ),
            Refusal::SetByAnotherProgram(setting) => format!(
                "the card is set up for timestamps by another program (transmit mode {}, \
                 receive filter {}) in a way this clock cannot use, and it is left as it is",
                setting.tx_type, setting.rx_filter
            ),
            Refusal::SettingUnreadable(errno) => format!(
                "the card's timestamp setting could not be read{}, so it is left as it is \
                 (another program may have set it); stamps are taken in software",
                errno_words(errno)
            ),
            Refusal::ClockUnreadable(errno) => format!(
                "the card's PTP hardware clock could not be opened or read{}; allow this user to \
                 read /dev/ptpN (and write it to steer it)",
                errno_words(errno)
            ),
            Refusal::ArrivalsUnstamped { minor } => format!(
                "the network card does not stamp the PTP 2.{minor} messages that arrive, under \
                 any setting to be had"
            ),
            Refusal::ArrivalsNotPermitted { minor } => format!(
                "the network card does not stamp the PTP 2.{minor} messages that arrive as it \
                 is set, and this program may not set it: give it cap_net_admin (setcap), or \
                 have the card stamp every packet (sudo hwstamp_ctl -i IFACE -t 1 -r 1)"
            ),
            Refusal::DeparturesUnstamped => {
                "the network card gives no stamps of the PTP messages sent".into()
            }
        }
    }
}

fn errno_words(errno: Option<i32>) -> String {
    match errno {
        Some(errno) => format!(" ({})", std::io::Error::from_raw_os_error(errno)),
        None => String::new(),
    }
}

/// What to do to stamp in hardware, decided by [`plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// The card's clock, `/dev/ptp<phc_index>`.
    pub phc_index: u32,
    /// The setting to ask the driver for, or `None` when the card is set
    /// up well enough already (by another program, or an earlier run).
    pub set: Option<CardSetting>,
    /// The filter the card stamps arrivals under, once set.
    pub rx_filter: u32,
    /// [`Capabilities::one_step_sync`].
    pub one_step_capable: bool,
}

/// The filters asked for, best first: every packet, then every PTPv2 event
/// message over UDP (what is sent here), then over any transport; and, for a
/// clock that only follows, Syncs alone.
///
/// **Why every packet.** The other filters name "PTP version 2", and a card
/// may then pass over PTP 2.1, as a Raspberry Pi 5's does: none of a 2.1
/// leader's Syncs is stamped, and a 2.1 follower's Delay_Req is never
/// answered. Asked for at once, the card is set once, before anything is
/// timed, and not again under a running clock: a new setting drops the link
/// on some cards. The kernel stamps each arriving packet in software anyway
/// once any socket asks for stamps, and cards such as Intel's i210 have no
/// other filter. Where stamping everything is too much for a card, a setting
/// made beforehand (`hwstamp_ctl -r 12`) is kept, for as long as it stamps
/// what is timed. And a card that offers "all" and then stamps nothing under
/// it (as the data sheet of Intel's 82574 reads) is set by the running
/// service to PTP's filter instead.
const FILTERS: [u32; 5] = [
    FILTER_ALL,
    FILTER_PTP_V2_L4_EVENT,
    FILTER_PTP_V2_EVENT,
    FILTER_PTP_V2_L4_SYNC,
    FILTER_PTP_V2_SYNC,
];

/// The setting for a card that is set as `current`, which names what is
/// timed, and yet passes it over: every packet stamped. Nothing is taken
/// from the program that set it. `None` where the card has no such filter,
/// has it already, or stamps in one step for another program.
pub(crate) fn widened(caps: Capabilities, current: CardSetting) -> Option<CardSetting> {
    (current.tx_type == TX_ON
        && current.rx_filter != FILTER_ALL
        && caps.supports_filter(FILTER_ALL))
    .then_some(CardSetting {
        tx_type: TX_ON,
        rx_filter: FILTER_ALL,
    })
}

/// Whether, and how, to stamp in hardware on a card that can do `caps` and
/// is set as `current` (when it could be read), for a clock that may serve
/// (`serving`: Delay_Reqs must be stamped too) or only follows.
///
/// The card's setting is the whole card's, so one in place (anything but
/// off) is another program's (ptp4l, chrony) as much as this one's:
/// - it is kept as it is when it covers what this clock times (and widened
///   by the running service to every packet if the card then passes over
///   what the filter names);
/// - a one-step setting is never replaced; a clock that only follows can
///   use it (its Delay_Reqs are stamped as in two-step), one that may
///   serve cannot (its Syncs' departures would not be given back);
/// - otherwise it is widened only to a filter that includes it
///   ([`filter_includes`]: [`FILTER_ALL`] or [`FILTER_PTP_V2_EVENT`]),
///   with departures stamped ([`TX_ON`]), or left alone and refused
///   ([`Refusal::SetByAnotherProgram`]).
///
/// A card that is off gets the best filter it has: every packet, where it
/// offers that. The service puts the setting back as it was when it ends.
pub fn plan(
    caps: Capabilities,
    current: Option<CardSetting>,
    serving: bool,
) -> Result<Plan, Refusal> {
    let Some(phc_index) = caps.phc_index.filter(|_| caps.hardware()) else {
        return Err(Refusal::NotOffered);
    };
    let one_step_capable = caps.one_step_sync();
    let plan = |set: Option<CardSetting>, rx_filter| Plan {
        phc_index,
        set,
        rx_filter,
        one_step_capable,
    };
    let in_place = current.filter(|c| !(c.tx_type == TX_OFF && c.rx_filter == FILTER_NONE));
    if let Some(current) = in_place {
        let covers = filter_covers(current.rx_filter, serving);
        if current.tx_type == TX_ON && covers {
            return Ok(plan(None, current.rx_filter));
        }
        if current.tx_type != TX_ON && current.tx_type != TX_OFF {
            // One-step (or a mode newer than this): kept.
            return if covers && !serving {
                Ok(plan(None, current.rx_filter))
            } else {
                Err(Refusal::SetByAnotherProgram(current))
            };
        }
        if covers {
            // Receive stamps only: departures turned on, the filter kept.
            return Ok(plan(
                Some(CardSetting {
                    tx_type: TX_ON,
                    rx_filter: current.rx_filter,
                }),
                current.rx_filter,
            ));
        }
        let wider = [FILTER_ALL, FILTER_PTP_V2_EVENT]
            .into_iter()
            .find(|&filter| {
                caps.supports_filter(filter)
                    && filter_includes(filter, current.rx_filter)
                    && filter_covers(filter, serving)
            });
        return match wider {
            Some(filter) => Ok(plan(
                Some(CardSetting {
                    tx_type: TX_ON,
                    rx_filter: filter,
                }),
                filter,
            )),
            None => Err(Refusal::SetByAnotherProgram(current)),
        };
    }
    let rx_filter = FILTERS
        .into_iter()
        .find(|&filter| caps.supports_filter(filter) && filter_covers(filter, serving))
        .ok_or(Refusal::NoFilter)?;
    Ok(plan(
        Some(CardSetting {
            tx_type: TX_ON,
            rx_filter,
        }),
        rx_filter,
    ))
}

/// What the driver gave back for the setting asked: drivers may widen a
/// filter (to [`FILTER_ALL`], say), which is fine, or narrow it, which is
/// not.
pub fn accept_reply(given: CardSetting, serving: bool) -> Result<u32, Refusal> {
    if given.tx_type == TX_ON && filter_covers(given.rx_filter, serving) {
        Ok(given.rx_filter)
    } else {
        Err(Refusal::DriverRefused(None))
    }
}

/// One reading of a card's clock against the local clock
/// ([`crate::net::local_now_ns`]): the card's time, and the local time
/// it was read at, within `window_ns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrossStamp {
    /// The card's clock, ns.
    pub phc_ns: i64,
    /// The local clock at the same instant, ns.
    pub local_ns: i64,
    /// How wide the bracket of local readings around it was, ns: the
    /// reading's uncertainty (0 for a card that latches both clocks
    /// together, `PTP_SYS_OFFSET_PRECISE`).
    pub window_ns: i64,
}

/// The clock a card stamps with, as the PTP service uses it: read against
/// the local clock, and, to be steered, adjusted. Linux's `/dev/ptpN` is
/// one; tests use fakes, and a later servo crate can
/// work through it alone.
pub trait StampClock: Send + Sync {
    /// Reads the clock against the local clock.
    fn cross_stamp(&self) -> std::io::Result<CrossStamp>;
    /// Its frequency adjustment now, ppb.
    fn frequency_ppb(&self) -> std::io::Result<f64>;
    /// Sets its frequency adjustment, ppb (positive: faster).
    fn set_frequency_ppb(&self, ppb: f64) -> std::io::Result<()>;
    /// Steps it by `by_ns`.
    fn step_ns(&self, by_ns: i64) -> std::io::Result<()>;
    /// The largest frequency adjustment it takes, ppb.
    fn max_frequency_ppb(&self) -> f64;
}

/// Brings a card's stamps onto the local clock: the last
/// [`CrossStamp`], and the rate of the card's clock against the local one
/// measured between readings at least [`PhcMap::RATE_SPAN_NS`] apart.
///
/// A stamp is converted with a reading taken just after it was read, so
/// that the rate matters only over the stamp's age (a few hundred
/// microseconds: 100 ppm of error in the rate is then tens of
/// nanoseconds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhcMap {
    last: Option<CrossStamp>,
    /// The reading the rate is measured from.
    base: Option<CrossStamp>,
    /// How much faster the card's clock runs than the local one (a
    /// fraction).
    rate: f64,
}

impl Default for PhcMap {
    fn default() -> Self {
        PhcMap::new()
    }
}

impl PhcMap {
    /// Readings at least this far apart measure the rate: 1 s.
    pub const RATE_SPAN_NS: i64 = 1_000_000_000;
    /// A rate further from 1 than this is not believed: 0.1 %, beyond any
    /// crystal and any steering a servo asks (it is a step).
    pub const MAX_RATE: f64 = 1e-3;
    /// A reading this far from what the last one and the rate predict is
    /// a step of the card's clock: the rate is measured afresh.
    pub const STEP_NS: i64 = 100_000;

    /// No reading yet.
    pub const fn new() -> Self {
        PhcMap {
            last: None,
            base: None,
            rate: 0.0,
        }
    }

    /// Forgets the readings, keeping the rate: after a step of the card's
    /// clock, so that the next reading starts the map afresh whatever the
    /// step's size (a servo steps by more than 20 µs, under
    /// [`PhcMap::STEP_NS`]).
    pub fn restart(&mut self) {
        self.last = None;
        self.base = None;
    }

    /// Takes a new reading.
    pub fn update(&mut self, now: CrossStamp) {
        if let Some(last) = self.last {
            let predicted = last
                .phc_ns
                .saturating_add(scale(now.local_ns - last.local_ns, self.rate));
            if now.local_ns <= last.local_ns || (now.phc_ns - predicted).abs() > Self::STEP_NS {
                // Stepped, or the local clock went back (it does not): start
                // the rate again from here.
                self.base = Some(now);
                self.last = Some(now);
                return;
            }
        }
        match self.base {
            Some(base) if now.local_ns - base.local_ns >= Self::RATE_SPAN_NS => {
                let local = (now.local_ns - base.local_ns) as f64;
                let rate = (now.phc_ns - base.phc_ns) as f64 / local - 1.0;
                if rate.abs() <= Self::MAX_RATE {
                    self.rate = rate;
                }
                self.base = Some(now);
            }
            Some(_) => {}
            None => self.base = Some(now),
        }
        self.last = Some(now);
    }

    /// The last reading.
    pub fn last(&self) -> Option<CrossStamp> {
        self.last
    }

    /// How much faster the card's clock runs than the local one.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// The local time of the card's time `phc_ns`, or `None` before any
    /// reading.
    pub fn to_local(&self, phc_ns: i64) -> Option<i64> {
        let last = self.last?;
        let local = (phc_ns.saturating_sub(last.phc_ns) as f64 / (1.0 + self.rate)).round() as i64;
        Some(last.local_ns.saturating_add(local))
    }

    /// The card's time at local time `local_ns`, or `None` before any
    /// reading.
    pub fn to_phc(&self, local_ns: i64) -> Option<i64> {
        let last = self.last?;
        Some(
            last.phc_ns
                .saturating_add(scale(local_ns.saturating_sub(last.local_ns), self.rate)),
        )
    }

    /// The card's clock as a model of PTP time against local time, for a
    /// card's clock that carries PTP time (steered by the [`servo`]).
    pub fn model(&self) -> Option<crate::clock::ClockModel> {
        let last = self.last?;
        Some(crate::clock::ClockModel {
            local_ref: last.local_ns,
            ptp_ref: last.phc_ns,
            drift: self.rate,
        })
    }
}

/// `ns` and its share at `rate` more.
fn scale(ns: i64, rate: f64) -> i64 {
    ns.saturating_add((ns as f64 * rate).round() as i64)
}

/// The departures awaiting their stamps from the card, by the key the
/// kernel numbers them with (`SOF_TIMESTAMPING_OPT_ID`: one more for each
/// datagram sent on the socket, from 0), with the message type and
/// sequence each carried, so that a stamp is matched to its message
/// whichever kind it is (Sync, Delay_Req, and the peer delay messages when
/// they come).
#[derive(Debug, Default)]
pub struct TxKeys {
    next: u32,
    waiting: std::collections::VecDeque<(u32, u8, u16)>,
}

impl TxKeys {
    /// Departures remembered at once, at most: older ones are taken as lost.
    pub const KEPT: usize = 16;

    /// Notes a datagram sent on the socket, of PTP `message_type` and
    /// `sequence`, waiting for its stamp when `wanted`; returns its key.
    /// Every datagram the socket sends must be noted, wanted or not, as
    /// the kernel counts them all.
    pub fn sent(&mut self, message_type: u8, sequence: u16, wanted: bool) -> u32 {
        let key = self.next;
        self.next = self.next.wrapping_add(1);
        if wanted {
            if self.waiting.len() >= Self::KEPT {
                self.waiting.pop_front();
            }
            self.waiting.push_back((key, message_type, sequence));
        }
        key
    }

    /// The message a stamp of `key` is for, taking it off the list (with
    /// any older ones, whose stamps will not come now).
    pub fn stamped(&mut self, key: u32) -> Option<(u8, u16)> {
        let index = self.waiting.iter().position(|&(k, ..)| k == key)?;
        let (_, kind, sequence) = self.waiting[index];
        self.waiting.drain(..=index);
        Some((kind, sequence))
    }

    /// Forgets a departure given up on.
    pub fn give_up(&mut self, key: u32) {
        self.waiting.retain(|&(k, ..)| k != key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Intel i210 as Linux 6.x reports it (`ethtool -T`): hardware both
    /// ways, PHC 0, two-step only, and the PTPv2 filters.
    fn i210() -> Capabilities {
        Capabilities {
            so_timestamping: SOF_TX_HARDWARE
                | SOF_TX_SOFTWARE
                | SOF_RX_HARDWARE
                | SOF_RX_SOFTWARE
                | SOF_SOFTWARE
                | SOF_RAW_HARDWARE,
            phc_index: Some(0),
            tx_types: 1 << TX_OFF | 1 << TX_ON,
            rx_filters: 1 << FILTER_NONE | 1 << FILTER_ALL,
        }
    }

    /// Loopback, a USB adapter or a virtual card: software only, no PHC.
    fn software_only() -> Capabilities {
        Capabilities {
            so_timestamping: SOF_TX_SOFTWARE | SOF_RX_SOFTWARE | SOF_SOFTWARE,
            phc_index: None,
            tx_types: 0,
            rx_filters: 0,
        }
    }

    /// A card with every PTPv2 filter and one-step.
    fn full() -> Capabilities {
        Capabilities {
            tx_types: 1 << TX_OFF | 1 << TX_ON | 1 << TX_ONESTEP_SYNC,
            rx_filters: 1 << FILTER_NONE
                | 1 << FILTER_ALL
                | 1 << FILTER_PTP_V2_L4_EVENT
                | 1 << FILTER_PTP_V2_L4_SYNC
                | 1 << FILTER_PTP_V2_L4_DELAY_REQ
                | 1 << FILTER_PTP_V2_EVENT,
            phc_index: Some(2),
            ..i210()
        }
    }

    #[test]
    fn a_card_without_a_hardware_clock_is_refused() {
        assert_eq!(plan(software_only(), None, false), Err(Refusal::NotOffered));
        // Flags without a clock, or a clock without the flags.
        let no_phc = Capabilities {
            phc_index: None,
            ..i210()
        };
        assert_eq!(plan(no_phc, None, false), Err(Refusal::NotOffered));
        for missing in [SOF_TX_HARDWARE, SOF_RX_HARDWARE, SOF_RAW_HARDWARE] {
            let caps = Capabilities {
                so_timestamping: i210().so_timestamping & !missing,
                ..i210()
            };
            assert!(!caps.hardware());
            assert_eq!(plan(caps, None, true), Err(Refusal::NotOffered));
        }
        let no_tx_on = Capabilities {
            tx_types: 1 << TX_OFF,
            ..i210()
        };
        assert_eq!(plan(no_tx_on, None, true), Err(Refusal::NotOffered));
    }

    #[test]
    fn the_best_filter_the_card_has_is_asked_for() {
        // Every packet, for a card may pass over PTP 2.1 otherwise.
        let plan_full = plan(full(), None, true).unwrap();
        assert_eq!(plan_full.rx_filter, FILTER_ALL);
        assert_eq!(plan_full.phc_index, 2);
        assert!(plan_full.one_step_capable);
        assert_eq!(
            plan_full.set,
            Some(CardSetting {
                tx_type: TX_ON,
                rx_filter: FILTER_ALL
            })
        );
        let no_all = Capabilities {
            rx_filters: full().rx_filters & !(1 << FILTER_ALL),
            ..full()
        };
        assert_eq!(
            plan(no_all, None, true).unwrap().rx_filter,
            FILTER_PTP_V2_L4_EVENT
        );
        // The i210 has only "all".
        let plan_i210 = plan(i210(), None, true).unwrap();
        assert_eq!(plan_i210.rx_filter, FILTER_ALL);
        assert!(!plan_i210.one_step_capable);
    }

    #[test]
    fn a_sync_only_filter_serves_a_follower_but_not_a_leader() {
        let syncs_only = Capabilities {
            rx_filters: 1 << FILTER_PTP_V2_L4_SYNC,
            ..i210()
        };
        assert_eq!(
            plan(syncs_only, None, false).unwrap().rx_filter,
            FILTER_PTP_V2_L4_SYNC
        );
        assert_eq!(plan(syncs_only, None, true), Err(Refusal::NoFilter));
        let none = Capabilities {
            rx_filters: 1 << FILTER_NONE | 1 << FILTER_SOME,
            ..i210()
        };
        assert_eq!(plan(none, None, false), Err(Refusal::NoFilter));
    }

    fn setting(tx_type: u32, rx_filter: u32) -> CardSetting {
        CardSetting { tx_type, rx_filter }
    }

    #[test]
    fn a_setting_in_place_that_covers_what_is_timed_is_kept() {
        let kept = plan(full(), Some(setting(TX_ON, FILTER_PTP_V2_EVENT)), true).unwrap();
        assert_eq!(kept.set, None);
        assert_eq!(kept.rx_filter, FILTER_PTP_V2_EVENT);
        let syncs = setting(TX_ON, FILTER_PTP_V2_L4_SYNC);
        assert_eq!(plan(full(), Some(syncs), false).unwrap().set, None);
        // Off is nobody's: the best filter.
        let off = setting(TX_OFF, FILTER_NONE);
        assert_eq!(
            plan(full(), Some(off), true).unwrap().set,
            Some(setting(TX_ON, FILTER_ALL))
        );
    }

    #[test]
    fn a_one_step_setting_is_never_replaced() {
        for mode in [TX_ONESTEP_SYNC, 3, 4] {
            let one_step = setting(mode, FILTER_PTP_V2_L4_EVENT);
            // A follower uses it as it is; a clock that may serve is refused.
            assert_eq!(plan(full(), Some(one_step), false).unwrap().set, None);
            assert_eq!(
                plan(full(), Some(one_step), true),
                Err(Refusal::SetByAnotherProgram(one_step))
            );
            let narrow = setting(mode, FILTER_NONE);
            assert_eq!(
                plan(full(), Some(narrow), false),
                Err(Refusal::SetByAnotherProgram(narrow))
            );
        }
    }

    #[test]
    fn a_setting_in_place_is_only_widened_to_a_filter_that_includes_it() {
        let no_all = Capabilities {
            rx_filters: 1 << FILTER_PTP_V2_EVENT | 1 << FILTER_PTP_V2_L4_EVENT,
            ..full()
        };
        // Syncs only, for a leader: widened to every packet, or else to every
        // PTPv2 event message.
        let syncs = setting(TX_ON, FILTER_PTP_V2_L4_SYNC);
        // PTP over Ethernet (an L2 ptp4l): never narrowed to L4.
        let l2 = setting(TX_ON, 9);
        for (current, serving) in [(syncs, true), (l2, false)] {
            for (caps, filter) in [(full(), FILTER_ALL), (no_all, FILTER_PTP_V2_EVENT)] {
                assert_eq!(
                    plan(caps, Some(current), serving).unwrap().set,
                    Some(setting(TX_ON, filter))
                );
            }
        }
        // chrony's NTP filter: only "all" includes it.
        let ntp = setting(TX_ON, 15);
        assert_eq!(
            plan(full(), Some(ntp), false).unwrap().set,
            Some(setting(TX_ON, FILTER_ALL))
        );
        // Receive stamps only (departures off): departures turned on too.
        let rx_only = setting(TX_OFF, FILTER_ALL);
        assert_eq!(
            plan(full(), Some(rx_only), true).unwrap().set,
            Some(setting(TX_ON, FILTER_ALL))
        );
        // A card without "all" cannot widen NTP's: refused, left alone.
        assert_eq!(
            plan(no_all, Some(ntp), false),
            Err(Refusal::SetByAnotherProgram(ntp))
        );
        // Every set asked for is a superset of what was there.
        for filter in 0..16 {
            if let Ok(Plan { set: Some(set), .. }) =
                plan(full(), Some(setting(TX_ON, filter)), true)
            {
                assert!(
                    filter_includes(set.rx_filter, filter),
                    "{filter} -> {set:?}"
                );
                assert_eq!(set.tx_type, TX_ON);
            }
        }
    }

    #[test]
    fn a_filter_that_passes_over_what_it_names_is_widened_to_every_packet_once() {
        let events = setting(TX_ON, FILTER_PTP_V2_EVENT);
        let all = setting(TX_ON, FILTER_ALL);
        assert_eq!(widened(full(), events), Some(all));
        assert_eq!(widened(full(), all), None);
        let no_all = Capabilities {
            rx_filters: 1 << FILTER_PTP_V2_EVENT,
            ..full()
        };
        assert_eq!(widened(no_all, events), None);
        // One-step is another program's, and kept.
        let one_step = setting(TX_ONESTEP_SYNC, FILTER_PTP_V2_EVENT);
        assert_eq!(widened(full(), one_step), None);
    }

    #[test]
    fn a_filter_stamps_the_messages_it_names() {
        assert!(filter_stamps(FILTER_PTP_V2_L4_EVENT, 1));
        assert!(filter_stamps(FILTER_ALL, 3));
        assert!(filter_stamps(FILTER_PTP_V2_L4_SYNC, 0));
        assert!(!filter_stamps(FILTER_PTP_V2_L4_SYNC, 1));
        assert!(!filter_stamps(FILTER_PTP_V2_L4_DELAY_REQ, 0));
        assert!(!filter_stamps(FILTER_ALL, 8));
    }

    #[test]
    fn a_driver_may_widen_a_filter_but_not_narrow_it() {
        let widened = CardSetting {
            tx_type: TX_ON,
            rx_filter: FILTER_ALL,
        };
        assert_eq!(accept_reply(widened, true), Ok(FILTER_ALL));
        let narrowed = CardSetting {
            tx_type: TX_ON,
            rx_filter: FILTER_PTP_V2_L4_SYNC,
        };
        assert_eq!(
            accept_reply(narrowed, true),
            Err(Refusal::DriverRefused(None))
        );
        assert_eq!(accept_reply(narrowed, false), Ok(FILTER_PTP_V2_L4_SYNC));
        let some = CardSetting {
            tx_type: TX_ON,
            rx_filter: FILTER_SOME,
        };
        assert!(accept_reply(some, false).is_err());
    }

    #[test]
    fn every_refusal_says_something() {
        for refusal in [
            Refusal::Off,
            Refusal::NotOnThisSystem,
            Refusal::NoCapabilities(Some(19)),
            Refusal::NotOffered,
            Refusal::NoFilter,
            Refusal::NotPermitted,
            Refusal::DriverRefused(Some(95)),
            Refusal::ClockUnreadable(Some(13)),
            Refusal::SettingUnreadable(Some(95)),
            Refusal::ArrivalsUnstamped { minor: 1 },
            Refusal::ArrivalsNotPermitted { minor: 1 },
            Refusal::DeparturesUnstamped,
            Refusal::SetByAnotherProgram(CardSetting {
                tx_type: TX_ONESTEP_SYNC,
                rx_filter: FILTER_ALL,
            }),
        ] {
            assert!(refusal.explain().len() > 20, "{refusal:?}");
        }
        assert!(Refusal::NotPermitted.explain().contains("cap_net_admin"));
    }

    fn cross(local_ns: i64, phc_ns: i64) -> CrossStamp {
        CrossStamp {
            phc_ns,
            local_ns,
            window_ns: 0,
        }
    }

    #[test]
    fn the_map_converts_both_ways_and_measures_the_rate() {
        let mut map = PhcMap::new();
        assert_eq!(map.to_local(5), None);
        // The card runs 25 ppm fast and 1e15 ns ahead.
        let phc = |local: i64| 1_000_000_000_000_000 + local + local / 40_000;
        for second in 0..5i64 {
            let local = 10_000_000_000 + second * 1_000_000_000;
            map.update(cross(local, phc(local)));
        }
        assert!((map.rate() - 25e-6).abs() < 1e-9, "{}", map.rate());
        let local = 14_000_400_000;
        let stamp = phc(local);
        assert!((map.to_local(stamp).unwrap() - local).abs() <= 1);
        assert!((map.to_phc(local).unwrap() - stamp).abs() <= 1);
        let model = map.model().unwrap();
        assert!((model.ptp_ns(local) - stamp).abs() <= 1);
    }

    #[test]
    fn a_step_of_the_card_restarts_the_rate_and_moves_the_map() {
        let mut map = PhcMap::new();
        for second in 0..3i64 {
            let local = second * 1_000_000_000;
            map.update(cross(local, local + local / 100_000));
        }
        assert!((map.rate() - 10e-6).abs() < 1e-9);
        // A servo stepped the card 5 ms.
        map.update(cross(3_000_000_000, 3_000_030_000 + 5_000_000));
        assert_eq!(map.to_local(3_000_030_000 + 5_000_000), Some(3_000_000_000));
    }

    #[test]
    fn departures_are_matched_by_key_whatever_their_kind() {
        let mut keys = TxKeys::default();
        let sync = keys.sent(0x0, 7, true);
        let announce = keys.sent(0xb, 3, false);
        let delay_req = keys.sent(0x1, 9, true);
        let pdelay = keys.sent(0x2, 4, true);
        assert_eq!((sync, announce, delay_req, pdelay), (0, 1, 2, 3));
        assert_eq!(keys.stamped(announce), None);
        assert_eq!(keys.stamped(delay_req), Some((0x1, 9)));
        // The Sync's stamp, older, will not come now.
        assert_eq!(keys.stamped(sync), None);
        assert_eq!(keys.stamped(pdelay), Some((0x2, 4)));
        // Bounded.
        for n in 0..100 {
            keys.sent(0, n, true);
        }
        assert_eq!(keys.waiting.len(), TxKeys::KEPT);
        let last = keys.sent(0, 500, true);
        keys.give_up(last);
        assert_eq!(keys.stamped(last), None);
    }
}
