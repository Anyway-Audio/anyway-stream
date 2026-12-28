// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Noticing that the network interface went away and came back.
//!
//! A multicast membership is joined on an interface, named by its
//! address. When the interface goes away (a USB or Thunderbolt adapter
//! unplugged, a driver reset, the address taken away), the system drops
//! the memberships it held: Linux leaves every group of a device that is
//! unregistered or loses its address, and macOS removes an interface's
//! multicast addresses with it. Nothing rejoins them when it comes back,
//! so a receive that was hearing a stream hears nothing from then on.
//!
//! So whatever keeps a membership watches whether the interface's address
//! is still among the system's ([`interface_present`]), at most once a
//! second ([`CHECK_NS`]). It is said gone only after two readings in a
//! row miss it, the second [`CONFIRM_NS`] after the first, so that one
//! list read during a reconfigure (an address taken off and put back)
//! does not stop a stream that would have kept playing. Gone, the owner
//! is told and nothing is left: the system left the groups already if the
//! interface really went, and if it did not, the stream keeps coming.
//! Back, the group is left and joined again (a membership the system kept
//! makes the leave do the work) and the owner told. A join that fails is
//! tried again at the next check.
//!
//! An address found on another interface than before without having been
//! missed (a card put in a bridge, an adapter plugged in again between two
//! looks) is no change to tell of, but the group is left on the old
//! interface and joined on the new one: a socket hears a group only on the
//! interface it joined it on. A socket held to the old one is held to the
//! new. What sends by the interface asks [`Membership::moves`]. Where
//! several interfaces hold the address, the one looked at is the one the
//! system joined the group on.
//!
//! A link that returns with the address kept is another matter. The system
//! keeps the groups and tells nobody, but a switch that forwards multicast
//! only where it is asked for (IGMP snooping) forgot, when the link went,
//! what was asked for on that port. The stream then stays away until the
//! switch's next question, which can be two minutes. So a membership also
//! notes when its link returned, and if nothing has been heard on the
//! group for 200 ms it leaves the group and joins it again 250 ms later,
//! which makes the system report it. Tried at once and, while the group
//! stays silent, again 1, 2, 6, 14, 30 and 36 s on: a Linux bridge may take
//! nothing on a port for up to 1 s after its link came up, a switch with a
//! spanning tree for 30 s. A
//! group that is heard is left alone, and one
//! whose packets come seconds apart ([`Membership::seldom`]) after the
//! first time, once any has come since the return. All of the process's memberships of one group do
//! so at the same moment, because the system reports a group only when its
//! last holder leaves and its first joins: one joined meanwhile, beside a
//! stream that went silent, takes its part in the tries still to come. One
//! that another process holds too is not reported. With more than 32
//! memberships on the interface the
//! groups take turns, over two seconds at most. A link that comes and goes
//! counts as returned once a second at most. How a returned link
//! is known, by a look ten times a second (Windows: four): on Linux by the
//! kernel's own count of carriers found, so that no break is too short; on
//! macOS and Windows, which give no such count, by the link found down and
//! then up, so that one shorter than the time between two looks can be
//! missed, and UNTESTED on a real machine there. (Two Ethernet ports on
//! copper that lost each other take over a second to agree again.)
//!
//! What sends is set up again too: a send opens its sockets again
//! ([`crate::send_session::SendSession::reopen_attempts`]), a PTP service
//! sets its sockets' sending interface again
//! ([`crate::ptp_service::PtpService::interface_resets`]). One that fails
//! is tried again after [`RETRY_FIRST_NS`], doubling to
//! [`RETRY_LONGEST_NS`], for ever.
//!
//! What this cannot see:
//!
//! - A cable pulled with the address kept (Linux keeps a static address
//!   on a device with no carrier; NetworkManager and macOS may or may not
//!   take it away): the memberships are kept too, nothing is said, and the
//!   gap is counted lost. What is done about it is above.
//! - An interface that comes back with another address: the stream was
//!   joined on the old one, which is still gone. Start the session again.
//! - A loss and return between two checks (under a second), or one seen
//!   by a single look only (under a quarter second).
//! - Until two looks have missed it (up to about 1.25 s), the gap is the
//!   owner's ordinary silence.
//! - On Linux, a socket may keep the membership of an unplugged adapter
//!   (the leave by address cannot reach an interface index that is gone),
//!   so over many plug cycles its memberships could reach the system's
//!   limit (`igmp_max_memberships`) and a join fail with `ENOBUFS`
//!   ([`join_error_text`] says so). Not measured on hardware.
//!
//! On Windows (in flight: #25) the same: the address list is
//! `GetAdaptersAddresses`, through `if-addrs`, and a send's error says
//! gone for Winsock's `WSAENETDOWN`, `WSAENETUNREACH`, `WSAEADDRNOTAVAIL`
//! and `WSAEHOSTUNREACH`. UNTESTED ON A REAL MACHINE: no adapter has been
//! unplugged under it there, so whether Windows drops the memberships, and
//! which error a send then gives, are not known.
//!
//! Only the address lists are read here (`getifaddrs`, through
//! `if-addrs`): no routing socket, no netlink. Not for a real-time thread
//! (the list is allocated); [`crate::send_session::SendSession`] learns
//! of it from its sends failing instead ([`is_gone`]).

use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

/// Least time between two looks at the system's addresses: 1 s.
pub const CHECK_NS: i64 = 1_000_000_000;

/// After a look that missed the address, when it is looked for again
/// before it is said gone: 250 ms.
pub const CONFIRM_NS: i64 = 250_000_000;

/// After its link returned, a group not heard for this long is joined
/// again (see the [module](self) documentation): 200 ms.
const QUIET_NS: i64 = 200_000_000;

/// Between leaving it and joining it again: 250 ms, in which every other
/// membership of the process (looked after each 50 ms by a session, each
/// 100 ms or so by a host's own loop) has left it too.
const APART_NS: i64 = 250_000_000;

/// When it is, after the return: at once, and while nothing is heard 1, 2,
/// 6, 14, 30 and 36 s on. A port of a spanning tree (IEEE 802.1D) listens and
/// learns for 30 s before it passes anything on: the last is for a switch
/// that begins to count a little after this end does.
const RENEW_AFTER_NS: [i64; 7] = [
    0,
    1_000_000_000,
    2_000_000_000,
    6_000_000_000,
    14_000_000_000,
    30_000_000_000,
    36_000_000_000,
];

/// Least time between two readings of an interface's link: 100 ms, one small
/// file on Linux (two or three more when it changed) and one question on macOS. On Windows 250 ms:
/// what the question costs there has not been measured.
const LOOK_NS: i64 = if cfg!(windows) {
    250_000_000
} else {
    100_000_000
};

/// A link that comes and goes is taken to have returned no more often than
/// this: 1 s. The groups are left and joined once for each.
const RETURN_AGAIN_NS: i64 = 1_000_000_000;

/// Interfaces whose links are watched at a time; more are not. The place of
/// one nobody has asked about for [`UNUSED_NS`] is free again.
const RETURNS_KEPT: usize = 16;
const UNUSED_NS: i64 = 10_000_000_000;

/// So many memberships on an interface act at once when its link returns.
/// With more, their groups are spread over [`SPREAD_EACH_NS`] for each, up to
/// [`SPREAD_MOST_NS`].
const AT_ONCE: u32 = 32;
const SPREAD_EACH_NS: i64 = 8_000_000;
const SPREAD_MOST_NS: i64 = 2_000_000_000;

/// What the system says of a link: how often it has come up, where it
/// counts that (Linux), and whether it is up, where it says.
type LinkReading = (Option<u64>, Option<bool>);

/// The interface that holds an address, looked for once a second: its link
/// is read ten times as often.
#[derive(Debug, Default)]
struct Holder {
    /// Empty: none.
    name: String,
    #[cfg_attr(not(windows), allow(dead_code))]
    index: Option<u32>,
    found_ns: Option<i64>,
    /// The index of the last that held it, and whether that was another
    /// than the one before: its count says nothing of this one's.
    last: Option<Option<u32>>,
    another: bool,
    /// How often its link had come up when that was last judged: while the
    /// count stays so, nothing else is read.
    judged: Option<u64>,
}

impl Holder {
    /// Looks for it again with `find` (its name and index) if that was
    /// [`CHECK_NS`] ago: it may have another name by now, or another
    /// interface may hold the address.
    fn refresh(&mut self, now_ns: i64, find: impl FnOnce() -> Option<(String, Option<u32>)>) {
        let known = |at: i64| now_ns.saturating_sub(at) < CHECK_NS;
        if !self.found_ns.is_some_and(known) {
            let found = find();
            if let Some((_, index)) = found {
                let before = self.last.replace(index);
                self.another |= before.is_some_and(|before| before != index);
            }
            (self.name, self.index) = found.unwrap_or_default();
            self.found_ns = Some(now_ns);
        }
    }

    /// Its count, and whether its link is up only when that says something
    /// new: a thread that receives may be the one that reads.
    fn reading(&self, ups: Option<u64>, up: impl FnOnce() -> Option<bool>) -> LinkReading {
        if ups.is_some() && ups == self.judged {
            return (ups, None);
        }
        (ups, up())
    }
}

/// One interface's link, as last read.
#[derive(Debug)]
struct Return {
    interface: Ipv4Addr,
    holder: Holder,
    looked_ns: i64,
    ups: Option<u64>,
    up: Option<bool>,
    /// When the link was found to have returned, the last time, and over how
    /// long its groups are spread.
    returned: Option<Returned>,
    /// It has returned again since, sooner than [`RETURN_AGAIN_NS`].
    again: bool,
    /// When somebody last asked; how many have since the reading before
    /// last, and before that: each membership does once a second.
    asked_ns: i64,
    asked: (u32, u32),
    counted_ns: i64,
}

/// A link's return: when it was found, and over how long the groups on it
/// are spread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Returned {
    at_ns: i64,
    spread_ns: i64,
}

impl Returned {
    /// When `group`'s turn is: the same for all who hold it.
    fn turn_ns(&self, group: Ipv4Addr) -> i64 {
        // The address's bits mixed (Fibonacci hashing), 8 of them kept.
        let turn = i64::from(u32::from(group).wrapping_mul(0x9E37_79B9) >> 24);
        self.at_ns.saturating_add(self.spread_ns * turn / 256)
    }
}

/// When the link of each interface in use last returned: one reading for
/// all the memberships on it.
#[derive(Debug)]
struct Returns([Option<Return>; RETURNS_KEPT]);

/// Changed with every return, so that all memberships see it at their next
/// poll and not each at its own second.
static RETURNED: AtomicU64 = AtomicU64::new(0);
static RETURNS: Mutex<Returns> = Mutex::new(Returns([const { None }; RETURNS_KEPT]));

