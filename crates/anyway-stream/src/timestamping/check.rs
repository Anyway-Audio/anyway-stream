// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a network card does with PTP's stamps, for a person who asks
//! (`anyway doctor`), told by the same code the running clock decides
//! with ([`super::plan`], the service's set-up, the error queue).
//!
//! - [`inspect`] reads only: what the card states, how it is set, whether
//!   its clock can be read, which driver and kernel, and whether a PTP
//!   program runs on it.
//! - [`listen`] joins PTP's group and counts, by PTP version, the event
//!   messages of other machines that the card stamped and did not. It
//!   changes nothing: only a card already set to stamp gives any.
//! - [`live`] sends: [`LIVE_MESSAGES`] Delay_Reqs on a domain of the
//!   caller's, with the card set to stamp, and says how late the card's
//!   stamps came. It puts the card's setting back. It is for a card that is
//!   off: it refuses while a PTP program runs on the card, or may, and while
//!   the card is set on, and it stops when a PTP program starts.
//!
//! **Why Delay_Reqs.** Nobody follows whoever sends one, and with no leader
//! on the domain nobody answers it. They go out with a time to live of 1
//! and are not heard on this machine.

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use super::keep::Keep;
use super::service::{set_up, CardControl, TX_STAMP_TIMEOUT};
use super::{
    filter_stamps, Capabilities, CardSetting, HardwareTimestamps, Plan, Refusal, StampClock,
    FILTER_ALL, FILTER_NONE, FILTER_PTP_V2_EVENT, FILTER_PTP_V2_L4_EVENT, SOF_RAW_HARDWARE,
    SOF_RX_HARDWARE, SOF_TX_HARDWARE, TX_OFF, TX_ON,
};
use crate::proto::ptp;

/// How many messages [`live`] sends, half of them PTP 2.0 and half 2.1 in
/// turn.
pub const LIVE_MESSAGES: u32 = 160;
/// The time between two of them: 16 a second, twice AES67's Syncs.
pub const LIVE_SPACING: Duration = Duration::from_micros(62_500);
/// How long each stamp is waited for before it is said not to have come.
pub const LIVE_WAIT: Duration = Duration::from_secs(1);
/// A stamp later than this is late: the clock waits no longer for one.
pub const LATE_AFTER: Duration = TX_STAMP_TIMEOUT;

/// Whether a PTP program runs on a card, as the system's lists of sockets
/// and of groups joined show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtpProgram {
    /// None on this card.
    NoneSeen,
    /// One runs on this machine, or may, and its card could not be told.
    CardUnknown,
    /// One runs on this card.
    OnThisCard,
}

/// What [`inspect`] read of a card. Errors are the system's numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardReport {
    /// The interface's name.
    pub interface: String,
    /// The driver, as it names itself.
    pub driver: Option<String>,
    /// The kernel's release.
    pub kernel: Option<String>,
    /// What the card states it can do.
    pub capabilities: Result<Capabilities, Option<i32>>,
    /// How it is set now.
    pub setting: Result<CardSetting, Option<i32>>,
    /// Whether this program can read the card's clock; `None` where the
    /// card has none.
    pub clock: Option<Result<(), Option<i32>>>,
    /// Whether a PTP program runs on it.
    pub ptp_program: PtpProgram,
    /// Whether the interface has a link, where the system says.
    pub link_up: Option<bool>,
}

impl CardReport {
    /// Whether the interface joins several cards (a bond or a team): what
    /// one of them states is not said of the others.
    pub fn several_cards(&self) -> bool {
        joins_cards(self.driver.as_deref())
    }

    fn states(&self, flag: u32) -> bool {
        self.capabilities
            .is_ok_and(|caps| caps.so_timestamping & flag != 0)
    }

    /// Whether the card stamps departures.
    pub fn stamps_sent(&self) -> bool {
        self.states(SOF_TX_HARDWARE)
            && self.states(SOF_RAW_HARDWARE)
            && self
                .capabilities
                .is_ok_and(|caps| caps.tx_types & (1 << TX_ON) != 0)
    }

    /// Whether the card stamps arriving PTP messages: every event message
    /// over UDP.
    pub fn stamps_received(&self) -> bool {
        self.states(SOF_RX_HARDWARE)
            && self.states(SOF_RAW_HARDWARE)
            && self.capabilities.is_ok_and(|caps| {
                [FILTER_PTP_V2_L4_EVENT, FILTER_PTP_V2_EVENT, FILTER_ALL]
                    .iter()
                    .any(|&filter| caps.supports_filter(filter))
            })
    }

    /// Whether the card can be set to stamp every packet that arrives,
    /// whatever its PTP version.
    pub fn can_stamp_every_packet(&self) -> bool {
        self.states(SOF_RX_HARDWARE)
            && self
                .capabilities
                .is_ok_and(|caps| caps.supports_filter(FILTER_ALL))
    }