impl Returns {
    /// When `interface`'s link last returned, reading it if the last
    /// reading is [`LOOK_NS`] old; and whether that was
    /// found just now. The first reading only says how it is. `counts`: a
    /// membership's one look a second that counts it.
    fn look(
        &mut self,
        interface: Ipv4Addr,
        now_ns: i64,
        counts: bool,
        read: impl FnOnce(&mut Holder) -> LinkReading,
    ) -> (Option<Returned>, bool) {
        let kept = |r: &Option<Return>| r.as_ref().is_some_and(|r| r.interface == interface);
        let free = |r: &Option<Return>| {
            r.as_ref()
                .is_none_or(|r| now_ns.saturating_sub(r.asked_ns) > UNUSED_NS)
        };
        let Some(at) = self
            .0
            .iter()
            .position(kept)
            .or_else(|| self.0.iter().position(free))
        else {
            return (None, false);
        };
        let Some(last) = self.0[at].as_mut().filter(|r| r.interface == interface) else {
            let mut holder = Holder::default();
            let (ups, up) = read(&mut holder);
            self.0[at] = Some(Return {
                interface,
                holder,
                looked_ns: now_ns,
                ups,
                up,
                returned: None,
                again: false,
                asked_ns: now_ns,
                asked: (u32::from(counts), 0),
                counted_ns: now_ns,
            });
            return (None, false);
        };
        last.asked_ns = now_ns;
        if now_ns.saturating_sub(last.counted_ns) >= CHECK_NS {
            last.asked = (0, last.asked.0);
            last.counted_ns = now_ns;
        }
        last.asked.0 = last.asked.0.saturating_add(u32::from(counts));
        if now_ns.saturating_sub(last.looked_ns) < LOOK_NS {
            return (last.returned, false);
        }
        // One that returned too soon is judged again, with the same count.
        last.holder.judged = last.ups.filter(|_| !last.again);
        let (ups, up) = read(&mut last.holder);
        if std::mem::take(&mut last.holder.another) {
            // Known from now on, as at the first reading. Who has joined on the
            // one before joins on this one for that ([`Membership::moves`]).
            (last.ups, last.up, last.again) = (None, None, false);
        }
        let returned = match (last.ups, ups) {
            (Some(before), Some(now)) => now != before,
            _ => (last.up, up) == (Some(false), Some(true)),
        };
        // Counted up but down again already: it has not returned yet.
        let returned = (returned || last.again) && up != Some(false);
        // A link that comes and goes: once a second.
        let soon = last
            .returned
            .is_some_and(|r| now_ns.saturating_sub(r.at_ns) < RETURN_AGAIN_NS);
        if returned {
            last.again = soon;
        }
        let returned = returned && !soon;
        last.looked_ns = now_ns;
        if up != Some(false) {
            // A reading that failed says nothing of the count.
            last.ups = ups.or(last.ups);
        }
        last.up = up.or(last.up);
        if returned {
            let many = last.asked.0.max(last.asked.1);
            let spread_ns = match many {
                0..=AT_ONCE => 0,
                many => (i64::from(many) * SPREAD_EACH_NS).min(SPREAD_MOST_NS),
            };
            last.returned = Some(Returned {
                at_ns: now_ns,
                spread_ns,
            });
        }
        (last.returned, returned)
    }
}

/// Reads the link of whatever holds `interface`: of `holder`, looked for
/// again when that was [`CHECK_NS`] ago.
fn read_link(interface: Ipv4Addr, now_ns: i64, holder: &mut Holder) -> LinkReading {
    holder.refresh(now_ns, || {
        let all = if_addrs::get_if_addrs().ok()?;
        let found = all.into_iter().find(|i| i.ip() == interface)?;
        Some((found.name, found.index))
    });
    if holder.name.is_empty() {
        return (None, None);
    }
    #[cfg(windows)]
    let up = || {
        holder
            .index
            .and_then(crate::windows::link::link_up_by_index)
    };
    #[cfg(not(windows))]
    let up = || crate::net::interface_link_up(&holder.name, interface);
    holder.reading(crate::net::interface_link_ups(&holder.name), up)
}

/// Readings in a row that must miss the address before it is said gone.
pub const MISSES_FOR_GONE: u8 = 2;

/// An interface address a test has taken away ([`set_away_for_test`]),
/// as its bits; 0 for none.
static AWAY_FOR_TEST: AtomicU32 = AtomicU32::new(0);

/// Whether `interface` is the address of an interface of this machine
/// now (loopback included). An unspecified address (any interface) is
/// always present, and so is a loopback address within a loopback
/// interface's network (on Linux the whole of 127.0.0.0/8 is the loopback
/// interface's, though only 127.0.0.1 is listed). Reads the system's list
/// of addresses: not for a real-time thread.
pub fn interface_present(interface: Ipv4Addr) -> bool {
    !away_for_test(interface)
        && (interface.is_unspecified() || holders(interface).is_none_or(|(held, _)| held))
}

/// The system's index of the interface that holds `interface`: `known`
/// while that one does, else the one the system takes for the address
/// ([`crate::net::interface_taken`]). `None` for no interface in particular
/// (0.0.0.0) and for an address no interface holds.
pub(crate) fn interface_index(interface: Ipv4Addr, known: Option<u32>) -> Option<u32> {
    look_for(interface, known).1
}

/// As [`interface_present`], with [`interface_index`]; `known` too when it
/// cannot be told.
fn look_for(interface: Ipv4Addr, known: Option<u32>) -> (bool, Option<u32>) {
    if away_for_test(interface) {
        return (false, None);
    }
    if interface.is_unspecified() {
        return (true, None);
    }
    let Some((present, holders)) = holders(interface) else {
        // Cannot be told: taken to be there, as before this was watched.
        return (true, known);
    };
    if known.is_some_and(|known| holders.contains(&known)) {
        return (present, known);
    }
    (present, crate::net::interface_taken(interface, &holders))
}

/// Whether an interface holds the address `interface`, and the indexes of
/// those that do. `None` when the system's list cannot be read.
fn holders(interface: Ipv4Addr) -> Option<(bool, Vec<u32>)> {
    let all = if_addrs::get_if_addrs().ok()?;
    let mut present = false;
    let mut indexes = Vec::new();
    for i in &all {
        let holds = match &i.addr {
            if_addrs::IfAddr::V4(v4) => {
                // On Linux (and Android) the whole loopback network is the loopback
                // interface's (127.0.0.2 answers with no alias); macOS
                // answers only for the addresses it lists.
                v4.ip == interface
                    || (cfg!(any(target_os = "linux", target_os = "android"))
                        && interface.is_loopback()
                        && on_loopback(v4, interface))
            }
            _ => false,
        };
        if holds {
            present = true;
            indexes.extend(i.index.filter(|index| !indexes.contains(index)));
        }
    }
    Some((present, indexes))
}

/// After a packet that came in on an interface not known to hold the
/// address, the least time to the next look for such a packet: 100 ms, so
/// that a flood from another network costs ten looks a second.
const LOOK_AGAIN_NS: i64 = 100_000_000;

/// The interfaces that hold an address, for a stream sent to it that is
/// taken only as it comes in on one of them.
#[derive(Debug)]
pub(crate) struct Holders {
    address: Ipv4Addr,
    /// The system's indexes of those that held it at the last look that
    /// found any. None: not known yet.
    indexes: Vec<u32>,
    next_check_ns: i64,
    next_again_ns: i64,
    look: fn(Ipv4Addr) -> Option<(bool, Vec<u32>)>,
}

impl Holders {
    /// Those of `address`, looked for now.
    pub(crate) fn of(address: Ipv4Addr) -> Self {
        Self::found_by(address, holders)
    }

    fn found_by(address: Ipv4Addr, look: fn(Ipv4Addr) -> Option<(bool, Vec<u32>)>) -> Self {
        let mut holders = Holders {
            address,
            indexes: Vec::new(),
            next_check_ns: i64::MIN,
            next_again_ns: i64::MIN,
            look,
        };
        holders.look_now();
        holders
    }

    fn look_now(&mut self) {
        // While none holds it, those that did are remembered: what comes
        // in on another is another network's still.
        if let Some((_, indexes)) = (self.look)(self.address).filter(|(_, i)| !i.is_empty()) {
            self.indexes = indexes;
        }
    }

    /// Looks again, at most once every [`CHECK_NS`].
    pub(crate) fn poll(&mut self, now_ns: i64) {
        if now_ns >= self.next_check_ns {
            self.next_check_ns = now_ns.saturating_add(CHECK_NS);
            self.look_now();
        }
    }

    /// Whether a packet read at `now_ns` that came in on the interface with
    /// index `on` came in on one that holds the address, or from this
    /// computer itself. For one that did not, it looks again first, at most
    /// once every [`LOOK_AGAIN_NS`]: the interface may have been made anew.
    /// Where either is not known it is taken to have: a stream is not to
    /// fall silent for it.
    pub(crate) fn take(&mut self, on: Option<u32>, now_ns: i64) -> bool {
        // Loopback is the first interface of a system, by its index.
        const LOOPBACK: u32 = 1;
        let Some(on) = on.filter(|&on| on != LOOPBACK) else {
            return true;
        };
        let known = |h: &Self| h.indexes.is_empty() || h.indexes.contains(&on);
        if !known(self) && now_ns >= self.next_again_ns {
            self.next_again_ns = now_ns.saturating_add(LOOK_AGAIN_NS);
            self.look_now();
        }
        known(self)
    }
}

/// Whether the interface holding `address` has a link: a cable with
/// something at its other end, a Wi-Fi network joined. `None` when the
/// system cannot say. `Some(false)` too when no interface of this machine
/// holds the address (it is gone).
///
/// Asked of whatever interface holds the address **now**: an address that
/// moved to another interface is answered for that one. A program with
/// sockets on the interface it started on asks [`link_up_on`] instead.
///
/// - Loopback is up while its address is there.
/// - **Linux**: down when the interface is turned off, or its `carrier` in
///   sysfs is 0. An interface with no hardware in it or under it (a
///   tunnel, a dummy, a veth, a bridge of only such) that has no carrier
///   is `None`, not down; a bridge, bond or VLAN on a real card is
///   answered as the kernel answers for it.
/// - **macOS**: the status in the interface's media word
///   (`SIOCGIFMEDIA`), the one `ifconfig` prints as `status: active`.
///   `inactive` counts as down only on an `en` interface of the Ethernet
///   or Wi-Fi type; any other is `None`.
/// - **Windows**: the adapter's operational status. Down counts only on
///   what Windows flags as a hardware interface; a virtual adapter
///   (Hyper-V's `vEthernet`, a VPN) that is not up is `None`.
/// - Elsewhere `None`, while an interface holds the address.
///
/// What it cannot see: anything past the first switch or access point.
///
/// Reads only, and sends nothing: the system's address list and one or two
/// questions about one interface. It allocates and makes system calls that
/// take as long as they take: **never call it on the audio thread** or any
/// other real-time one. Once a second is enough. Measured on 2026-12-22 (a
/// debug build, 200 calls for each interface; medians, and the longest):
///
/// | System | Median | Longest |
/// |---|---|---|
/// | Linux laptop | 0.04 to 0.05 ms | 0.52 ms |
/// | Mac | 0.15 to 0.17 ms | 1.67 ms |
/// | Windows 11 desktop | 1.9 to 4.2 ms | 7.5 ms |
///
/// A Mac's Ethernet adapter with no cable in it has not been tried.
pub fn link_up(address: Ipv4Addr) -> Option<bool> {
    link_up_where(address, None)
}

/// As [`link_up`], for a program that knows its interface by name
/// ([`crate::net::interfaces`]): `Some(false)` also when another interface
/// holds the address now, since what was joined and bound on the first is
/// not on that one.
pub fn link_up_on(name: &str, address: Ipv4Addr) -> Option<bool> {
    link_up_where(address, Some(name))
}

fn link_up_where(address: Ipv4Addr, name: Option<&str>) -> Option<bool> {
    if away_for_test(address) {
        return Some(false);
    }
    let holders: Vec<String> = if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .filter(|i| match &i.addr {
            if_addrs::IfAddr::V4(v4) => {
                v4.ip == address
                    || (cfg!(any(target_os = "linux", target_os = "android"))
                        && address.is_loopback()
                        && on_loopback(v4, address))
            }
            _ => false,
        })
        .map(|i| i.name)
        .collect();
    let holder = match name {
        Some(name) => holders.iter().find(|h| *h == name),
        None => holders.first(),
    };
    let Some(holder) = holder else {
        return Some(false);
    };
    if address.is_loopback() {
        return Some(true);
    }
    crate::net::interface_link_up(holder, address)
}

/// Whether `address` lies in the network of `listed`, a loopback
/// interface's address.
fn on_loopback(listed: &if_addrs::Ifv4Addr, address: Ipv4Addr) -> bool {
    let mask = u32::from(listed.netmask);
    listed.ip.is_loopback() && u32::from(listed.ip) & mask == u32::from(address) & mask
}

/// Whether a test has taken `interface` away. A few atomic loads: safe
/// on a real-time thread.
pub(crate) fn away_for_test(interface: Ipv4Addr) -> bool {
    let away = AWAY_FOR_TEST.load(Ordering::SeqCst);
    away != 0 && away == u32::from(interface)
}

/// The system's "address not available" (`EADDRNOTAVAIL`: 49 on macOS,
/// 99 on Linux; Winsock's `WSAEADDRNOTAVAIL`, 10049): what binding to,
/// or sending multicast from, an address the machine no longer holds
/// gives. [`is_gone`] takes it as gone.
#[cfg(unix)]
pub(crate) const ADDRESS_NOT_AVAILABLE: i32 = libc::EADDRNOTAVAIL;
#[cfg(not(unix))]
pub(crate) const ADDRESS_NOT_AVAILABLE: i32 = 10049; // WSAEADDRNOTAVAIL

/// Times a test has taken an address away ([`set_away_for_test`]), so
/// that a socket opened before the latest can be told from one opened
/// after it.
static AWAY_GENERATION: AtomicU64 = AtomicU64::new(0);

/// For tests only, behind the `test-hooks` feature, not a stable
/// interface: from now on `interface` reads as gone
/// ([`interface_present`] false, and a send from it fails as a send from
/// a vanished interface does), until called again with `away` false. One
/// address at a time, for the whole process.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn set_away_for_test(interface: Ipv4Addr, away: bool) {
    if away {
        AWAY_GENERATION.fetch_add(1, Ordering::SeqCst);
    }
    AWAY_FOR_TEST.store(
        if away { u32::from(interface) } else { 0 },
        Ordering::SeqCst,
    );
}

/// How many times a test has taken an address away: a socket opened
/// when this was lower was open across an away. One atomic load.
pub(crate) fn away_generation() -> u64 {
    AWAY_GENERATION.load(Ordering::SeqCst)
}

/// Whether a failed send or read says the interface or its address is
/// gone (`ENETDOWN`, `ENETUNREACH`, `EADDRNOTAVAIL`, `ENODEV`, `ENXIO`,
/// `EHOSTUNREACH`), not that one packet could not be sent. Which of these
/// a system gives for an unplugged adapter is not measured here.
pub fn is_gone(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            error.raw_os_error(),
            Some(
                libc::ENETDOWN
                    | libc::ENETUNREACH
                    | libc::EADDRNOTAVAIL
                    | libc::ENODEV
                    | libc::ENXIO
                    | libc::EHOSTUNREACH
            )
        )
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Networking::WinSock::{
            WSAEADDRNOTAVAIL, WSAEHOSTUNREACH, WSAENETDOWN, WSAENETUNREACH,
        };
        matches!(
            error.raw_os_error(),
            Some(WSAENETDOWN | WSAENETUNREACH | WSAEADDRNOTAVAIL | WSAEHOSTUNREACH)
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        matches!(
            error.kind(),
            io::ErrorKind::AddrNotAvailable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::NetworkDown
        )
    }
}

/// Whether the machine holds `interface` now, judged by binding a socket
/// to it (`EADDRNOTAVAIL` while it does not). Unlike
/// [`interface_present`] it allocates nothing (a socket opened, bound and
/// closed), so a real-time thread may look, rarely. A socket that cannot
/// be opened, or a bind refused for another reason, cannot tell: taken to
/// be there, so that what is tried next says why it fails.
pub(crate) fn address_assigned(interface: Ipv4Addr) -> bool {
    if away_for_test(interface) {
        return false;
    }
    if interface.is_unspecified() {
        return true;
    }
    let Ok(socket) = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None) else {
        return true;
    };
    match socket.bind(&socket2::SockAddr::from(std::net::SocketAddrV4::new(
        interface, 0,
    ))) {
        Ok(()) => true,
        Err(error) => !is_gone(&error),
    }
}

/// The first wait before trying again what an interface's return should
/// have made work (a send's sockets opened again, the PTP sockets' sending
/// interface set again) and did not: 1 s.
pub const RETRY_FIRST_NS: i64 = 1_000_000_000;

/// The longest such wait: 30 s. Each try that does not end it doubles the
/// wait, up to this, forever: it is never given up.
pub const RETRY_LONGEST_NS: i64 = 30_000_000_000;

/// When to try again something the interface's return should have made
/// work: at once the first time, then after [`RETRY_FIRST_NS`], doubling
/// to [`RETRY_LONGEST_NS`], until [`Retry::reset`] says it worked. Pure:
/// the time is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Retry {
    next_ns: Option<i64>,
    wait_ns: i64,
    /// The waits are divided by this: 1 but in tests.
    scale: i64,
}

impl Retry {
    pub(crate) const fn new() -> Self {
        Retry {
            next_ns: None,
            wait_ns: RETRY_FIRST_NS,
            scale: 1,
        }
    }

    /// Whether a try has been made since the last reset.
    pub(crate) fn waiting(&self) -> bool {
        self.next_ns.is_some()
    }

    /// Whether a try is due at `now_ns`.
    pub(crate) fn due(&self, now_ns: i64) -> bool {
        self.next_ns.is_none_or(|at| now_ns >= at)
    }

    /// A try made at `now_ns` that did not end it: the next waits, and
    /// the wait after that is twice as long, up to the longest.
    pub(crate) fn tried(&mut self, now_ns: i64) {
        self.next_ns = Some(now_ns.saturating_add(self.wait_ns / self.scale));
        self.wait_ns = (self.wait_ns * 2).min(RETRY_LONGEST_NS);
    }

    /// It worked: the next time anything fails, tried at once again.
    pub(crate) fn reset(&mut self) {
        self.next_ns = None;
        self.wait_ns = RETRY_FIRST_NS;
    }

    /// For tests: the waits run `scale` times as fast (1 to 1,000).
    pub(crate) fn set_scale(&mut self, scale: u32) {
        self.scale = i64::from(scale.clamp(1, 1_000));
    }

    /// The wait divided as the tests ask.
    pub(crate) fn scaled(&self, ns: i64) -> i64 {
        ns / self.scale
    }
}

/// What a [`LinkWatch`] saw change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LinkChange {
    /// The interface's address is no longer the machine's.
    Gone,
    /// It is again.
    Back,
}

/// Watches whether one interface address is present, judging the
/// readings it is given. Pure: [`LinkWatch::observe`] takes a reading
/// (tests); [`LinkWatch::poll`] reads the system when a check is due.
/// Gone takes [`MISSES_FOR_GONE`] readings in a row that miss it; back,
/// one that finds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkWatch {
    interface: Ipv4Addr,
    present: bool,
    /// Readings in a row that missed it while it was present.
    misses: u8,
    next_check_ns: Option<i64>,
    /// The system's index of the interface that held it at the last look
    /// that found it, where the system says.
    index: Option<u32>,
    /// That of the interface that held it before, when it was found on
    /// another, until [`LinkWatch::take_moved_from`].
    moved_from: Option<u32>,
}

impl LinkWatch {
    /// Watching `interface`, taken to be present now.
    pub const fn new(interface: Ipv4Addr) -> Self {
        LinkWatch {
            interface,
            present: true,
            misses: 0,
            next_check_ns: None,
            index: None,
            moved_from: None,
        }
    }

    /// The interface that held the address before, if it has moved to
    /// another (or its own was made again) since this was last asked.
    fn take_moved_from(&mut self) -> Option<u32> {
        self.moved_from.take()
    }

    /// The address watched.
    pub fn interface(&self) -> Ipv4Addr {
        self.interface
    }

    /// Whether it was present at the last look.
    pub fn present(&self) -> bool {
        self.present
    }

    /// A reading: whether the address is present now. While it is taken
    /// to be present, a reading that misses it says nothing until
    /// [`MISSES_FOR_GONE`] have in a row.
    pub fn observe(&mut self, present: bool) -> Option<LinkChange> {
        match (self.present, present) {
            (true, false) => {
                self.misses = self.misses.saturating_add(1);
                if self.misses < MISSES_FOR_GONE {
                    return None;
                }
                self.present = false;
                self.misses = 0;
                Some(LinkChange::Gone)
            }
            (false, true) => {
                self.present = true;
                Some(LinkChange::Back)
            }
            (true, true) => {
                self.misses = 0;
                None
            }
            (false, false) => None,
        }
    }

    /// Whether a reading missed it and another is due before it is said
    /// gone.
    pub fn doubting(&self) -> bool {
        self.present && self.misses > 0
    }

    /// Taken to be gone at once (a join after it came back failed).
    fn fall_back(&mut self) {
        self.present = false;
        self.misses = 0;
    }

    /// Looks at the system's addresses if a check is due at local time
    /// `now_ns` (one at most every [`CHECK_NS`]).
    pub fn poll(&mut self, now_ns: i64) -> Option<LinkChange> {
        if self.next_check_ns.is_some_and(|due| now_ns < due) {
            return None;
        }
        // Joined by its address when it is back: the system says where.
        let known = self.index.filter(|_| self.present);
        let (present, index) = look_for(self.interface, known);
        let change = self.observe(present);
        if present && index.is_some() && index != self.index {
            self.moved_from = self.index.or(self.moved_from);
            self.index = index;
        }
        let wait = if self.doubting() {
            CONFIRM_NS
        } else {
            CHECK_NS
        };
        self.next_check_ns = Some(now_ns + wait);
        change
    }