    /// The setting, unless the card is off or it could not be read.
    pub fn set_on(&self) -> Option<CardSetting> {
        self.setting
            .ok()
            .filter(|s| s.tx_type != TX_OFF || s.rx_filter != FILTER_NONE)
    }

    /// What a clock that may serve would do with this card ([`super::plan`]),
    /// but for the rights it needs: whether its clock can be read
    /// ([`CardReport::clock`]), and `cap_net_admin` where
    /// [`Plan::set`] is something.
    pub fn plan(&self) -> Result<Plan, Refusal> {
        let caps = self.capabilities.map_err(Refusal::NoCapabilities)?;
        if !caps.hardware() {
            return Err(Refusal::NotOffered);
        }
        let setting = self.setting.map_err(Refusal::SettingUnreadable)?;
        super::plan(caps, Some(setting), true)
    }
}

fn joins_cards(driver: Option<&str>) -> bool {
    matches!(driver, Some("bonding" | "team"))
}

/// Whether a filter takes a PTP version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takes {
    /// By its definition.
    Yes,
    /// It does not.
    No,
    /// The interface does not say, and cards differ: Linux's filters name
    /// "PTP version 2", and some cards then pass over 2.1.
    NotStated,
}

/// Whether arrivals of PTP 2.0 and of PTP 2.1 are stamped under `filter`.
pub fn filter_versions(filter: u32) -> (Takes, Takes) {
    if filter == FILTER_ALL {
        (Takes::Yes, Takes::Yes)
    } else if filter == super::FILTER_SOME {
        (Takes::NotStated, Takes::NotStated)
    } else if (0..=3).any(|kind| filter_stamps(filter, kind)) {
        (Takes::Yes, Takes::NotStated)
    } else {
        (Takes::No, Takes::No)
    }
}

/// Event messages of other machines that the card's filter names, of one
/// PTP version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Heard {
    /// How many arrived.
    pub heard: u32,
    /// How many of them the card stamped.
    pub stamped: u32,
}

/// What [`listen`] heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Arrivals {
    /// PTP 2.0.
    pub v2_0: Heard,
    /// PTP 2.1.
    pub v2_1: Heard,
}

impl Arrivals {
    fn note(&mut self, filter: u32, message: &[u8], stamped: bool) {
        if message.len() < ptp::HEADER_LEN || !filter_stamps(filter, message[0] & 0x0f) {
            return;
        }
        let count = match message[1] {
            0x02 => &mut self.v2_0,
            0x12 => &mut self.v2_1,
            _ => return,
        };
        count.heard += 1;
        count.stamped += u32::from(stamped);
    }

    /// Both together.
    pub fn and(self, other: Arrivals) -> Arrivals {
        let sum = |a: Heard, b: Heard| Heard {
            heard: a.heard + b.heard,
            stamped: a.stamped + b.stamped,
        };
        Arrivals {
            v2_0: sum(self.v2_0, other.v2_0),
            v2_1: sum(self.v2_1, other.v2_1),
        }
    }
}

/// The messages sent of one PTP version, and their stamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sends {
    /// How many were sent (and their stamps waited for).
    pub sent: u32,
    /// How many stamps came, late ones too.
    pub came: u32,
    /// How many of those came later than [`LATE_AFTER`].
    pub late: u32,
    /// How long after its message was sent the slowest came, as this
    /// program read it.
    pub slowest: Option<Duration>,
}

impl Sends {
    /// How many stamps did not come within [`LIVE_WAIT`].
    pub fn missing(&self) -> u32 {
        self.sent - self.came
    }

    /// Both together.
    pub fn and(self, other: Sends) -> Sends {
        Sends {
            sent: self.sent + other.sent,
            came: self.came + other.came,
            late: self.late + other.late,
            slowest: self.slowest.max(other.slowest),
        }
    }
}

/// What became of the card's setting after [`live`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restored {
    /// This program did not set it.
    Untouched,
    /// It is as it was before.
    PutBack,
    /// It is neither what this program set nor what it was before: somebody
    /// else set the card during the test, and it is left so.
    LeftToAnother,
    /// It is still what this program set, and left on: a PTP program started
    /// during the test, and may be using it.
    LeftOn,
    /// It could not be put back: it was this.
    Failed(CardSetting),
}

/// What [`live`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveReport {
    /// Messages of PTP 2.0.
    pub v2_0: Sends,
    /// Messages of PTP 2.1.
    pub v2_1: Sends,
    /// What was heard meanwhile; `None` where PTP's port could not be had.
    pub arrivals: Option<Arrivals>,
    /// The filter the card stamped arrivals under.
    pub rx_filter: u32,
    /// Whether the card's setting is as it was.
    pub restored: Restored,
}

/// Why [`live`] was not made, or not finished.
#[derive(Debug)]
#[non_exhaustive]
pub enum LiveRefusal {
    /// A PTP program runs on the card, or may.
    PtpProgram(PtpProgram),
    /// The card is set on, so a program may be using its stamps, a PTP
    /// program or another (chrony's `hwtimestamp`).
    SetOn(CardSetting),
    /// Another live test runs on this machine.
    AnotherTest,
    /// The interface joins several cards, and which one sends is not known.
    SeveralCards,
    /// A PTP program started during the test, which stopped; and what became
    /// of the card's setting.
    Started(Restored),
    /// Domain 0, or one no profile sends on (above 127).
    Domain(u8),
    /// The interface has no link: nothing leaves, so nothing is stamped.
    NoLink,
    /// The card's stamps cannot be had, and what became of its setting.
    Card(Refusal, Restored),
    /// The system refused to send, and what became of the card's setting.
    Send(io::Error, Restored),
}

impl LiveRefusal {
    /// What became of the card's setting.
    pub fn restored(&self) -> Restored {
        match self {
            LiveRefusal::Started(restored)
            | LiveRefusal::Card(_, restored)
            | LiveRefusal::Send(_, restored) => *restored,
            _ => Restored::Untouched,
        }
    }
}

/// Sends, and gives back the card's stamps by the kernel's numbers.
trait Line {
    /// Since the start.
    fn now(&self) -> Duration;
    fn send(&mut self, message: &[u8]) -> io::Result<()>;
    /// The number of the next departure the card stamped, waited for until
    /// `until`.
    fn stamp(&mut self, until: Duration) -> io::Result<Option<u32>>;
}

/// The `n`th message of the test, on `domain`: PTP 2.0 and 2.1 in turn.
fn message(n: u32, domain: u8, source: ptp::PortIdentity) -> Vec<u8> {
    let header = ptp::Header {
        message_type: ptp::DELAY_REQ,
        domain,
        flags: 0,
        correction: 0,
        source,
        sequence_id: n as u16,
        log_interval: 0x7f,
    };
    let mut bytes = ptp::write(&header, &ptp::Message::DelayReq { origin_ns: 0 })
        .expect("a Delay_Req has a body");
    bytes[1] |= ((n % 2) as u8) << 4;
    bytes
}

/// Sends the test's messages on `line` and times their stamps.
fn measure(
    line: &mut dyn Line,
    domain: u8,
    source: ptp::PortIdentity,
    stopped: &dyn Fn() -> bool,
) -> io::Result<[Sends; 2]> {
    let mut sends = [Sends::default(); 2];
    let mut waiting: Vec<(u32, Duration)> = Vec::new();
    let take = |sends: &mut [Sends; 2], waiting: &mut Vec<(u32, Duration)>, key, now: Duration| {
        let Some(at) = waiting.iter().position(|&(k, _)| k == key) else {
            return;
        };
        let (_, sent) = waiting.remove(at);
        let after = now.saturating_sub(sent);
        let of = &mut sends[key as usize % 2];
        of.came += 1;
        of.late += u32::from(after > LATE_AFTER);
        of.slowest = of.slowest.max(Some(after));
    };
    for n in 0..LIVE_MESSAGES {
        let due = LIVE_SPACING * n;
        while line.now() < due {
            if let Some(key) = line.stamp(due)? {
                let now = line.now();
                take(&mut sends, &mut waiting, key, now);
            }
        }
        if stopped() {
            break;
        }
        line.send(&message(n, domain, source))?;
        waiting.push((n, line.now()));
        sends[n as usize % 2].sent += 1;
    }
    let end = waiting.last().map_or(Duration::ZERO, |w| w.1) + LIVE_WAIT;
    while !waiting.is_empty() && line.now() < end && !stopped() {
        let until = end.min(line.now() + LIVE_SPACING);
        if let Some(key) = line.stamp(until)? {
            let now = line.now();
            take(&mut sends, &mut waiting, key, now);
        }
    }
    // Stopped by the person: those not yet waited for long enough say
    // nothing of the card.
    let now = line.now();
    for (key, sent) in waiting {
        if now.saturating_sub(sent) < LIVE_WAIT {
            sends[key as usize % 2].sent -= 1;
        }
    }
    Ok(sends)
}

/// Puts the card's setting back to `before`, as long as it is still `given`:
/// what was read back after this program set it (`None`: that could not be
/// read, and it is put back). A PTP program that runs by now (`program`) and
/// found the card set would lose its stamps, so then it is left on.
pub(super) fn put_back(
    card: &dyn CardControl,
    before: CardSetting,
    given: Option<CardSetting>,
    program: PtpProgram,
) -> Restored {
    let now = card.setting().ok();
    if now == Some(before) {
        return Restored::PutBack;
    }
    if matches!((now, given), (Some(now), Some(given)) if now != given) {
        return Restored::LeftToAnother;
    }
    if program != PtpProgram::NoneSeen {
        return Restored::LeftOn;
    }
    let _ = card.set(before);
    if card.setting().is_ok_and(|now| now == before) {
        Restored::PutBack
    } else {
        Restored::Failed(before)
    }
}