    /// Looks again at the next poll, whenever it is (after a join that
    /// failed, say).
    pub fn check_soon(&mut self) {
        self.next_check_ns = None;
    }
}

/// A multicast membership kept on one interface: joined again when the
/// interface comes back after going away. Nothing is left when it goes:
/// the system did that if it really went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Membership {
    group: Ipv4Addr,
    watch: LinkWatch,
    /// Times it was joined again after the interface came back.
    rejoins: u64,
    /// See [`Membership::moves`].
    moves: u64,
    /// Why the last join again failed, while it has not succeeded since:
    /// the error's kind and the system's code.
    join_error: Option<(io::ErrorKind, Option<i32>)>,
    /// The sources the group is joined for, the first `source_count`;
    /// none: for any source.
    sources: [Ipv4Addr; crate::net::MAX_SSM_SOURCES],
    source_count: u8,
    /// Whether the membership held now is for those sources (it is not
    /// when the system refused that and the group was joined for any
    /// source instead).
    source_specific: bool,
    /// Whether the last join for the sources was refused (see
    /// [`Membership::source_refused`]).
    source_refused: bool,
    renewal: Renewal,
}

/// A membership's own part in joining again after its link returned (see
/// the [module](self) documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Renewal {
    /// When the group was last heard, as told ([`Membership::heard`]).
    heard_ns: Option<i64>,
    /// Its packets come seconds apart ([`Membership::seldom`]).
    seldom: bool,
    /// Looked for the first time: of a return before that, only the tries
    /// still to come are its.
    begun: bool,
    /// [`RETURNED`] at the last look, when the next is due, and when the
    /// next that counts it among the interface's memberships.
    seen: u64,
    next_look_ns: i64,
    next_count_ns: i64,
    /// The last return it has heard of, and its group's turn after it.
    returned: Option<Returned>,
    turn_ns: i64,
    /// How many of [`RENEW_AFTER_NS`] are done.
    done: usize,
    /// When the group was left, until it is joined again.
    left_ns: Option<i64>,
}

impl Renewal {
    const NEW: Renewal = Renewal {
        heard_ns: None,
        seldom: false,
        begun: false,
        seen: 0,
        next_look_ns: 0,
        next_count_ns: 0,
        returned: None,
        turn_ns: 0,
        done: RENEW_AFTER_NS.len(),
        left_ns: None,
    };

    /// Whether it is time to leave `group`, given when the link last
    /// returned. While the group is heard no try is used up.
    fn leaves(&mut self, group: Ipv4Addr, returned: Option<Returned>, now_ns: i64) -> bool {
        let begins = !std::mem::replace(&mut self.begun, true);
        if returned != self.returned {
            self.returned = returned;
            self.done = 0;
            self.turn_ns = returned.map_or(0, |r| r.turn_ns(group));
            if begins {
                // Joined since. What it was joined beside leaves the group
                // to have it reported, in vain while this one stays: so
                // from now on it leaves with them. A try begun less than
                // APART_NS ago is one of these: they are out of it still.
                let over = now_ns.saturating_sub(self.turn_ns).saturating_sub(APART_NS);
                self.done = RENEW_AFTER_NS.iter().take_while(|t| **t <= over).count();
            }
        }
        let (Some(returned), Some(after)) = (self.returned, RENEW_AFTER_NS.get(self.done)) else {
            return false;
        };
        if now_ns < self.turn_ns.saturating_add(*after) {
            return false;
        }
        let last = RENEW_AFTER_NS[RENEW_AFTER_NS.len() - 1];
        if now_ns > self.turn_ns.saturating_add(last + CHECK_NS) {
            // Silent now for a reason of its own.
            self.done = RENEW_AFTER_NS.len();
            return false;
        }
        let heard = self.heard_ns.is_some_and(|heard| match self.seldom {
            // Once in any case: what came may have come by another way.
            true => self.done > 0 && heard >= returned.at_ns,
            false => now_ns.saturating_sub(heard) < QUIET_NS,
        });
        if heard {
            return false;
        }
        // The next is the first that is not due yet.
        let due = |after: &&i64| now_ns >= self.turn_ns.saturating_add(**after);
        self.done = RENEW_AFTER_NS.iter().take_while(due).count();
        // Who does not say what is heard may be breaking a stream that
        // plays: once is enough.
        if self.heard_ns.is_none() {
            self.done = RENEW_AFTER_NS.len();
        }
        true
    }
}

impl Membership {
    /// `group`, joined on `interface` already (as [`crate::net::open_receiver`]
    /// does).
    pub const fn joined(group: Ipv4Addr, interface: Ipv4Addr) -> Self {
        Membership {
            group,
            watch: LinkWatch::new(interface),
            rejoins: 0,
            moves: 0,
            join_error: None,
            sources: [Ipv4Addr::UNSPECIFIED; crate::net::MAX_SSM_SOURCES],
            source_count: 0,
            source_specific: false,
            source_refused: false,
            renewal: Renewal::NEW,
        }
    }

    /// Tells it that the group was heard at local time `now_ns`: only a
    /// group gone silent is joined again when the link returns. A few
    /// instructions, for every packet.
    pub fn heard(&mut self, now_ns: i64) {
        self.renewal.heard_ns = Some(now_ns);
    }

    /// For a group whose packets come seconds or minutes apart
    /// (announcements, PTP): it is joined again once when the link returns,
    /// and more often only until anything has come since, rather than within
    /// the last 200 ms.
    pub const fn seldom(mut self) -> Self {
        self.renewal.seldom = true;
        self
    }

    /// As [`Membership::joined`], for a group joined as `how` says
    /// ([`crate::net::open_receiver_from`]) for `sources`, which are kept
    /// to be joined for again.
    pub fn joined_from(
        group: Ipv4Addr,
        interface: Ipv4Addr,
        sources: &[Ipv4Addr],
        how: &crate::net::GroupJoin,
    ) -> Self {
        let mut membership = Membership::joined(group, interface);
        membership.set_sources(sources);
        membership.source_specific = how.source_specific;
        membership.source_refused = how.warning.is_some();
        membership
    }

    fn set_sources(&mut self, sources: &[Ipv4Addr]) {
        // More than can be joined one by one is not asked for.
        let kept = if sources.len() > self.sources.len() {
            &[]
        } else {
            sources
        };
        self.sources[..kept.len()].copy_from_slice(kept);
        self.source_count = kept.len() as u8;
    }

    fn source_list(&self) -> &[Ipv4Addr] {
        &self.sources[..self.source_count as usize]
    }

    /// Whether the system refused to join the group for the sources asked
    /// for, at the last join (the group is then joined for any source).
    pub fn source_refused(&self) -> bool {
        self.source_refused
    }

    /// Joined for the sources given (not for any source) at the last join.
    pub fn source_specific(&self) -> bool {
        self.source_specific
    }

    /// Changes the sources the group is joined for to `sources` (none: for
    /// any source): the old membership is left and the new one joined on
    /// `socket`, if the interface is there; else it is kept for when it is
    /// back. Says how the group was joined, or why it could not be. A
    /// unicast address has no membership: the sources are only kept.
    pub fn change_sources(
        &mut self,
        socket: &UdpSocket,
        sources: &[Ipv4Addr],
    ) -> io::Result<crate::net::GroupJoin> {
        if !self.group.is_multicast() {
            self.set_sources(sources);
            return Ok(crate::net::GroupJoin {
                source_specific: false,
                warning: None,
            });
        }
        // The old memberships are left whether the interface is there or
        // not (the system may have kept them while it was away).
        self.leave(socket);
        self.source_specific = false;
        self.renewal.left_ns = None;
        self.set_sources(sources);
        if !self.watch.present() {
            return Ok(crate::net::GroupJoin {
                source_specific: false,
                warning: None,
            });
        }
        self.join(socket)
    }

    /// Leaves the group, however and wherever it was joined.
    fn leave(&self, socket: &UdpSocket) {
        let handle = socket2::SockRef::from(socket);
        let _ = crate::net::leave_group(
            &handle,
            &self.group,
            &self.watch.interface(),
            self.source_list(),
            self.source_specific,
        );
        // By address, the system looks only on the interface it would take
        // for it now, which may be another.
        if let Some(index) = self.watch.index {
            leave_on(socket, self.group, index);
        }
    }

    /// Joins the group on the interface that holds the address, and goes
    /// by that one from now on, the socket held to it if it was to one.
    /// Refused, it is tried again as when the interface comes back.
    fn join(&mut self, socket: &UdpSocket) -> io::Result<crate::net::GroupJoin> {
        let handle = socket2::SockRef::from(socket);
        let interface = self.watch.interface();
        match crate::net::join_group(&handle, &self.group, &interface, self.source_list()) {
            Ok(how) => {
                self.join_error = None;
                self.source_specific = how.source_specific;
                self.source_refused = how.warning.is_some();
                let index = interface_index(interface, None);
                if index.is_some() && index != self.watch.index {
                    self.watch.index = index;
                    self.moves += 1;
                }
                if let (Some(_), Some(index)) = (crate::net::held_to_interface(&handle), index) {
                    crate::net::hold_to_interface(&handle, index);
                }
                Ok(how)
            }
            Err(error) => {
                self.source_specific = false;
                self.join_error = Some((error.kind(), error.raw_os_error()));
                self.watch.fall_back();
                Err(error)
            }
        }
    }

    /// Whether the interface was there at the last look.
    pub fn present(&self) -> bool {
        self.watch.present()
    }

    /// Times the group was joined again.
    pub fn rejoins(&self) -> u64 {
        self.rejoins
    }

    /// Times the interface joined on was found to be another than before,
    /// also when it was away between. [`Membership::poll`] says nothing of
    /// one that was not: what else was set up for the interface (what a
    /// socket sends by) is to be set up again when this has grown.
    pub fn moves(&self) -> u64 {
        self.moves
    }

    /// Whether the last try at joining the group again failed (no
    /// allocation, unlike [`Membership::join_failure`]).
    pub fn join_failed(&self) -> bool {
        self.join_error.is_some()
    }

    /// Why joining the group again failed, if the last try did: `None`
    /// once a join succeeds. `ENOBUFS` names its likely cause (see
    /// [`join_error_text`]).
    pub fn join_failure(&self) -> Option<String> {
        self.join_error
            .map(|(kind, code)| join_error_text(self.group, kind, code))
    }