/// Runs `test` with the card set to stamp, given the filter it stamps
/// arrivals under, and puts the setting back whatever came of it. The card
/// is set by the running clock's own [`set_up`], which asks everything that
/// can refuse first.
fn with_the_card_set<T>(
    caps: Capabilities,
    card: impl Fn() -> Box<dyn CardControl>,
    open_clock: impl FnOnce(u32) -> io::Result<Box<dyn StampClock>>,
    enable_socket: impl FnOnce() -> io::Result<()>,
    program: impl Fn() -> PtpProgram,
    test: impl FnOnce(u32) -> io::Result<T>,
) -> Result<(T, u32, Restored), LiveRefusal> {
    match program() {
        PtpProgram::NoneSeen => {}
        seen => return Err(LiveRefusal::PtpProgram(seen)),
    }
    let own = card();
    let before = own.setting();
    if let Ok(on) = before {
        if on.tx_type != TX_OFF || on.rx_filter != FILTER_NONE {
            return Err(LiveRefusal::SetOn(on));
        }
    }
    let hardware = set_up(
        caps,
        Keep::without_putting_back(card().into()),
        HardwareTimestamps::Required,
        true,
        false,
        open_clock,
        enable_socket,
    );
    // Read afresh: some drivers answer a setting otherwise than they read back.
    let given = own.setting().ok();
    let rx_filter = match hardware {
        Ok(hardware) => hardware.status().rx_filter,
        Err(why) => {
            // Set, and what the driver gave was not enough: the one refusal
            // that may leave the card changed.
            let restored = match (why, before) {
                (Refusal::DriverRefused(_), Ok(before)) => {
                    put_back(&*own, before, given, program())
                }
                _ => Restored::Untouched,
            };
            return Err(LiveRefusal::Card(why, restored));
        }
    };
    let result = test(rx_filter);
    let restored = match before {
        Ok(before) => put_back(&*own, before, given, program()),
        Err(_) => Restored::Untouched,
    };
    match result {
        Ok(result) => Ok((result, rx_filter, restored)),
        Err(error) => Err(LiveRefusal::Send(error, restored)),
    }
}

/// The kernel's lists that show who uses PTP's ports and groups
/// (`/proc/net/udp` and the rest; `None` for one that cannot be read), and
/// the PTP programs in the list of processes.
#[derive(Debug, Clone, Default)]
struct Lists {
    udp: Option<String>,
    udp6: Option<String>,
    igmp: Option<String>,
    igmp6: Option<String>,
    packet: Option<String>,
    unix: Option<String>,
    process: bool,
}

/// Programs that keep PTP, by the names the kernel gives them.
const PTP_PROCESSES: [&str; 6] = ["ptp4l", "ptpd", "ptpd2", "gptp", "daemon_cl", "timemaster"];

/// How a listener of [`listen`]'s kind is named among the system's sockets,
/// before its own socket's number: it reads, and uses no card.
const LISTENER: &str = "anyway-doctor-listens-";

/// The numbers of the sockets on PTP's port that only listen for `doctor`.
pub(super) fn listeners(unix: &str) -> Vec<&str> {
    unix.lines()
        .filter_map(|line| line.split_whitespace().last()?.strip_prefix('@'))
        .filter_map(|name| name.strip_prefix(LISTENER))
        .collect()
}

/// An IPv4 address as those lists print it: the network's 32 bits, read as
/// one of this machine's numbers.
fn listed_v4(hex: &str) -> Option<Ipv4Addr> {
    let number = u32::from_str_radix(hex, 16).ok()?;
    Some(Ipv4Addr::from(number.to_ne_bytes()))
}

/// The local addresses, still in hexadecimal, of the sockets on PTP's event
/// port in `/proc/net/udp` or `udp6`, but for those numbered in `listeners`.
fn on_the_event_port<'a>(list: &'a str, listeners: &[&str]) -> Vec<&'a str> {
    event_port_lines(list, listeners)
        .into_iter()
        .map(|(address, _)| address)
        .collect()
}

/// The numbers of those sockets.
#[cfg(target_os = "linux")]
pub(super) fn sockets_on_the_event_port(list: &str, listeners: &[&str]) -> Vec<u64> {
    event_port_lines(list, listeners)
        .into_iter()
        .filter_map(|(_, number)| number.parse().ok())
        .collect()
}

/// The local address and the number of each.
fn event_port_lines<'a>(list: &'a str, listeners: &[&str]) -> Vec<(&'a str, &'a str)> {
    let of = |line: &'a str| {
        let mut words = line.split_whitespace();
        let (address, port) = words.nth(1)?.split_once(':')?;
        let number = words.nth(7).unwrap_or("");
        let ptp = u16::from_str_radix(port, 16) == Ok(ptp::EVENT_PORT);
        (ptp && !listeners.contains(&number)).then_some((address, number))
    };
    list.lines().filter_map(of).collect()
}

/// The interfaces that `/proc/net/igmp` shows in one of PTP's groups
/// (1588-2019 C.3: 224.0.1.129 to 132, and 224.0.0.107).
fn in_ptp_groups(igmp: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut interface = "";
    for line in igmp.lines() {
        if !line.starts_with(char::is_whitespace) {
            let head = line.split(':').next().unwrap_or("");
            interface = head.split_whitespace().nth(1).unwrap_or("");
        } else if let Some(group) = line.split_whitespace().next().and_then(listed_v4) {
            let [a, b, c, d] = group.octets();
            let ptp =
                group == ptp::PDELAY_MULTICAST || matches!((a, b, c, d), (224, 0, 1, 129..=132));
            if ptp && !found.iter().any(|f| f == interface) {
                found.push(interface.to_string());
            }
        }
    }
    found
}

/// The same of `/proc/net/igmp6` (1588-2019 D.3: ff0X::181 to 184, and
/// ff02::6b).
fn in_ptp_groups_v6(igmp6: &str) -> Vec<String> {
    igmp6
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace().skip(1);
            let (name, group) = (words.next()?, words.next()?);
            let ptp = group.len() == 32
                && group.starts_with("ff0")
                && group[4..28].bytes().all(|b| b == b'0')
                && matches!(&group[28..], "0181" | "0182" | "0183" | "0184" | "006b");
            ptp.then(|| name.to_string())
        })
        .collect()
}

/// Whether a PTP program runs on the card, by the `lists`: a socket on
/// PTP's event port, with the interface that joined PTP's group or the
/// address it is bound to saying which card; a socket for PTP straight over
/// Ethernet (0x88F7), or for every protocol, as `ptp4l -2` opens, which may
/// be one; or a process that keeps PTP. `on_card` says whether an interface is on the
/// card, `address_on_card` an address, `name_of` names an interface.
fn ptp_program(
    lists: &Lists,
    on_card: &dyn Fn(&str) -> bool,
    address_on_card: &dyn Fn(Ipv4Addr) -> bool,
    name_of: &dyn Fn(u32) -> Option<String>,
) -> PtpProgram {
    let Some(udp) = &lists.udp else {
        return PtpProgram::CardUnknown;
    };
    let mut unknown = lists.process;
    let listeners = listeners(lists.unix.as_deref().unwrap_or(""));
    // Sockets that hear every address or a group: on the cards that joined.
    let mut by_group = |any: bool, joined: Vec<String>| {
        if any && joined.iter().any(|name| on_card(name)) {
            return true;
        }
        unknown |= any && joined.is_empty();
        false
    };
    let bound: Vec<Ipv4Addr> = on_the_event_port(udp, &listeners)
        .into_iter()
        .filter_map(listed_v4)
        .collect();
    let (groups, single): (Vec<_>, Vec<_>) = bound
        .into_iter()
        .partition(|a| a.is_multicast() || a.is_unspecified());
    let v4 = by_group(
        !groups.is_empty(),
        in_ptp_groups(lists.igmp.as_deref().unwrap_or("")),
    );
    let v6 = by_group(
        !on_the_event_port(lists.udp6.as_deref().unwrap_or(""), &listeners).is_empty(),
        in_ptp_groups_v6(lists.igmp6.as_deref().unwrap_or("")),
    );
    if v4 || v6 || single.into_iter().any(address_on_card) {
        return PtpProgram::OnThisCard;
    }
    for line in lists.packet.as_deref().unwrap_or("").lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let every = match words.get(3) {
            Some(p) if p.eq_ignore_ascii_case("88f7") => false,
            Some(&"0003") => true,
            _ => continue,
        };
        let index = words.get(4).and_then(|w| w.parse().ok()).unwrap_or(0);
        match name_of(index) {
            Some(name) if on_card(&name) && every => unknown = true,
            Some(name) if on_card(&name) => return PtpProgram::OnThisCard,
            Some(_) => {}
            None => unknown = true,
        }
    }
    if unknown {
        PtpProgram::CardUnknown
    } else {
        PtpProgram::NoneSeen
    }
}

/// Whether interface `other` is on the card of `name`: the same one, or one
/// with the same clock (a VLAN of it, or what it is a VLAN of).
fn same_card(name: &str, other: &str, clock: &dyn Fn(&str) -> Option<u32>) -> bool {
    other == name || clock(name).is_some_and(|own| clock(other) == Some(own))
}

/// Whether a process that keeps PTP runs in this network namespace, or in
/// one that this program may not look at.
#[cfg(target_os = "linux")]
fn ptp_process() -> bool {
    !named(&PTP_PROCESSES).is_empty()
}

/// The processes that may use a card's stamps: those that keep PTP, and
/// chronyd (`hwtimestamp`), by number.
#[cfg(target_os = "linux")]
pub(super) fn processes() -> Vec<u64> {
    let mut found = named(&PTP_PROCESSES);
    found.extend(named(&["chronyd"]));
    found
}