    /// Looks at the interface if a check is due, and keeps `socket`'s
    /// membership to match: says what changed. [`LinkChange::Back`] is
    /// said once the group is joined again; a join that fails is tried at
    /// the next check, and until then the interface counts as gone.
    pub fn poll(&mut self, socket: &UdpSocket, now_ns: i64) -> Option<LinkChange> {
        if !self.group.is_multicast() {
            return None;
        }
        let first = self.watch.index.is_none();
        let change = self.watch.poll(now_ns);
        let old = self.watch.take_moved_from();
        self.moves += u64::from(old.is_some());
        let change = self.follow(socket, change);
        // Whether it was joined on another interface than the one it is
        // watched on, before the first look.
        let elsewhere = first
            && change.is_none()
            && self.watch.index.is_some_and(|index| {
                !crate::net::joined_on(&socket2::SockRef::from(socket), &self.group, index)
            });
        if let Some(old) = old {
            // By index: the address is another interface's now. Refused
            // when the system left the group with the old interface.
            leave_on(socket, self.group, old);
        } else if elsewhere {
            for i in if_addrs::get_if_addrs().unwrap_or_default() {
                if let Some(index) = i.index {
                    leave_on(socket, self.group, index);
                }
            }
            self.moves += 1;
        }
        if change.is_none() && (old.is_some() || elsewhere) {
            self.renewal.left_ns = None;
            self.follow(socket, Some(LinkChange::Back));
        } else if change.is_none() && self.watch.present() {
            self.renew(socket, now_ns, read_link);
        } else {
            // Joined afresh, or to be.
            self.renewal.left_ns = None;
        }
        change
    }

    /// Joins the group again if its link returned and it is not heard (see
    /// the [module](self) documentation). Never waits for another thread's
    /// look: it is this one's turn at the next poll.
    fn renew(
        &mut self,
        socket: &UdpSocket,
        now_ns: i64,
        read: impl FnOnce(Ipv4Addr, i64, &mut Holder) -> LinkReading,
    ) {
        let interface = self.watch.interface();
        if let Some(left) = self.renewal.left_ns {
            if now_ns.saturating_sub(left) >= APART_NS {
                self.renewal.left_ns = None;
                self.join_again(socket);
            }
            return;
        }
        let epoch = RETURNED.load(Ordering::Acquire);
        let r = &mut self.renewal;
        if epoch != r.seen || now_ns >= r.next_look_ns {
            let Ok(mut returns) = RETURNS.try_lock() else {
                return;
            };
            let counts = now_ns >= r.next_count_ns;
            if counts {
                r.next_count_ns = now_ns.saturating_add(CHECK_NS);
            }
            let (returned, just_now) =
                returns.look(interface, now_ns, counts, |on| read(interface, now_ns, on));
            drop(returns);
            if just_now {
                RETURNED.fetch_add(1, Ordering::Release);
            }
            r.seen = epoch;
            r.next_look_ns = now_ns.saturating_add(LOOK_NS);
            if !r.leaves(self.group, returned, now_ns) {
                return;
            }
        } else if !r.leaves(self.group, r.returned, now_ns) {
            return;
        }
        r.left_ns = Some(now_ns);
        self.leave(socket);
    }

    /// Joins the group it has left. Refused, it is tried again as when the
    /// interface comes back. Whether it was joined.
    fn join_again(&mut self, socket: &UdpSocket) -> bool {
        let joined = self.join(socket).is_ok();
        self.rejoins += u64::from(joined);
        joined
    }

    /// As [`Membership::poll`], with a reading given (tests).
    #[cfg(test)]
    fn observe(&mut self, socket: &UdpSocket, present: bool) -> Option<LinkChange> {
        let change = self.watch.observe(present);
        self.follow(socket, change)
    }

    fn follow(&mut self, socket: &UdpSocket, change: Option<LinkChange>) -> Option<LinkChange> {
        match change {
            // Nothing left: if the interface really went, the system
            // left its groups with it; if a reading was wrong, the stream
            // keeps coming. Back leaves first all the same.
            Some(LinkChange::Gone) => Some(LinkChange::Gone),
            Some(LinkChange::Back) => {
                // Left first: a membership the system kept would make the
                // join fail with "address in use".
                self.leave(socket);
                // Refused: still gone, looked at again next time.
                self.join_again(socket).then_some(LinkChange::Back)
            }
            None => None,
        }
    }
}

/// Leaves `group` on the interface with the system's index `index`, for
/// whatever sources it was joined.
fn leave_on(socket: &UdpSocket, group: Ipv4Addr, index: u32) {
    let on = socket2::InterfaceIndexOrAddress::Index(index);
    let _ = socket2::SockRef::from(socket).leave_multicast_v4_n(&group, &on);
}