/// The processes of these names in this network namespace, or in one that
/// this program may not look at, by number.
#[cfg(target_os = "linux")]
fn named(names: &[&str]) -> Vec<u64> {
    let own = std::fs::read_link("/proc/thread-self/ns/net").ok();
    let Ok(all) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    all.flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .is_ok_and(|comm| names.contains(&comm.trim()))
                && std::fs::read_link(entry.path().join("ns/net"))
                    .map_or(true, |theirs| Some(theirs) == own)
        })
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

/// A socket that only listens to PTP's event port for `doctor`, made known
/// to every `doctor` on this machine for as long as this lives, so that a
/// live test does not take it for a PTP program.
#[derive(Debug)]
pub struct Listener {
    #[cfg(target_os = "linux")]
    _name: std::os::unix::net::UnixDatagram,
}

/// Makes `socket` known as a [`Listener`]; `None` where that cannot be done,
/// or is not needed.
pub fn announce_listener(socket: &std::net::UdpSocket) -> Option<Listener> {
    #[cfg(target_os = "linux")]
    {
        let number = super::linux::socket_number(socket)?;
        let name = super::linux::system_wide_name(&format!("{LISTENER}{number}")).ok()?;
        Some(Listener { _name: name })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = socket;
        None
    }
}

/// [`program_on`], for whoever goes by the answer and not only shows it: a
/// process counts by its user too, and nobody's socket is passed over because
/// something says that it only listens.
#[cfg(target_os = "linux")]
fn system_program_on(name: &str) -> PtpProgram {
    let own = std::fs::read_link("/proc/self/ns/net").ok();
    let here = |found: &crate::phc_tools::linux::Steerer| {
        std::fs::read_link(format!("/proc/{}/ns/net", found.pid))
            .map_or(true, |theirs| Some(theirs) == own)
    };
    let found = crate::phc_tools::linux::steerers(&PTP_PROCESSES);
    program_among(name, found.iter().any(here), None)
}

#[cfg(target_os = "linux")]
fn program_on(name: &str) -> PtpProgram {
    let unix = std::fs::read_to_string("/proc/net/unix").ok();
    program_among(name, ptp_process(), unix)
}

#[cfg(target_os = "linux")]
fn program_among(name: &str, process: bool, unix: Option<String>) -> PtpProgram {
    use super::linux;
    let read = |file: &str| std::fs::read_to_string(format!("/proc/net/{file}")).ok();
    let lists = Lists {
        udp: read("udp"),
        udp6: read("udp6"),
        igmp: read("igmp"),
        igmp6: read("igmp6"),
        packet: read("packet"),
        unix,
        process,
    };
    let clock = |name: &str| linux::capabilities(name).ok().and_then(|c| c.phc_index);
    let on_card = |other: &str| same_card(name, other, &clock);
    let address_on_card =
        |address: Ipv4Addr| linux::interface_name(address).is_some_and(|other| on_card(&other));
    ptp_program(&lists, &on_card, &address_on_card, &linux::interface_of)
}

/// `look`s twice before a program is said to run: a socket that a `doctor`
/// has just opened is not yet known as one.
fn surely(look: impl Fn() -> PtpProgram, pause: Duration) -> PtpProgram {
    match look() {
        PtpProgram::NoneSeen => PtpProgram::NoneSeen,
        _ => {
            std::thread::sleep(pause);
            look()
        }
    }
}

/// `look`s every `pause` until `done`, or until a PTP program runs: whether
/// one does.
fn watch(look: impl Fn() -> PtpProgram, pause: Duration, done: &dyn Fn() -> bool) -> bool {
    let mut last = std::time::Instant::now();
    while !done() {
        if last.elapsed() >= pause {
            if look() != PtpProgram::NoneSeen {
                return true;
            }
            last = std::time::Instant::now();
        }
        std::thread::sleep(pause.min(Duration::from_millis(20)));
    }
    false
}