/// What a failed join of `group` again says, from the error's `kind` and
/// the system's `code`. `ENOBUFS` is told with its likely cause: on Linux
/// a leave by address cannot remove a membership kept for an unplugged
/// adapter's old interface index, so over many plug cycles a socket's
/// memberships can reach the system's limit (`igmp_max_memberships`).
/// Not measured on hardware.
pub fn join_error_text(group: Ipv4Addr, kind: io::ErrorKind, code: Option<i32>) -> String {
    let error = code.map_or_else(|| io::Error::from(kind), io::Error::from_raw_os_error);
    #[cfg(unix)]
    let full = code == Some(libc::ENOBUFS);
    #[cfg(not(unix))]
    let full = false;
    if full {
        format!(
            "joining {group} again failed: {error}: the socket's group memberships are \
             likely at the system's limit (igmp_max_memberships on Linux), from \
             memberships left behind by an adapter unplugged and plugged again; \
             start the session again"
        )
    } else {
        format!("joining {group} again failed: {error}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_up_only_on_the_interface_that_holds_the_address() {
        let lo = Ipv4Addr::LOCALHOST;
        assert_eq!(link_up(lo), Some(true));
        let name = if_addrs::get_if_addrs()
            .unwrap()
            .into_iter()
            .find(|i| i.ip() == std::net::IpAddr::V4(lo))
            .unwrap()
            .name;
        assert_eq!(link_up_on(&name, lo), Some(true));
        // Held, but by another interface than the one asked about.
        assert_eq!(link_up_on("nothing0", lo), Some(false));
        if cfg!(target_os = "linux") {
            assert_eq!(link_up(Ipv4Addr::new(127, 0, 0, 2)), Some(true));
        }
        // A documentation address is no address of this machine.
        let gone = Ipv4Addr::new(192, 0, 2, 1);
        assert_eq!(link_up(gone), Some(false));
        assert_eq!(link_up_on(&name, gone), Some(false));
    }

    /// The interface that holds the address is kept in mind while it does,
    /// and said once when another does.
    #[test]
    fn an_address_on_another_interface_is_noticed_once() {
        let mut watch = LinkWatch::new(Ipv4Addr::LOCALHOST);
        assert_eq!(watch.poll(0), None);
        let lo = crate::net::interface_index(Ipv4Addr::LOCALHOST);
        assert!(lo.is_some());
        assert_eq!((watch.index, watch.take_moved_from()), (lo, None));
        watch.index = Some(4_000);
        assert_eq!(watch.poll(CHECK_NS), None);
        assert_eq!((watch.index, watch.take_moved_from()), (lo, Some(4_000)));
        assert_eq!(watch.take_moved_from(), None);
    }

    /// Joined somewhere else than on the interface it is watched on, before
    /// the first look: joined there then, once, and told as a move.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_group_joined_elsewhere_before_the_first_look_is_joined_here() {
        let group = Ipv4Addr::new(239, 255, 83, 226);
        let Some(pair) = loopback_pair(group) else {
            return;
        };
        let mut membership = Membership::joined(group, Ipv4Addr::LOCALHOST);
        let options = socket2::SockRef::from(&pair.0);
        options
            .leave_multicast_v4(&group, &Ipv4Addr::LOCALHOST)
            .unwrap();
        assert!(!heard(&pair, group, 2));
        assert_eq!(membership.poll(&pair.0, 0), None);
        assert!(heard(&pair, group, 3));
        assert_eq!((membership.moves(), membership.rejoins()), (1, 1));
        for now in 1..5 {
            assert_eq!(membership.poll(&pair.0, now * CHECK_NS), None);
        }
        assert_eq!((membership.moves(), membership.rejoins()), (1, 1));
    }

    /// Every interface that holds the address counts, one made anew from its
    /// first packet on; another network's is left out, at ten looks a second
    /// at most, and also while no interface holds the address.
    #[test]
    fn packets_are_taken_by_the_interfaces_that_hold_the_address() {
        use std::sync::atomic::AtomicUsize;
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static HELD_BY: Mutex<Option<Vec<u32>>> = Mutex::new(None);
        let looks = || LOOKS.load(Ordering::SeqCst);
        let held_by = |indexes: Option<&[u32]>| {
            *HELD_BY.lock().unwrap() = indexes.map(<[u32]>::to_vec);
        };
        let look = |_| {
            LOOKS.fetch_add(1, Ordering::SeqCst);
            let indexes = HELD_BY.lock().unwrap().clone();
            indexes.map(|indexes| (!indexes.is_empty(), indexes))
        };
        // The system's list cannot be read: all is taken.
        let mut holders = Holders::found_by(Ipv4Addr::LOCALHOST, look);
        assert!(holders.take(Some(9), 0));
        held_by(Some(&[7, 8]));
        holders.poll(0);
        for (on, taken) in [(Some(7), true), (Some(8), true), (Some(9), false)] {
            assert_eq!(holders.take(on, 0), taken, "{on:?}");
        }
        assert!(holders.take(Some(1), 0), "from this computer");
        assert!(holders.take(None, 0));
        // A flood from another network: ten looks a second.
        let before = looks();
        for ms in 0..1_000 {
            assert!(!holders.take(Some(9), 1_000_000 * ms));
        }
        assert_eq!(looks() - before, 9);
        // Away: the other network's is none of ours.
        held_by(Some(&[]));
        holders.poll(CHECK_NS);
        assert!(!holders.take(Some(9), 2 * CHECK_NS));
        // Made anew: at its first packet, not at the next look.
        held_by(Some(&[12]));
        assert!(holders.take(Some(12), 2 * CHECK_NS + LOOK_AGAIN_NS));
        assert!(!holders.take(Some(7), 2 * CHECK_NS + LOOK_AGAIN_NS));
    }

    /// Not a check: prints what [`link_up`] says of every interface and
    /// what one call costs, to be read on a machine whose links are known:
    /// `cargo test -p anyway-stream --lib link_up_of_every_interface -- --ignored --nocapture`
    #[test]
    #[ignore = "prints this machine's interfaces; run by hand"]
    fn link_up_of_every_interface() {
        for i in if_addrs::get_if_addrs().unwrap() {
            let std::net::IpAddr::V4(address) = i.ip() else {
                continue;
            };
            let mut took: Vec<_> = (0..200)
                .map(|_| {
                    let start = std::time::Instant::now();
                    std::hint::black_box(link_up(address));
                    start.elapsed()
                })
                .collect();
            took.sort();
            println!(
                "{:<20} {:<10} link_up {:?}  median {:?}, longest {:?}",
                i.name,
                format!("{:?}", crate::net::link_kind(address)),
                link_up(address),
                took[took.len() / 2],
                took[took.len() - 1],
            );
        }
        #[cfg(target_os = "macos")]
        for n in 0..16 {
            let name = format!("en{n}");
            if let Some((status, media)) = crate::net::mac_media(&name) {
                println!(
                    "{name:<20} by name: status {status:#x}, media {media:#x}, {:?}",
                    crate::net::mac_media_up(&name, status, media)
                );
            }
        }
    }

    #[test]
    fn a_loopback_address_in_the_loopback_network_is_present() {
        let lo = if_addrs::Ifv4Addr {
            ip: Ipv4Addr::LOCALHOST,
            netmask: Ipv4Addr::new(255, 0, 0, 0),
            prefixlen: 8,
            broadcast: None,
        };
        assert!(on_loopback(&lo, Ipv4Addr::new(127, 0, 0, 2)));
        assert!(!on_loopback(&lo, Ipv4Addr::new(128, 0, 0, 2)));
        let host = if_addrs::Ifv4Addr {
            ip: Ipv4Addr::LOCALHOST,
            netmask: Ipv4Addr::BROADCAST,
            prefixlen: 32,
            broadcast: None,
        };
        assert!(!on_loopback(&host, Ipv4Addr::new(127, 0, 0, 2)));
        if cfg!(target_os = "linux") {
            assert!(interface_present(Ipv4Addr::new(127, 0, 0, 2)));
        }
        // A documentation address is no address of this machine.
        assert!(!interface_present(Ipv4Addr::new(192, 0, 2, 1)));
    }

    #[test]
    fn a_watch_says_each_change_once() {
        let mut watch = LinkWatch::new(Ipv4Addr::new(192, 0, 2, 1));
        assert_eq!(watch.observe(true), None);
        assert_eq!(watch.observe(false), None, "one miss says nothing");
        assert!(watch.doubting());
        assert_eq!(watch.observe(false), Some(LinkChange::Gone));
        assert!(!watch.doubting());
        assert_eq!(watch.observe(false), None);
        assert_eq!(watch.observe(true), Some(LinkChange::Back));
        assert_eq!(watch.observe(true), None);
    }

    #[test]
    fn one_missed_reading_is_forgotten_by_one_that_finds_it() {
        let mut watch = LinkWatch::new(Ipv4Addr::new(192, 0, 2, 1));
        assert_eq!(watch.observe(false), None);
        assert_eq!(watch.observe(true), None);
        assert!(watch.present() && !watch.doubting());
        // Not two in a row: still present.
        assert_eq!(watch.observe(false), None);
        assert!(watch.present());
        assert_eq!(watch.observe(false), Some(LinkChange::Gone));
    }

    #[test]
    fn the_system_is_looked_at_once_a_second_at_most() {
        // An address no machine has: missed at the first look, looked for
        // again a quarter second later and said gone then; then not
        // looked at again before a second has passed.
        let mut watch = LinkWatch::new(Ipv4Addr::new(192, 0, 2, 254));
        assert_eq!(watch.poll(0), None);
        assert!(watch.doubting());
        assert_eq!(watch.poll(CONFIRM_NS - 1), None);
        assert_eq!(watch.poll(CONFIRM_NS), Some(LinkChange::Gone));
        watch.present = true;
        assert_eq!(watch.poll(CONFIRM_NS + CHECK_NS - 1), None);
        assert_eq!(watch.poll(CONFIRM_NS + CHECK_NS), None);
        watch.check_soon();
        assert_eq!(
            watch.poll(CONFIRM_NS + CHECK_NS + 1),
            Some(LinkChange::Gone)
        );
    }

    /// A receiver joined on loopback, a sender to it, and whether a byte
    /// sent now is heard. Loopback only, a group of the test's own, a time
    /// to live of 0. `None` where loopback has no multicast.
    fn loopback_pair(group: Ipv4Addr) -> Option<(UdpSocket, UdpSocket, u16)> {
        let receiver = crate::net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, false).unwrap();
        let port = receiver.local_addr().unwrap().port();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let options = socket2::SockRef::from(&sender);
        options.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
        options.set_multicast_ttl_v4(0).unwrap();
        receiver
            .set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .unwrap();
        let pair = (receiver, sender, port);
        if heard(&pair, group, 1) {
            Some(pair)
        } else {
            eprintln!("no multicast on loopback here: skipped");
            None
        }
    }

    fn heard(pair: &(UdpSocket, UdpSocket, u16), group: Ipv4Addr, n: u8) -> bool {
        let (receiver, sender, port) = pair;
        sender.send_to(&[n], (group, *port)).unwrap();
        let mut buf = [0u8; 8];
        // Anything still queued from before is read first.
        loop {
            match receiver.recv(&mut buf) {
                Ok(_) if buf[0] == n => return true,
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
    }

    #[test]
    fn a_reading_that_misses_the_interface_once_leaves_nothing() {
        let group = Ipv4Addr::new(239, 255, 83, 202);
        let Some(pair) = loopback_pair(group) else {
            return;
        };
        let mut membership = Membership::joined(group, Ipv4Addr::LOCALHOST);
        assert_eq!(membership.observe(&pair.0, false), None);
        assert!(membership.present());
        assert!(heard(&pair, group, 2), "still joined after one miss");
        assert_eq!(membership.observe(&pair.0, true), None);
        assert!(heard(&pair, group, 3));
        assert_eq!(membership.rejoins(), 0);
    }

    #[test]
    fn a_membership_is_kept_while_away_and_joined_again_when_back() {
        let group = Ipv4Addr::new(239, 255, 83, 201);
        let Some(pair) = loopback_pair(group) else {
            return;
        };
        let mut membership = Membership::joined(group, Ipv4Addr::LOCALHOST);
        assert_eq!(membership.observe(&pair.0, false), None);
        assert_eq!(membership.observe(&pair.0, false), Some(LinkChange::Gone));
        assert!(!membership.present());
        // Not left by this: had the interface really gone, the system
        // would have left; it did not, so the stream keeps coming.
        assert!(heard(&pair, group, 2), "nothing left while away");
        // Back with the membership the system kept: left, then joined.
        assert_eq!(membership.observe(&pair.0, true), Some(LinkChange::Back));
        assert!(heard(&pair, group, 3), "joined again");
        assert_eq!(membership.rejoins(), 1);
        assert_eq!(membership.join_failure(), None);
        // Gone with the membership dropped (as the system does), then
        // back: joined again.
        membership.observe(&pair.0, false);
        membership.observe(&pair.0, false);
        pair.0
            .leave_multicast_v4(&group, &Ipv4Addr::LOCALHOST)
            .unwrap();
        assert!(!heard(&pair, group, 4), "left by the system");
        assert_eq!(membership.observe(&pair.0, true), Some(LinkChange::Back));
        assert!(heard(&pair, group, 5));
        assert_eq!(membership.rejoins(), 2);
    }

    #[test]
    fn a_membership_for_a_source_follows_it_to_another_and_rejoins_for_it() {
        let group = Ipv4Addr::new(239, 255, 83, 204);
        let ours = Ipv4Addr::LOCALHOST;
        let other = Ipv4Addr::new(127, 0, 0, 2);
        let (receiver, how) =
            crate::net::open_receiver_from(group, 0, Ipv4Addr::LOCALHOST, false, &[ours]).unwrap();
        if !how.source_specific {
            eprintln!("no source-specific join here ({:?}): skipped", how.warning);
            return;
        }
        let port = receiver.local_addr().unwrap().port();
        receiver
            .set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .unwrap();
        let send_from = |from: Ipv4Addr| {
            let sender = UdpSocket::bind((from, 0)).ok()?;
            let options = socket2::SockRef::from(&sender);
            options.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).ok()?;
            options.set_multicast_ttl_v4(0).ok()?;
            Some(sender)
        };
        let (Some(from_ours), Some(from_other)) = (send_from(ours), send_from(other)) else {
            eprintln!("no second loopback address here: skipped");
            return;
        };
        // The addresses of the packets heard after both send once.
        let heard_from = |n: u8| {
            from_ours.send_to(&[n], (group, port)).unwrap();
            from_other.send_to(&[n], (group, port)).unwrap();
            let mut buf = [0u8; 8];
            let mut from = Vec::new();
            while let Ok((_, address)) = receiver.recv_from(&mut buf) {
                from.push(address.ip());
            }
            from
        };
        if !heard_from(1).contains(&std::net::IpAddr::V4(ours)) {
            eprintln!("no multicast on loopback here: skipped");
            return;
        }
        let mut membership = Membership::joined_from(group, Ipv4Addr::LOCALHOST, &[ours], &how);
        assert!(membership.source_specific() && !membership.source_refused());
        // Followed to the other source: the old one is left, not kept.
        let how = membership.change_sources(&receiver, &[other]).unwrap();
        assert!(how.source_specific);
        let heard = heard_from(2);
        if cfg!(target_os = "linux") {
            assert_eq!(heard, [std::net::IpAddr::V4(other)]);
        }
        assert!(heard.contains(&std::net::IpAddr::V4(other)));
        // Away and back: joined again for the source, not for any.
        membership.observe(&receiver, false);
        membership.observe(&receiver, false);
        assert_eq!(membership.observe(&receiver, true), Some(LinkChange::Back));
        assert!(membership.source_specific());
        if cfg!(target_os = "linux") {
            assert_eq!(heard_from(3), [std::net::IpAddr::V4(other)]);
        }
    }

    #[test]
    fn sources_changed_while_the_interface_is_away_leave_the_old_and_join_the_new_when_back() {
        let group = Ipv4Addr::new(239, 255, 83, 205);
        let ours = Ipv4Addr::LOCALHOST;
        let other = Ipv4Addr::new(127, 0, 0, 2);
        let (receiver, how) =
            crate::net::open_receiver_from(group, 0, Ipv4Addr::LOCALHOST, false, &[ours]).unwrap();
        if !how.source_specific {
            eprintln!("no source-specific join here ({:?}): skipped", how.warning);
            return;
        }
        let port = receiver.local_addr().unwrap().port();
        receiver
            .set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .unwrap();
        let send_from = |from: Ipv4Addr| {
            let sender = UdpSocket::bind((from, 0)).ok()?;
            let options = socket2::SockRef::from(&sender);
            options.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).ok()?;
            options.set_multicast_ttl_v4(0).ok()?;
            Some(sender)
        };
        let (Some(from_ours), Some(from_other)) = (send_from(ours), send_from(other)) else {
            eprintln!("no second loopback address here: skipped");
            return;
        };
        let heard_from = |n: u8| {
            from_ours.send_to(&[n], (group, port)).unwrap();
            from_other.send_to(&[n], (group, port)).unwrap();
            let mut buf = [0u8; 8];
            let mut from = Vec::new();
            while let Ok((_, address)) = receiver.recv_from(&mut buf) {
                from.push(address.ip());
            }
            from
        };
        if !heard_from(1).contains(&std::net::IpAddr::V4(ours)) {
            eprintln!("no multicast on loopback here: skipped");
            return;
        }
        let mut membership = Membership::joined_from(group, Ipv4Addr::LOCALHOST, &[ours], &how);
        membership.observe(&receiver, false);
        assert_eq!(membership.observe(&receiver, false), Some(LinkChange::Gone));
        // Changed while away: the old membership is left now, nothing
        // is held for the new until the interface is back.
        let how = membership.change_sources(&receiver, &[other]).unwrap();
        assert!(!how.source_specific && !membership.source_specific());
        if cfg!(target_os = "linux") {
            assert!(heard_from(2).is_empty(), "the old membership was left");
        }
        assert_eq!(membership.observe(&receiver, true), Some(LinkChange::Back));
        assert!(membership.source_specific());
        let heard = heard_from(3);
        assert!(heard.contains(&std::net::IpAddr::V4(other)));
        if cfg!(target_os = "linux") {
            assert_eq!(heard, [std::net::IpAddr::V4(other)]);
        }
    }

    #[test]
    fn a_join_that_fails_says_why_and_enobufs_names_its_likely_cause() {
        let group = Ipv4Addr::new(239, 255, 83, 203);
        // 192.0.2.254 is no machine's address: the join fails.
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut membership = Membership::joined(group, Ipv4Addr::new(192, 0, 2, 254));
        membership.observe(&socket, false);
        membership.observe(&socket, false);
        assert_eq!(membership.observe(&socket, true), None);
        assert!(!membership.present(), "still gone until a join works");
        let text = membership.join_failure().expect("the failure is kept");
        assert!(
            text.starts_with("joining 239.255.83.203 again failed: "),
            "{text}"
        );
        #[cfg(unix)]
        {
            let full = join_error_text(group, io::ErrorKind::Other, Some(libc::ENOBUFS));
            assert!(full.contains("igmp_max_memberships"), "{full}");
            assert!(full.contains("unplugged"), "{full}");
            let other = join_error_text(group, io::ErrorKind::Other, Some(libc::EADDRNOTAVAIL));
            assert!(!other.contains("igmp_max_memberships"), "{other}");
        }
    }

    #[test]
    fn a_retry_is_at_once_then_after_one_two_four_seconds_up_to_thirty_for_ever() {
        const S: i64 = 1_000_000_000;
        let mut retry = Retry::new();
        assert!(!retry.waiting() && retry.due(0), "the first try at once");
        let mut now = 5 * S;
        let mut waits = Vec::new();
        for _ in 0..9 {
            retry.tried(now);
            assert!(retry.waiting());
            let mut wait = 0;
            while !retry.due(now + wait) {
                wait += S / 2;
            }
            assert!(!retry.due(now + wait - 1));
            waits.push(wait / S);
            now += wait;
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30, 30]);
        retry.reset();
        assert!(!retry.waiting() && retry.due(now));
        retry.tried(now);
        assert!(!retry.due(now + S - 1) && retry.due(now + S), "back to 1 s");
        // Scaled for a test: a hundred times as fast.
        let mut fast = Retry::new();
        fast.set_scale(100);
        fast.tried(0);
        assert!(fast.due(S / 100) && !fast.due(S / 100 - 1));
        assert_eq!(fast.scaled(CHECK_NS), CHECK_NS / 100);
    }

    #[test]
    fn an_address_is_assigned_if_a_socket_binds_to_it() {
        assert!(address_assigned(Ipv4Addr::LOCALHOST));
        assert!(address_assigned(Ipv4Addr::UNSPECIFIED));
        // No machine's address (a documentation one).
        assert!(!address_assigned(Ipv4Addr::new(192, 0, 2, 254)));
    }

    #[test]
    fn loopback_and_any_are_present_and_errors_that_say_gone_are_told_apart() {
        assert!(interface_present(Ipv4Addr::LOCALHOST));
        assert!(interface_present(Ipv4Addr::UNSPECIFIED));
        #[cfg(unix)]
        {
            assert!(is_gone(&io::Error::from_raw_os_error(libc::ENETDOWN)));
            assert!(is_gone(&io::Error::from_raw_os_error(libc::EADDRNOTAVAIL)));
            assert!(!is_gone(&io::Error::from_raw_os_error(libc::ENOBUFS)));
            assert!(!is_gone(&io::Error::from_raw_os_error(libc::EAGAIN)));
        }
        // Winsock's WSAENETDOWN, WSAEADDRNOTAVAIL, WSAENETUNREACH,
        // WSAEHOSTUNREACH; not WSAENOBUFS or WSAEWOULDBLOCK.
        #[cfg(windows)]
        {
            for gone in [10050, 10049, 10051, 10065] {
                assert!(is_gone(&io::Error::from_raw_os_error(gone)), "{gone}");
            }
            for not in [10055, 10035] {
                assert!(!is_gone(&io::Error::from_raw_os_error(not)), "{not}");
            }
        }
    }

    #[test]
    fn a_unicast_address_has_its_sources_changed_with_no_membership() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut membership = Membership::joined(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST);
        let sender = Ipv4Addr::new(127, 0, 0, 2);
        let how = membership.change_sources(&socket, &[sender]).unwrap();
        assert_eq!((how.source_specific, how.warning), (false, None));
        assert_eq!(membership.source_list(), [sender]);
        assert!(!membership.join_failed());
    }

    fn at_once(at_ns: i64) -> Option<Returned> {
        Some(Returned {
            at_ns,
            spread_ns: 0,
        })
    }

    #[test]
    fn a_return_is_told_by_the_count_or_by_down_then_up_and_read_ten_times_a_second_at_most() {
        const MS: i64 = 1_000_000;
        let at = Ipv4Addr::new(192, 0, 2, 7);
        let mut returns = Returns([const { None }; RETURNS_KEPT]);
        let up = |n| (Some(n), Some(true));
        assert_eq!(returns.look(at, 0, true, |_| up(3)), (None, false));
        // Too soon: not read.
        let not_read = |_: &mut Holder| panic!("read again");
        assert_eq!(returns.look(at, LOOK_NS - 1, true, not_read), (None, false));
        assert_eq!(returns.look(at, 500 * MS, true, |_| up(3)), (None, false));
        // Down; counted up and down again; then up: one return, at the end.
        for (t, ups, is_up) in [(1_000, 3, false), (1_500, 4, false)] {
            let read = |_: &mut Holder| (Some(ups), Some(is_up));
            assert_eq!(returns.look(at, t * MS, true, read), (None, false));
        }
        let back = at_once(2_000 * MS);
        assert_eq!(returns.look(at, 2_000 * MS, true, |_| up(4)), (back, true));
        assert_eq!(
            returns.look(at, 2_000 * MS + LOOK_NS - 1, true, not_read),
            (back, false)
        );
        // Too short to be seen down; a virtual link, which cannot say.
        let again = at_once(3_000 * MS);
        let read = |_: &mut Holder| (Some(5), None);
        assert_eq!(returns.look(at, 3_000 * MS, true, read), (again, true));
        // Another interface, whose system does not count.
        let other = Ipv4Addr::new(192, 0, 2, 8);
        for (t, is_up, want) in [
            (0, Some(true), (None, false)),
            (1_000, Some(false), (None, false)),
            (2_000, None, (None, false)),
            (3_000, Some(true), (again, true)),
            (4_000, Some(true), (again, false)),
        ] {
            assert_eq!(
                returns.look(other, t * MS, true, |_| (None, is_up)),
                want,
                "{t}"
            );
        }
    }

    /// A count that could not be read once is not forgotten: the link may have
    /// returned while it could not.
    #[test]
    fn a_reading_that_fails_hides_no_return() {
        let at = Ipv4Addr::new(192, 0, 2, 12);
        let mut returns = Returns([const { None }; RETURNS_KEPT]);
        let look = |returns: &mut Returns, second: i64, reading| {
            returns.look(at, second * CHECK_NS, true, |_| reading).1
        };
        assert!(!look(&mut returns, 0, (Some(3), Some(true))));
        assert!(!look(&mut returns, 1, (None, None)));
        assert!(!look(&mut returns, 2, (None, Some(true))));
        assert!(look(&mut returns, 3, (Some(4), Some(true))));
        assert!(!look(&mut returns, 4, (None, None)));
        assert!(!look(&mut returns, 5, (Some(4), None)));
    }

    /// Only the count is read while it stays the same, and everything until a
    /// link that was found down, or came back too soon, has been judged.
    #[test]
    fn whether_the_link_is_up_is_read_only_when_its_count_changed() {
        let at = Ipv4Addr::new(192, 0, 2, 13);
        let mut returns = Returns([const { None }; RETURNS_KEPT]);
        for (ms, ups, is_up, reads, returned) in [
            (0, Some(3), true, true, false),
            (1_000, Some(3), true, false, false),
            (2_000, Some(4), false, true, false),
            (3_000, Some(4), false, true, false),
            (4_000, Some(4), true, true, true),
            (4_300, Some(5), true, true, false),
            (5_300, Some(5), true, true, true),
            (6_300, Some(5), true, false, false),
            // Where nothing counts it is read each time.
            (7_300, None, true, true, false),
        ] {
            let mut read = false;
            let found = returns.look(at, ms * 1_000_000, true, |on| {
                on.reading(ups, || {
                    read = true;
                    Some(is_up)
                })
            });
            assert_eq!((read, found.1), (reads, returned), "{ms}");
        }
    }

    /// An interface that was renamed, or another that has the address now, is
    /// the one that is read a second later at the latest; and none if none has.
    #[test]
    fn who_holds_the_address_is_looked_for_again_each_second() {
        let mut holder = Holder::default();
        let named = |name: &str, index| Some((name.to_string(), Some(index)));
        let is = |holder: &Holder| (holder.name.clone(), holder.index);
        holder.refresh(0, || named("eth0", 2));
        assert_eq!(is(&holder), ("eth0".into(), Some(2)));
        holder.refresh(CHECK_NS - 1, || panic!("looked for too soon"));
        // Renamed; then replaced by another.
        holder.refresh(CHECK_NS, || named("lan0", 2));
        assert_eq!(is(&holder), ("lan0".into(), Some(2)));
        holder.refresh(2 * CHECK_NS, || named("eth1", 7));
        assert_eq!(is(&holder), ("eth1".into(), Some(7)));
        holder.refresh(3 * CHECK_NS, || None);
        assert_eq!(is(&holder), (String::new(), None));
        holder.refresh(4 * CHECK_NS, || named("eth1", 8));
        assert_eq!(is(&holder), ("eth1".into(), Some(8)));
    }

    /// Another interface that has the address now has a count of its own: that
    /// it differs is no return, for which a stream just begun would lose 250 ms.
    /// A rename changes nothing.
    #[test]
    fn another_interface_with_the_address_is_no_return_of_the_link() {
        let at = Ipv4Addr::new(192, 0, 2, 15);
        let mut returns = Returns([const { None }; RETURNS_KEPT]);
        for (second, name, index, ups, returned) in [
            (0, "eth0", 2, 5, false),
            (1, "beside", 9, 1, false),
            (2, "beside", 9, 2, true),
            (4, "eth0", 2, 5, false),
            (5, "lan0", 2, 5, false),
            (6, "lan0", 2, 6, true),
        ] {
            let now_ns = second * CHECK_NS;
            let found = returns.look(at, now_ns, true, |on| {
                on.refresh(now_ns, || Some((name.to_string(), Some(index))));
                on.reading(Some(ups), || Some(true))
            });
            assert_eq!(found.1, returned, "{second} s");
        }
    }

    /// How many hold groups on the interface is counted by the second: the one
    /// under way has hardly begun, or the one before had fewer. The more of the
    /// two sets the spread.
    #[test]
    fn the_spread_goes_by_the_fuller_of_two_seconds() {
        const S: i64 = 1_000_000_000;
        let at = Ipv4Addr::new(192, 0, 2, 14);
        // Memberships in each second, and when the link returns.
        for (many, back_ns, in_this_second) in [
            ([100, 100, 100], 2 * S, false),
            ([10, 10, 100], 2 * S + S * 3 / 4, true),
        ] {
            let mut returns = Returns([const { None }; RETURNS_KEPT]);
            let (mut found, mut counted) = (None, 0);
            'all: for (second, many) in many.into_iter().enumerate() {
                counted = 0;
                for n in 0..many {
                    let now = second as i64 * S + n * (S / many);
                    let ups = 1 + u64::from(now >= back_ns);
                    counted += 1;
                    found = returns.look(at, now, true, |_| (Some(ups), Some(true))).0;
                    if found.is_some() {
                        break 'all;
                    }
                }
            }
            let members = if in_this_second { counted } else { 100 };
            assert_eq!(counted > 32, in_this_second, "{counted}");
            let spread_ns = found.expect("it returned").spread_ns;
            assert_eq!(spread_ns, members * SPREAD_EACH_NS);
        }
    }

    /// Only so many interfaces are watched; one no longer asked about makes
    /// room.
    #[test]
    fn the_place_of_an_interface_no_longer_used_is_free_again() {
        const S: i64 = 1_000_000_000;
        let interface = |n| Ipv4Addr::new(198, 51, 100, n);
        let mut returns = Returns([const { None }; RETURNS_KEPT]);
        let kept = RETURNS_KEPT as u8;
        let up = |n| (Some(n), Some(true));
        for n in 0..=kept {
            returns.look(interface(n), 0, true, |_| up(1));
        }
        assert_eq!(
            returns.look(interface(kept), S, true, |_| up(2)),
            (None, false)
        );
        // The first few are asked about all along, the others are gone.
        for second in 1..=11 {
            for n in 0..4 {
                returns.look(interface(n), second * S, true, |_| up(1));
            }
        }
        returns.look(interface(kept), 11 * S, true, |_| up(2));
        let found = returns.look(interface(kept), 12 * S, true, |_| up(3));
        assert_eq!(found, (at_once(12 * S), true));
        assert_eq!(
            returns.look(interface(0), 12 * S, true, |_| up(2)),
            (at_once(12 * S), true)
        );
    }

    /// Few memberships act at once; hundreds are spread over up to two
    /// seconds, and all of one group at one moment.
    #[test]
    fn hundreds_of_groups_take_turns() {
        const S: i64 = 1_000_000_000;
        let at = Ipv4Addr::new(192, 0, 2, 9);
        for (memberships, spread_ns) in [(1, 0), (32, 0), (100, 800_000_000), (900, 2 * S)] {
            let mut returns = Returns([const { None }; RETURNS_KEPT]);
            let mut found = None;
            for second in 0..4 {
                for n in 0..memberships {
                    let ups = 1 + u64::from(second == 3);
                    let now = second * S + n * (S / memberships);
                    let look = returns.look(at, now, true, |_| (Some(ups), Some(true)));
                    found = found.or(look.0);
                }
            }
            let found = found.expect("it returned");
            assert_eq!(found.spread_ns, spread_ns, "{memberships}");
            let mut tenths = [0; 20];
            for n in 0..=255u8 {
                let turn = found.turn_ns(Ipv4Addr::new(239, 69, 3, n)) - found.at_ns;
                assert!((0..=spread_ns).contains(&turn));
                if spread_ns > 0 {
                    tenths[(turn * 20 / spread_ns).min(19) as usize] += 1;
                }
            }
            assert!(
                tenths
                    .iter()
                    .all(|n| spread_ns == 0 || (4..=30).contains(n)),
                "{tenths:?}"
            );
        }
    }

    #[test]
    fn a_silent_group_is_joined_again_seven_times_and_a_heard_one_never() {
        const S: i64 = 1_000_000_000;
        let group = Ipv4Addr::new(239, 1, 2, 3);
        // When it leaves, in tenths of a second, the link back at 10 s.
        let leaves = |seldom: bool, heard: &dyn Fn(i64) -> bool| {
            let mut renewal = Renewal {
                seldom,
                ..Renewal::NEW
            };
            let mut at = Vec::new();
            for tenth in 0..1_000 {
                let now = tenth * S / 10;
                if heard(tenth) {
                    renewal.heard_ns = Some(now);
                }
                let returned = at_once(10 * S).filter(|_| tenth >= 100);
                if renewal.leaves(group, returned, now) {
                    at.push(tenth);
                }
            }
            at
        };
        assert_eq!(
            leaves(false, &|t| t < 80),
            [100, 110, 120, 160, 240, 400, 460]
        );
        assert_eq!(
            leaves(false, &|t| !(80..=130).contains(&t)),
            [100, 110, 120]
        );
        assert_eq!(leaves(false, &|_| true), []);
        // Heard at first, by a switch that floods until it is asked: no try
        // is lost by that.
        assert_eq!(
            leaves(false, &|t| t < 105),
            [106, 110, 120, 160, 240, 400, 460]
        );
        assert_eq!(leaves(false, &|t| t < 150), [151, 160, 240, 400, 460]);
        // Silent only when the half minute is over: for its own reasons.
        assert_eq!(leaves(false, &|t| t < 480), []);
        // A packet every 5 s: enough, once one came after the return.
        assert_eq!(leaves(true, &|t| t % 50 == 30), [100, 110, 120]);
        assert_eq!(
            leaves(false, &|t| t % 50 == 30),
            [100, 110, 120, 160, 240, 400, 460]
        );
        assert_eq!(leaves(true, &|_| true), [100]);
        // Never said: once.
        assert_eq!(leaves(false, &|_| false), [100]);
    }

    /// A listener that joins the group after the link returned, beside a
    /// stream that is silent, leaves with it: while it stayed, the system
    /// would have nothing to report.
    #[test]
    fn a_group_joined_after_the_return_is_left_with_the_others() {
        const S: i64 = 1_000_000_000;
        let group = Ipv4Addr::new(239, 1, 2, 3);
        // When it leaves, in hundredths of a second after the return.
        let leaves = |joined: i64, heard_from: i64| {
            let mut renewal = Renewal {
                heard_ns: Some(i64::MIN),
                ..Renewal::NEW
            };
            let mut at = Vec::new();
            for now in joined..6_000 {
                if now >= heard_from {
                    renewal.heard_ns = Some(now * S / 100);
                }
                if renewal.leaves(group, at_once(0), now * S / 100) {
                    at.push(now);
                }
            }
            at
        };
        const NEVER: i64 = 10_000;
        // Its own first look finds the return, or finds it just found.
        assert_eq!(leaves(0, NEVER), [0, 100, 200, 600, 1_400, 3_000, 3_600]);
        assert_eq!(leaves(24, NEVER), [24, 100, 200, 600, 1_400, 3_000, 3_600]);
        // The others are back already.
        assert_eq!(leaves(25, NEVER), [100, 200, 600, 1_400, 3_000, 3_600]);
        assert_eq!(leaves(700, NEVER), [1_400, 3_000, 3_600]);
        // Heard: nothing to do. Long after: a return like any before it.
        assert_eq!(leaves(25, 26), []);
        assert_eq!(leaves(3_800, NEVER), []);
    }

    /// A link that comes and goes between any two looks counts once a second,
    /// and once more when it stays: looked at as often as this system's is,
    /// and as often as on Windows.
    #[test]
    fn a_link_that_flaps_returns_once_a_second() {
        const MS: i64 = 1_000_000;
        let at = Ipv4Addr::new(192, 0, 2, 11);
        for each in [LOOK_NS / MS, 250] {
            let mut returns = Returns([const { None }; RETURNS_KEPT]);
            let mut found = Vec::new();
            for ms in (0..8_000).step_by(each as usize) {
                let ups = 1 + ms.min(3_500) / each;
                let read = |_: &mut Holder| (Some(ups as u64), Some(true));
                if returns.look(at, ms * MS, true, read).1 {
                    found.push(ms);
                }
            }
            let wanted = [0, 1_000, 2_000, 3_000, 4_000].map(|ms| ms + each);
            assert_eq!(found, wanted, "a look each {each} ms");
        }
        let mut returns = Returns([const { None }; RETURNS_KEPT]);
        let read = |_: &mut Holder| (Some(36), Some(true));
        assert!(!returns.look(at, 8_000 * MS, true, read).1);
        // Down when the second is over: when it is up again.
        for (ms, ups, up, returned) in [
            (10_000, 40, true, true),
            (10_250, 41, true, false),
            (11_000, 41, false, false),
            (11_500, 41, false, false),
            (12_000, 42, true, true),
            (14_000, 42, true, false),
        ] {
            let read = |_: &mut Holder| (Some(ups), Some(up));
            assert_eq!(returns.look(at, ms * MS, true, read).1, returned, "{ms}");
        }
    }

    #[test]
    fn a_membership_whose_link_returned_leaves_and_joins_its_group() {
        const MS: i64 = 1_000_000;
        let group = Ipv4Addr::new(239, 255, 83, 209);
        let Some(pair) = loopback_pair(group) else {
            return;
        };
        let mut membership = Membership::joined(group, Ipv4Addr::LOCALHOST);
        let mut at = |now_ms: i64, ups: u64| {
            // Another test's look may hold the table for a moment.
            let before = membership.renewal;
            for _ in 0..1_000 {
                membership.renew(&pair.0, now_ms * MS, |_, _, _| (Some(ups), Some(true)));
                if membership.renewal != before || now_ms % 1_000 != 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            membership
        };
        // Far ahead of what the other tests' looks at loopback use. What they
        // read of it may differ from what is given here, a return: long over
        // when this one is joined.
        let from = 1_000_000_000_000;
        let mut returns = RETURNS.lock().unwrap();
        let long_before = (from - 100_000) * MS;
        returns.look(Ipv4Addr::LOCALHOST, long_before, true, |_| {
            (Some(1), Some(true))
        });
        drop(returns);
        at(from, 1);
        at(from + 1_000, 1);
        assert!(heard(&pair, group, 1));
        let left = at(from + 2_000, 2);
        assert!(left.renewal.left_ns.is_some());
        assert!(!heard(&pair, group, 2), "left");
        at(from + 2_249, 2);
        assert!(!heard(&pair, group, 3), "not joined yet");
        let joined = at(from + 2_250, 2);
        assert!(heard(&pair, group, 4), "joined again");
        assert_eq!((joined.rejoins(), joined.present()), (1, true));
    }
}