/// Reads what the card of the interface holding `interface` can do for PTP
/// and how it is set. Sends nothing and changes nothing. Linux only;
/// elsewhere an error of kind [`io::ErrorKind::Unsupported`].
pub fn inspect(interface: Ipv4Addr) -> io::Result<CardReport> {
    #[cfg(target_os = "linux")]
    {
        let name = super::linux::interface_name(interface)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        Ok(CardReport {
            link_up: crate::net::interface_link_up(&name, interface),
            ..inspect_named(&name)?
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// [`inspect`] of the interface called `name`, which may have no address.
/// Whether it has a link is not looked at.
pub fn inspect_named(name: &str) -> io::Result<CardReport> {
    #[cfg(target_os = "linux")]
    {
        use super::linux;
        let name = name.to_string();
        let errno = |error: io::Error| error.raw_os_error();
        let capabilities = linux::capabilities(&name).map_err(errno);
        let clock = capabilities.ok().and_then(|caps| caps.phc_index);
        Ok(CardReport {
            driver: linux::driver(&name).ok(),
            kernel: std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .ok()
                .map(|release| release.trim().to_string()),
            capabilities,
            setting: linux::card_setting(&name).map_err(errno),
            clock: clock.map(|n| linux::Phc::open(n, false).map(|_| ()).map_err(errno)),
            ptp_program: program_on(&name),
            link_up: None,
            interface: name,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = name;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// The number of the clock (`/dev/ptpN`) that the card of the interface
/// called `name` has, if it has one. Linux only; elsewhere `None`.
pub fn clock_of(name: &str) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        super::linux::capabilities(name).ok()?.phc_index
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = name;
        None
    }
}

/// Puts the stamp setting of the card of the interface called `name` back to
/// `before`, once the clock that set it has ended: as long as it is still
/// `given`, what was read after that clock set it (`None`: not known), and no
/// PTP program runs on the card now that may use it. Needs `cap_net_admin`.
/// Linux only; elsewhere nothing is touched.
pub fn put_setting_back(name: &str, before: CardSetting, given: Option<CardSetting>) -> Restored {
    #[cfg(target_os = "linux")]
    {
        put_back(
            &*super::service::linux_card(name),
            before,
            given,
            surely(|| system_program_on(name), Duration::from_millis(200)),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (name, before, given);
        Restored::Untouched
    }
}

/// The time of the clock `/dev/ptp<clock>`, ns since 1970 as it counts them.
/// Linux only; elsewhere an error of kind [`io::ErrorKind::Unsupported`].
pub fn clock_time(clock: u32) -> io::Result<i64> {
    #[cfg(target_os = "linux")]
    {
        Ok(super::linux::Phc::open(clock, false)?.cross_stamp()?.phc_ns)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = clock;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// The rate that the clock `/dev/ptp<clock>` is set to run at, as the kernel
/// counts it (2^-16 parts per million), so that it can be put back to the same
/// with [`set_clock_rate`]. Linux only; elsewhere an error of kind
/// [`io::ErrorKind::Unsupported`].
pub fn clock_rate(clock: u32) -> io::Result<i64> {
    #[cfg(target_os = "linux")]
    {
        let ppb = super::linux::Phc::open(clock, false)?.frequency_ppb()?;
        Ok((ppb * KERNEL_RATE_PER_PPB).round() as i64)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = clock;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Sets the rate of `/dev/ptp<clock>`, as [`clock_rate`] gives it. Its time
/// goes on from where it is.
pub fn set_clock_rate(clock: u32, rate: i64) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        super::linux::Phc::open(clock, true)?.set_frequency_ppb(rate as f64 / KERNEL_RATE_PER_PPB)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (clock, rate);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// The kernel counts a rate in parts per million with a 16-bit fraction.
#[cfg(target_os = "linux")]
const KERNEL_RATE_PER_PPB: f64 = 65.536;

/// Listens to PTP's group on `interface` until `stop`, and counts the event
/// messages of other machines that a card set to `filter` is meant to
/// stamp, and those it stamped. Sends nothing and leaves the card as it is.
/// Linux only.
pub fn listen(interface: Ipv4Addr, filter: u32, stop: &dyn Fn() -> bool) -> io::Result<Arrivals> {
    #[cfg(target_os = "linux")]
    {
        let socket = crate::net::open_receiver(ptp::MULTICAST, ptp::EVENT_PORT, interface, true)?;
        let _known = announce_listener(&socket);
        super::linux::enable_timestamping(&socket, true)?;
        let own: Vec<Ipv4Addr> = crate::net::interfaces()
            .into_iter()
            .map(|(_, address)| address)
            .collect();
        let mut arrivals = Arrivals::default();
        let mut buf = [0u8; 256];
        while !stop() {
            match crate::net::recv_timestamped_from(&socket, &mut buf) {
                // Heard back from this machine: no card stamps those.
                Ok((_, Some(from))) if own.contains(from.ip()) => {}
                Ok((received, _)) => arrivals.note(
                    filter,
                    &buf[..received.length.min(buf.len())],
                    received.hardware_ns.is_some(),
                ),
                Err(e) if crate::net::is_timeout(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(arrivals)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (interface, filter, stop);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// The live test: sets the card of `interface` to stamp, if it is not,
/// sends [`LIVE_MESSAGES`] Delay_Reqs to PTP's group on `domain` (the
/// caller picks one nobody uses; never 0), times the card's stamps of them,
/// counts the arrivals it stamps meanwhile, and puts the setting back. Ends
/// early when `stopped`. Takes about 11 s. Linux only.
pub fn live(
    interface: Ipv4Addr,
    domain: u8,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Result<LiveReport, LiveRefusal> {
    if !(1..=127).contains(&domain) {
        return Err(LiveRefusal::Domain(domain));
    }
    #[cfg(target_os = "linux")]
    {
        live_on_linux(interface, domain, stopped)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (interface, stopped);
        Err(LiveRefusal::Card(
            Refusal::NotOnThisSystem,
            Restored::Untouched,
        ))
    }
}

#[cfg(target_os = "linux")]
struct Socket {
    socket: std::net::UdpSocket,
    start: std::time::Instant,
}

#[cfg(target_os = "linux")]
impl Line for Socket {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn send(&mut self, message: &[u8]) -> io::Result<()> {
        let to = std::net::SocketAddrV4::new(ptp::MULTICAST, ptp::EVENT_PORT);
        self.socket.send_to(message, to).map(|_| ())
    }

    fn stamp(&mut self, until: Duration) -> io::Result<Option<u32>> {
        loop {
            let left = until.saturating_sub(self.now());
            match super::linux::tx_stamp(&self.socket, left)? {
                Some(stamp) if stamp.hardware_ns.is_some() => return Ok(Some(stamp.key)),
                // The kernel's own, which comes first.
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }
}

/// How often the live test looks whether a PTP program has started.
#[cfg(target_os = "linux")]
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// The socket the live test sends from: its messages cross no router and are
/// not heard on this machine.
#[cfg(target_os = "linux")]
fn test_socket(interface: Ipv4Addr) -> io::Result<std::net::UdpSocket> {
    let socket = crate::net::open_sender(interface, 1, crate::net::DSCP_CLOCK)?;
    socket.set_multicast_loop_v4(false)?;
    Ok(socket)
}

/// How long a link that the new setting took down may take to come back.
#[cfg(target_os = "linux")]
const LINK_BACK: Duration = Duration::from_secs(8);

#[cfg(target_os = "linux")]
fn live_on_linux(
    interface: Ipv4Addr,
    domain: u8,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Result<LiveReport, LiveRefusal> {
    use super::linux;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let card = |why| LiveRefusal::Card(why, Restored::Untouched);
    let name =
        linux::interface_name(interface).ok_or_else(|| card(Refusal::NoCapabilities(None)))?;
    let caps =
        linux::capabilities(&name).map_err(|e| card(Refusal::NoCapabilities(e.raw_os_error())))?;
    if !caps.hardware() {
        return Err(card(Refusal::NotOffered));
    }
    if joins_cards(linux::driver(&name).ok().as_deref()) {
        return Err(LiveRefusal::SeveralCards);
    }
    // Held to the end: one test at a time.
    let _alone = linux::system_wide_name("anyway-doctor-stamp-test")
        .map_err(|_| LiveRefusal::AnotherTest)?;
    let no_link = || crate::net::interface_link_up(&name, interface) == Some(false);
    if no_link() {
        return Err(LiveRefusal::NoLink);
    }
    let failed = |e| LiveRefusal::Send(e, Restored::Untouched);
    let socket = test_socket(interface).map_err(failed)?;
    // Numbered from this machine's clock: nobody's identity.
    let [_, _, _, a, b, c, d, e] = crate::net::local_now_ns().to_be_bytes();
    let source = ptp::PortIdentity {
        clock: ptp::ClockIdentity::from_mac([0x02, a, b, c, d, e]),
        port: 1,
    };
    let mut line = Socket {
        socket,
        start: Instant::now(),
    };
    let asked = line.socket.try_clone().map_err(failed)?;
    let look = || surely(|| program_on(&name), Duration::from_millis(150));
    let ((sends, arrivals, started), rx_filter, restored) = with_the_card_set(
        caps,
        || super::service::linux_card(&name),
        |index| linux::Phc::open(index, false).map(|phc| Box::new(phc) as Box<dyn StampClock>),
        || linux::enable_timestamping(&asked, true),
        look,
        |filter| {
            // Some drivers start the card again for a new setting.
            let set = Instant::now();
            std::thread::sleep(Duration::from_millis(300));
            while no_link() {
                if set.elapsed() > LINK_BACK || stopped() {
                    return Err(io::Error::from(io::ErrorKind::NetworkDown));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            line.start = Instant::now();
            let (done, started) = (AtomicBool::new(false), AtomicBool::new(false));
            std::thread::scope(|scope| {
                let is_done = || done.load(Ordering::Relaxed);
                let heard = scope.spawn(move || listen(interface, filter, &is_done));
                scope.spawn(|| {
                    let found = watch(look, LOOK_EVERY, &|| done.load(Ordering::Relaxed));
                    started.store(found, Ordering::Relaxed);
                });
                let stop = || stopped() || started.load(Ordering::Relaxed);
                let sends = measure(&mut line, domain, source, &stop);
                done.store(true, Ordering::Relaxed);
                let heard = heard.join().ok().and_then(Result::ok);
                sends.map(|sends| (sends, heard, started.load(Ordering::Relaxed)))
            })
        },
    )?;
    if started {
        return Err(LiveRefusal::Started(restored));
    }
    Ok(LiveReport {
        v2_0: sends[0],
        v2_1: sends[1],
        arrivals,
        rx_filter,
        restored,
    })
}

#[cfg(test)]
mod tests;
