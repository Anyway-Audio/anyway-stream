// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Sockets and the two system clocks.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::ordinary_clock::HostLeap;
use crate::phc_tools::nmea::day_may_leap;

/// DSCP for media packets (AF41), as AES67 recommends.
pub const DSCP_MEDIA: u8 = 34;
/// DSCP for PTP event packets (EF), as AES67 recommends.
pub const DSCP_CLOCK: u8 = 46;

/// TAI is ahead of UTC by this many seconds (unchanged since 2017): the
/// value used when no source on this machine says ([`tai_offset`]), and
/// then never announced as valid.
pub const TAI_OFFSET_S: i64 = 37;

/// TAI − UTC as this machine knows it, and whether a source said it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaiOffset {
    /// The offset, seconds.
    pub seconds: i16,
    /// Whether a source on this machine gave it: the kernel's TAI offset
    /// (Linux, when a time service has set it), or the leap second list
    /// (`leap-seconds.list`, while it has not expired). When false the
    /// offset is [`TAI_OFFSET_S`], and a clock serving does not announce
    /// it as valid (IEEE 1588-2019 8.2.4.3).
    pub known: bool,
}

/// Where the leap second list is looked for.
const LEAP_SECONDS_LISTS: &[&str] = &[
    "/usr/share/zoneinfo/leap-seconds.list",
    "/etc/leap-seconds.list",
    "/usr/share/zoneinfo/right/leap-seconds.list",
];

/// TAI − UTC from this machine's sources (see [`TaiOffset`]), read again
/// at most once a minute.
pub fn tai_offset() -> TaiOffset {
    tai_offset_cached(false)
}

/// [`tai_offset`], read now if `fresh`.
fn tai_offset_cached(fresh: bool) -> TaiOffset {
    static CACHE: std::sync::Mutex<TaiCache> = std::sync::Mutex::new(TaiCache(None));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.get(local_now_ns(), fresh, read_tai_offset)
}

/// The offset last read, and when (local time).
struct TaiCache(Option<(i64, TaiOffset)>);

impl TaiCache {
    /// The offset kept, if it was read in the last minute and `fresh` is
    /// not asked; else `read` again. Not kept while its sources differ, as
    /// they may for a moment at a leap second.
    fn get(&mut self, now: i64, fresh: bool, read: impl FnOnce() -> TaiOffset) -> TaiOffset {
        if let Some((at, offset)) = self.0.filter(|_| !fresh) {
            if now.saturating_sub(at) < 60_000_000_000 {
                return offset;
            }
        }
        let offset = read();
        self.0 = offset.known.then_some((now, offset));
        offset
    }
}

fn read_tai_offset() -> TaiOffset {
    let utc_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let listed = LEAP_SECONDS_LISTS.iter().find_map(|path| {
        let text = std::fs::read_to_string(path).ok()?;
        leap_seconds_offset(&text, utc_s)
    });
    settled_tai_offset(kernel_tai_offset(), listed)
}

/// The offset from the kernel's and the list's: known when one of them has
/// it and the other does not say another. The list's where they differ.
fn settled_tai_offset(kernel: Option<i16>, listed: Option<i16>) -> TaiOffset {
    TaiOffset {
        seconds: listed.or(kernel).unwrap_or(TAI_OFFSET_S as i16),
        known: match (kernel, listed) {
            (Some(kernel), Some(listed)) => kernel == listed,
            (None, None) => false,
            _ => true,
        },
    }
}

/// The kernel's TAI offset, when a time service has set it (Linux: the
/// `tai` field of `ntp_adjtime`, 0 when unset). Read-only.
fn kernel_tai_offset() -> Option<i16> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: an all-zero timex asks for no change (modes 0); the
        // call only fills it in.
        let mut timex: libc::timex = unsafe { std::mem::zeroed() };
        let state = unsafe { libc::ntp_adjtime(&mut timex) };
        (state >= 0 && (10..=100).contains(&timex.tai)).then_some(timex.tai as i16)
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        None
    }
}

/// What this machine knows of UTC now, as [`HostUtc::look`] settles it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KnownUtc {
    /// TAI − UTC, seconds, when a source vouches for it.
    pub offset: Option<i16>,
    /// The leap second at the end of the UTC day now running.
    pub leap: Option<HostLeap>,
}

/// Weighs what the machine's sources say of leap seconds: the kernel, which
/// repeats what an NTP server told the time service, and the leap second
/// list. The kernel is not believed on a day that no leap second is on
/// ([`day_may_leap`]), nor against a list that has not expired. Where they
/// conflict no leap second is known, nor the offset, until the kernel has
/// the offset from before again, or the list bears the new one out: a
/// kernel wrongly told makes its leap second all the same.
#[derive(Debug, Default)]
pub(crate) struct HostUtc {
    /// The offset from before a conflict, while it lasts.
    before: Option<i16>,
}

impl HostUtc {
    /// Reads the sources. Call it every second or so. Read-only.
    pub(crate) fn read(&mut self) -> KnownUtc {
        let utc_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as i64);
        let utc_s = (utc_ns / 1_000_000_000) as u64;
        self.look(
            kernel_leap_today(),
            listed_leap(utc_s),
            tai_offset_cached,
            utc_ns,
        )
    }

    /// `kernel`: the leap second the kernel is to make today. `listed`: the
    /// next one of a list that has not expired; the outer `None` without
    /// such a list. `tai` gives the offset, read at that moment when it is
    /// asked with `true`: in a conflict one from a minute ago would pass for
    /// the kernel's having gone back to it.
    fn look(
        &mut self,
        kernel: Option<i16>,
        listed: Option<Option<LeapAhead>>,
        tai: impl FnOnce(bool) -> TaiOffset,
        utc_ns: i64,
    ) -> KnownUtc {
        const DAY_S: i64 = 86_400;
        let utc_s = utc_ns.div_euclid(1_000_000_000);
        let today = listed.map(|next| next.and_then(|leap| leap.today(utc_s as u64)));
        let conflict = match (kernel, today) {
            (None, _) => false,
            (Some(_), _) if !day_may_leap(utc_s) => true,
            (Some(by), Some(listed)) => listed != Some(by),
            (Some(_), None) => false,
        };
        let tai = tai(conflict || self.before.is_some());
        if conflict {
            self.before.get_or_insert(tai.seconds);
        } else if self
            .before
            .is_some_and(|before| tai.seconds == before || (listed.is_some() && tai.known))
        {
            self.before = None;
        }
        if self.before.is_some() {
            return KnownUtc {
                offset: None,
                leap: None,
            };
        }
        let midnight_ns = (utc_s.div_euclid(DAY_S) + 1) * DAY_S * 1_000_000_000;
        KnownUtc {
            offset: tai.known.then_some(tai.seconds),
            leap: kernel.or(today.flatten()).map(|by| HostLeap {
                by,
                in_ns: midnight_ns - utc_ns,
            }),
        }
    }
}

/// The next leap second of this machine's leap second list, read again once
/// a minute; the outer `None` without one that has not expired.
fn listed_leap(utc_s: u64) -> Option<Option<LeapAhead>> {
    use std::sync::Mutex;
    type Listed = Option<Option<LeapAhead>>;
    static CACHE: Mutex<Option<(i64, Listed)>> = Mutex::new(None);
    let now = local_now_ns();
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, listed)) = *cache {
        if now.saturating_sub(at) < 60_000_000_000 {
            return listed;
        }
    }
    let listed = LEAP_SECONDS_LISTS
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .find(|text| leap_seconds_offset(text, utc_s).is_some())
        .map(|text| next_leap(&text, utc_s));
    *cache = Some((now, listed));
    listed
}

/// The leap second the kernel is to make at the end of the day, when a time
/// service that keeps it has told it so.
fn kernel_leap_today() -> Option<i16> {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    {
        // SAFETY: an all-zero timex asks for no change (modes 0); the
        // call only fills it in.
        let mut timex: libc::timex = unsafe { std::mem::zeroed() };
        // The state, not the status bits: those stay set after the leap
        // second until the time service clears them.
        match unsafe { libc::ntp_adjtime(&mut timex) } {
            libc::TIME_INS => Some(1),
            libc::TIME_DEL => Some(-1),
            _ => None,
        }
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")))]
    {
        None
    }
}

/// The next change of TAI − UTC a leap second list gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeapAhead {
    /// Unix time from which the offset is another.
    at_s: u64,
    by: i16,
}

impl LeapAhead {
    /// By how much, if it is at the end of the UTC day `utc_s` is in.
    fn today(self, utc_s: u64) -> Option<i16> {
        (utc_s < self.at_s && self.at_s - utc_s <= 86_400).then_some(self.by)
    }
}

/// The first change after Unix time `utc_s` in the text of a
/// `leap-seconds.list` ([`leap_seconds_offset`]) that has not expired.
fn next_leap(text: &str, utc_s: u64) -> Option<LeapAhead> {
    let before = leap_seconds_offset(text, utc_s)?;
    let now = utc_s.checked_add(NTP_TO_UNIX_S)?;
    let (at, offset) = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let at = words.next()?.parse::<u64>().ok()?;
            Some((at, words.next()?.parse::<i16>().ok()?))
        })
        .filter(|&(at, _)| at > now)
        .min()?;
    Some(LeapAhead {
        at_s: at - NTP_TO_UNIX_S,
        by: offset.checked_sub(before)?,
    })
}

/// Seconds from the NTP epoch (1900) to the Unix one (1970).
const NTP_TO_UNIX_S: u64 = 2_208_988_800;

/// TAI − UTC at Unix time `utc_s` from the text of a `leap-seconds.list`
/// (IERS and NIST's format: lines of NTP seconds and the offset from
/// then on, `#` comments, and `#@` with the NTP time the list expires).
/// `None` when the list has expired or gives no entry at or before then.
pub(crate) fn leap_seconds_offset(text: &str, utc_s: u64) -> Option<i16> {
    let now = utc_s.checked_add(NTP_TO_UNIX_S)?;
    let mut expires = None;
    let mut offset = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#@") {
            expires = rest.trim().parse::<u64>().ok();
            continue;
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let mut words = line.split_whitespace();
        let (Some(at), Some(value)) = (words.next(), words.next()) else {
            continue;
        };
        let (Ok(at), Ok(value)) = (at.parse::<u64>(), value.parse::<i16>()) else {
            continue;
        };
        if at <= now {
            offset = Some(value);
        }
    }
    if expires? <= now {
        return None;
    }
    offset
}

/// This machine's monotonic clock, in nanoseconds. Only differences mean
/// anything. On macOS and iOS it is the uptime clock, the one the kernel stamps
/// received packets with, so those stamps can be used as they are.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn local_now_ns() -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes one timespec; this clock always exists on macOS.
    unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut time) };
    time.tv_sec * 1_000_000_000 + time.tv_nsec
}

/// The clock [`local_now_ns`] reads on Linux and Android (the same
/// kernel, the same clocks): `CLOCK_MONOTONIC_RAW`.
///
/// clock_gettime(2): it is "not subject to NTP adjustments or the
/// incremental adjustments performed by adjtime(3)", and, like
/// `CLOCK_MONOTONIC`, it does not count time the system is suspended.
/// `CLOCK_MONOTONIC` is slewed with the wall clock: chrony removes a wrong
/// time at up to 83,333 ppm by default (8 % of the time it takes), so a
/// PTP model fitted on it moves by that much while a correction runs, as
/// after a wake, when the wall clock is often a second or more off. A
/// model on this clock does not move: only the crystal's own drift is
/// left, which the fit follows.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub const LOCAL_CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW;

/// This machine's monotonic clock, in nanoseconds. Only differences mean
/// anything. On Linux and Android it is [`LOCAL_CLOCK`], `CLOCK_MONOTONIC_RAW` as the
/// system reads it, with no offset: it stops while the machine sleeps
/// (see [`crate::sleep`]) and is neither stepped nor slewed by an NTP
/// daemon. Another program, or a sound card's driver, on
/// `CLOCK_MONOTONIC` (a PipeWire driver's `spa_io_clock.nsec`) must bring
/// its times over: the two differ by an offset that a slew changes. The
/// kernel's receive stamps (`SO_TIMESTAMPNS`) are on the wall clock and
/// are brought to it by their age (see [`wall_stamp_to_local`]).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn local_now_ns() -> i64 {
    read_clock(LOCAL_CLOCK)
}

/// One reading of a clock of `clock_gettime`, in nanoseconds.
#[cfg(any(target_os = "linux", target_os = "android"))]
// The fields are 32 bits wide on some targets (32-bit Linux).
#[allow(clippy::unnecessary_cast)]
fn read_clock(clock: libc::clockid_t) -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes one timespec; the clocks read here (MONOTONIC_RAW,
    // REALTIME) exist on every supported Linux (2.6.28 on).
    unsafe { libc::clock_gettime(clock, &mut time) };
    (time.tv_sec as i64) * 1_000_000_000 + time.tv_nsec as i64
}

/// The local clock and the wall clock read together, as a datagram is
/// read: the wall clock between two readings of the local one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockReading {
    /// The local clock, before the wall clock was read.
    pub local_before_ns: i64,
    /// The wall clock (`CLOCK_REALTIME`), in nanoseconds since 1970.
    pub wall_ns: i64,
    /// The local clock, after the wall clock was read.
    pub local_after_ns: i64,
}

impl ClockReading {
    /// The local time the wall clock was read at: the bracket's middle.
    pub fn local_ns(&self) -> i64 {
        self.local_before_ns + (self.local_after_ns - self.local_before_ns) / 2
    }
}

/// A bracket of the local clock around the wall clock's reading at most
/// this wide is taken at once: its middle is then within 10 µs of the
/// wall clock's reading.
pub const TIGHT_READING_NS: i64 = 20_000;

/// Takes `read` up to three times, until a bracket is no wider than
/// [`TIGHT_READING_NS`] (a thread preempted between the reads makes it
/// wide), and gives the narrowest. No allocation.
pub fn narrowest_reading(mut read: impl FnMut() -> ClockReading) -> ClockReading {
    let width = |r: &ClockReading| r.local_after_ns.saturating_sub(r.local_before_ns);
    let mut best = read();
    for _ in 1..3 {
        if width(&best) <= TIGHT_READING_NS {
            break;
        }
        let next = read();
        if width(&next) < width(&best) {
            best = next;
        }
    }
    best
}

/// Reads the local clock, the wall clock and the local clock again, the
/// narrowest of up to three tries (see [`narrowest_reading`]).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn read_clocks() -> ClockReading {
    narrowest_reading(|| {
        let local_before_ns = local_now_ns();
        let wall_ns = read_clock(libc::CLOCK_REALTIME);
        let local_after_ns = local_now_ns();
        ClockReading {
            local_before_ns,
            wall_ns,
            local_after_ns,
        }
    })
}

/// A receive stamp older than this on the wall clock, or from its future,
/// is not believed: the wall clock was stepped between the stamp and its
/// reading, or the stamp is not an arrival time.
pub const MAX_STAMP_AGE_NS: i64 = 1_000_000_000;

/// Brings a kernel receive stamp on the wall clock (`stamp_wall_ns`) to
/// the local clock: the stamp's age on the wall clock, taken off the local
/// time at which the wall clock was read (`reading`). `None` when that age
/// is negative or [`MAX_STAMP_AGE_NS`] or more (see there).
///
/// The error is the change of (wall clock less local clock) over the
/// stamp's age: what an NTP daemon slewed or stepped the wall clock by in
/// that time. Under a slew at chrony's limit (83,333 ppm) it is 8 % of the
/// age, 8 µs for a datagram read 100 µs after it arrived; with no
/// correction running, parts per million of it. A step inside the age
/// either puts the age out of bounds (`None`; the read time is used) or
/// misplaces that one arrival by the step.
pub fn wall_stamp_to_local(stamp_wall_ns: i64, reading: &ClockReading) -> Option<i64> {
    let age = reading.wall_ns.checked_sub(stamp_wall_ns)?;
    (0..MAX_STAMP_AGE_NS)
        .contains(&age)
        .then(|| reading.local_ns() - age)
}

/// This machine's monotonic clock, in nanoseconds since first use: on
/// systems other than Linux, Android, macOS, iOS and Windows
/// (`std::time::Instant`).
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    windows
)))]
pub fn local_now_ns() -> i64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as i64
}

// Windows: unbiased interrupt time, which stops while the machine sleeps.
#[cfg(windows)]
pub use crate::windows::clock::local_now_ns;

/// The system clock expressed on the PTP timescale. Only as good as the
/// system clock; for use when no PTP master is present.
pub fn system_tai_ns() -> i64 {
    let utc = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    utc.as_nanos() as i64 + i64::from(tai_offset().seconds) * 1_000_000_000
}

/// A processor sleep state that takes longer than this to leave makes a
/// timed wake late enough to matter, in microseconds.
const SLOW_WAKE_US: u64 = 100;
/// A wait is never cut into pieces shorter than this, in nanoseconds.
const SHORTEST_NAP_NS: i64 = 100_000;

/// Sleeps until the local clock reads `deadline_ns`.
///
/// A long enough sleep lets an idle processor drop into a state that is
/// slow to leave, and the wake is late by that much: a third of a
/// millisecond and more on a laptop, at each packet. So the wait is taken
/// in naps, each too short for such a state to be worth entering.
pub fn sleep_until(deadline_ns: i64) {
    use std::sync::OnceLock;
    static LONGEST_NAP: OnceLock<Option<i64>> = OnceLock::new();
    let longest = *LONGEST_NAP.get_or_init(|| longest_nap_ns(sleep_states()));
    sleep_in_naps(deadline_ns, longest, SHORTEN_NAPS, local_now_ns, |ns| {
        // Windows: one high-resolution waitable timer per thread.
        #[cfg(windows)]
        crate::windows::timer::sleep_ns(ns as u64);
        #[cfg(not(windows))]
        std::thread::sleep(Duration::from_nanos(ns as u64))
    });
}

/// The longest sleep that keeps a processor out of its slow sleep states,
/// in nanoseconds; `None` when it has none. Each state is given as the
/// microseconds it takes to leave, and the microseconds of idleness the
/// system wants ahead of it before entering.
fn longest_nap_ns(states: impl IntoIterator<Item = (u64, u64)>) -> Option<i64> {
    states
        .into_iter()
        .filter(|&(leave_us, _)| leave_us > SLOW_WAKE_US)
        .map(|(_, worth_us)| worth_us)
        .min()
        // Well inside it: a nap overruns a little, and the system rounds.
        .map(|worth_us| (worth_us as i64 * 700).max(SHORTEST_NAP_NS))
}

/// The processor's sleep states, as [`longest_nap_ns`] takes them. Read
/// from the first processor; the others are taken to be the same.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn sleep_states() -> Vec<(u64, u64)> {
    let read = |state: usize, file: &str| -> Option<u64> {
        let path = format!("/sys/devices/system/cpu/cpu0/cpuidle/state{state}/{file}");
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    };
    (0..)
        .map_while(|state| Some((read(state, "latency")?, read(state, "residency")?)))
        .collect()
}

/// Elsewhere the system is not asked; real-time threads are woken on time
/// on macOS.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn sleep_states() -> Vec<(u64, u64)> {
    Vec::new()
}

/// Sleeps until `now` reads `deadline_ns`, no more than `longest_ns` at
/// a time.
///
/// With `shorten`, a wait of more than [`SHORTEN_ABOVE_NS`] sleeps only
/// seven eighths of what is left, and looks again: the system times a nap
/// on a clock an NTP daemon slews (`CLOCK_MONOTONIC` on Linux), up to 8 %
/// slower than `now`, so a nap of all that is left could overrun by 9 %
/// of it. The last nap is then at most [`SHORTEN_ABOVE_NS`], late by 9 %
/// of that (4.5 µs) at worst. It adds a few naps a wait, no spinning.
pub(crate) fn sleep_in_naps(
    deadline_ns: i64,
    longest_ns: Option<i64>,
    shorten: bool,
    now: impl Fn() -> i64,
    mut sleep: impl FnMut(i64),
) {
    loop {
        let left = deadline_ns - now();
        if left <= 0 {
            return;
        }
        let nap = if shorten && left > SHORTEN_ABOVE_NS {
            left - left / 8
        } else {
            left
        };
        sleep(longest_ns.map_or(nap, |longest| nap.min(longest)));
    }
}

/// Whether naps are shortened (see [`sleep_in_naps`]): on Linux, where
/// the local clock is not the one the system times a sleep by.
const SHORTEN_NAPS: bool = cfg!(any(target_os = "linux", target_os = "android"));
/// A wait no longer than this is slept whole: 50 µs.
pub(crate) const SHORTEN_ABOVE_NS: i64 = 50_000;

/// The IPv4 interfaces that are up, without loopback: (name, address).
///
/// Interfaces with an address they were given come first. After them come
/// those that picked their own (link-local addresses), which is what every device
/// does on an audio network with no DHCP server, or on a cable run
/// straight from a computer to a device.
pub fn interfaces() -> Vec<(String, Ipv4Addr)> {
    let all = if_addrs::get_if_addrs().unwrap_or_default();
    in_order(
        all.iter()
            .filter(|i| !i.is_loopback())
            .filter_map(|i| match i.ip() {
                std::net::IpAddr::V4(address) => Some((i.name.clone(), address)),
                std::net::IpAddr::V6(_) => None,
            }),
    )
}

fn in_order(found: impl Iterator<Item = (String, Ipv4Addr)>) -> Vec<(String, Ipv4Addr)> {
    let mut found: Vec<_> = found.collect();
    // Stable, so each group keeps the system's order.
    found.sort_by_key(|(_, address)| address.is_link_local());
    found
}

/// A hardware address as macOS writes it: six bytes of two hex digits
/// each, colons between (`02:00:5e:12:34:56`). `None` for anything else.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_hardware_text(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = text.split(':');
    for byte in &mut mac {
        let part = parts.next()?;
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// Six bytes for a clock identity on interface `interface` of the
/// machine whose hardware UUID is `machine`, where the card's own address
/// is not to be shown: the first six bytes of SHA-256 over a fixed label,
/// the UUID and the interface's name, marked locally administered and
/// not a group address, so they cannot pass for a vendor's. The same on
/// every run and after a restart, different on each Mac and each
/// interface, and nothing someone on the network knows goes into it: the
/// card's address is no part of it and cannot be had from it.
#[cfg(target_os = "macos")]
fn address_made_for(machine: &[u8; 16], interface: &str) -> [u8; 6] {
    extern "C" {
        // CommonCrypto, in the system library.
        fn CC_SHA256(data: *const std::ffi::c_void, len: u32, md: *mut u8) -> *mut u8;
    }
    // The label keeps its pre-rename text: changing it would change every
    // Mac's PTP clock identity once, for a name nobody sees.
    let mut input = b"paradiso clock identity 1\0".to_vec();
    input.extend_from_slice(machine);
    input.extend_from_slice(interface.as_bytes());
    let mut digest = [0u8; 32];
    // SAFETY: `input` is readable for the length given (an interface
    // name and 42 bytes: far below u32::MAX), and `digest` holds the 32
    // bytes SHA-256 writes.
    unsafe {
        CC_SHA256(
            input.as_ptr().cast(),
            input.len() as u32,
            digest.as_mut_ptr(),
        );
    }
    let mut made = [0u8; 6];
    made.copy_from_slice(&digest[..6]);
    made[0] = (made[0] | 0x02) & !0x01;
    made
}

/// This Mac's hardware UUID (`gethostuuid`: the `IOPlatformUUID` of the
/// I/O Registry's `IOPlatformExpertDevice`, the Hardware UUID that
/// System Information shows); `None` if the system does not give it.
#[cfg(target_os = "macos")]
pub(crate) fn machine_uuid() -> Option<[u8; 16]> {
    let mut id = [0u8; 16];
    let wait = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // SAFETY: `id` is the 16 bytes of a uuid_t, and `wait` a live timespec.
    let read = unsafe { libc::gethostuuid(id.as_mut_ptr(), &wait) } == 0;
    (read && id != [0; 16]).then_some(id)
}

/// The six bytes a PTP clock identity is made from for the interface
/// that has `address`, the same on every run; `None` when the system
/// gives nothing lasting to make them from.
///
/// On macOS: the card's hardware address ([`hardware_address`]) only on
/// a link that reads [`LinkKind::Wired`]. On every other link (Wi-Fi, and
/// any link whose kind could not be read) it is made from the machine's
/// hardware UUID and the interface's name (`address_made_for` in the
/// source) and holds nothing of the card's address: macOS shows each
/// Wi-Fi network a private address, and an identity an observer could
/// trace to the card would undo that.
///
/// Elsewhere: the card's hardware address.
pub(crate) fn clock_card_address(address: Ipv4Addr) -> Option<[u8; 6]> {
    #[cfg(target_os = "macos")]
    {
        mac_clock_address(
            link_kind(address),
            || hardware_address(address),
            || {
                let (name, _) = interfaces()
                    .into_iter()
                    .find(|(_, held)| *held == address)?;
                Some(address_made_for(&machine_uuid()?, &name))
            },
        )
    }
    #[cfg(not(target_os = "macos"))]
    hardware_address(address)
}

/// The rule of [`clock_card_address`] on macOS, with nothing read from
/// the system: on a link of kind `link`, which of the card's hardware
/// address (`card`) and the address made for the interface (`made`) a
/// clock identity is made from. The card's own only on
/// [`LinkKind::Wired`], and there nothing else: a wired link whose
/// address the system does not give has no lasting identity, and does not
/// take the made one. On every other kind the made one, and the card's is
/// not so much as read.
///
/// Built on every system's tests, though only macOS uses it, so that each
/// system's CI holds the rule.
#[cfg(any(target_os = "macos", test))]
fn mac_clock_address(
    link: LinkKind,
    card: impl FnOnce() -> Option<[u8; 6]>,
    made: impl FnOnce() -> Option<[u8; 6]>,
) -> Option<[u8; 6]> {
    match link {
        LinkKind::Wired => card(),
        LinkKind::Wireless | LinkKind::Absent | LinkKind::Unknown => made(),
    }
}

/// The name of the interface that has `address`, and the largest IP
/// datagram it takes whole (its MTU), bytes; `None` when the system does
/// not say. Reads only.
pub(crate) fn interface_mtu(address: Ipv4Addr) -> Option<(String, u32)> {
    #[cfg(windows)]
    return crate::windows::link::mtu(address);
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    {
        // `struct ifreq` of <net/if.h>, with the int member of its union.
        #[repr(C)]
        struct IfReqMtu {
            name: [libc::c_char; libc::IFNAMSIZ],
            mtu: libc::c_int,
            rest: [u8; 20],
        }
        #[cfg(not(target_os = "macos"))]
        const SIOCGIFMTU: u32 = 0x8921;
        // _IOWR('i', 51, struct ifreq), of <sys/sockio.h>.
        #[cfg(target_os = "macos")]
        const SIOCGIFMTU: u32 = 0xc020_6933;
        const _: () = assert!(std::mem::size_of::<IfReqMtu>() == 40);

        let name = interfaces().into_iter().find(|(_, a)| *a == address)?.0;
        if name.len() >= libc::IFNAMSIZ {
            return None;
        }
        let mut request = IfReqMtu {
            name: [0; libc::IFNAMSIZ],
            mtu: 0,
            rest: [0; 20],
        };
        for (to, from) in request.name.iter_mut().zip(name.bytes()) {
            *to = from as libc::c_char;
        }
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        // SAFETY: the request is no smaller than an `ifreq` (40 bytes on
        // 64-bit Linux, 32 elsewhere), its name ends in a zero, and the
        // call fills in the int.
        let answered = unsafe {
            use std::os::fd::AsRawFd as _;
            libc::ioctl(
                socket.as_raw_fd(),
                SIOCGIFMTU as _,
                &mut request as *mut IfReqMtu,
            )
        };
        (answered == 0 && request.mtu > 0).then_some((name, request.mtu as u32))
    }
    #[cfg(not(any(
        windows,
        target_os = "macos",
        target_os = "linux",
        target_os = "android"
    )))]
    {
        let _ = address;
        None
    }
}

/// Has the system send `socket`'s datagrams by its interface's own MTU, and
/// never by what the network says of a link further on (ICMP type 3, code
/// 4). Anyone can send such a message, and Linux believes one that names an
/// open socket's addresses and ports, for ten minutes and for every socket
/// that sends there: a stream would go out in fragments, or not at all.
///
/// `whole`: nothing goes in fragments, the system's own or a router's (the
/// DF bit), and a datagram larger than the interface takes is refused when
/// it is sent (`EMSGSIZE`). Else one larger than the interface goes in
/// fragments, and none smaller.
///
/// Linux does both. Windows is asked for `whole` only: it has no setting
/// for the other. macOS documents none, so nothing is asked there.
pub(crate) fn by_the_interfaces_mtu(socket: &UdpSocket, whole: bool) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd as _;
        let value: libc::c_int = match whole {
            true => libc::IP_PMTUDISC_PROBE,
            false => libc::IP_PMTUDISC_OMIT,
        };
        // SAFETY: a valid socket and an int of the length given.
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_MTU_DISCOVER,
                (&raw const value).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(windows)]
    if whole {
        crate::windows::socket::never_fragment(socket)?;
    }
    let _ = (socket, whole);
    Ok(())
}

/// The hardware (MAC) address of the interface that has `address`, when
/// the system will say. On macOS `getifaddrs` answers an ordinary
/// program with a placeholder (for Wi-Fi, and on macOS 27.2 for a USB
/// Ethernet adapter as well); the address is then read from the system's
/// list of hardware ports (`SCNetworkInterfaceCopyAll`), and is none for
/// an interface that list does not hold. For Wi-Fi that is the card's
/// own address, not the private one macOS shows the network: not to be
/// sent anywhere (a clock identity takes `clock_card_address`), which is
/// why this is not part of the library's public interface.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
pub(crate) fn hardware_address(address: Ipv4Addr) -> Option<[u8; 6]> {
    use std::ffi::CStr;

    struct List(*mut libc::ifaddrs);
    impl Drop for List {
        fn drop(&mut self) {
            // SAFETY: the list came from getifaddrs and is freed once.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let mut list = List(std::ptr::null_mut());
    // SAFETY: getifaddrs fills in a list that `List` frees.
    if unsafe { libc::getifaddrs(&mut list.0) } != 0 {
        return None;
    }
    // SAFETY: every entry, its name and its address stay valid until the
    // list is freed, and each address is read as the type its family says.
    unsafe {
        let entries = || std::iter::successors(list.0.as_ref(), |entry| entry.ifa_next.as_ref());
        let family = |entry: &libc::ifaddrs| entry.ifa_addr.as_ref().map(|a| a.sa_family as i32);
        let name = entries()
            .find(|entry| {
                family(entry) == Some(libc::AF_INET)
                    && (*(entry.ifa_addr as *const libc::sockaddr_in))
                        .sin_addr
                        .s_addr
                        == u32::from_ne_bytes(address.octets())
            })
            .map(|entry| CStr::from_ptr(entry.ifa_name))?;
        let mut mac = [0u8; 6];
        #[cfg(target_os = "macos")]
        {
            let entry = entries().find(|entry| {
                family(entry) == Some(libc::AF_LINK) && CStr::from_ptr(entry.ifa_name) == name
            })?;
            let link = entry.ifa_addr as *const libc::sockaddr_dl;
            if (*link).sdl_alen != 6 {
                return None;
            }
            // The address follows the interface's name in the data field.
            let data = std::ptr::addr_of!((*link).sdl_data) as *const u8;
            std::ptr::copy_nonoverlapping(data.add((*link).sdl_nlen as usize), mac.as_mut_ptr(), 6);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let entry = entries().find(|entry| {
                family(entry) == Some(libc::AF_PACKET) && CStr::from_ptr(entry.ifa_name) == name
            })?;
            let link = entry.ifa_addr as *const libc::sockaddr_ll;
            if (*link).sll_halen != 6 {
                return None;
            }
            mac.copy_from_slice(&(&(*link).sll_addr)[..6]);
        }
        const HIDDEN: [u8; 6] = [2, 0, 0, 0, 0, 0];
        // macOS answers an ordinary program with the placeholder, for a
        // Wi-Fi card and (seen on macOS 27.2) for a USB Ethernet adapter
        // too; its list of hardware ports gives the address itself.
        #[cfg(target_os = "macos")]
        if mac == HIDDEN {
            return mac_listed(name.to_str().ok()?)?
                .hardware
                .as_deref()
                .and_then(parse_hardware_text)
                .filter(|listed| *listed != [0; 6] && *listed != HIDDEN);
        }
        (mac != [0; 6] && mac != HIDDEN).then_some(mac)
    }
}

/// On Windows from the adapter's `PhysicalAddress`
/// ([`crate::windows::link::hardware_address`]); until 0.1.0-beta.5 it
/// was not read there, and every clock there took an identity made up
/// for its run.
#[cfg(windows)]
pub(crate) fn hardware_address(address: Ipv4Addr) -> Option<[u8; 6]> {
    crate::windows::link::hardware_address(address)
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    windows
)))]
pub(crate) fn hardware_address(_address: Ipv4Addr) -> Option<[u8; 6]> {
    None
}

/// A hardware address from the bytes a system gives, when it is one a
/// clock identity may be made from: six bytes, not all zero, and not the
/// placeholder macOS shows (`02:00:00:00:00:00`).
#[cfg(any(windows, test))]
pub(crate) fn usable_hardware_address(bytes: &[u8]) -> Option<[u8; 6]> {
    let mac: [u8; 6] = bytes.try_into().ok()?;
    (mac != [0; 6] && mac != [2, 0, 0, 0, 0, 0]).then_some(mac)
}

/// What kind of link an interface is on. AES67 over Wi-Fi stalls for
/// hundreds of milliseconds at a time, so a sender may want to refuse it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LinkKind {
    /// A wired network port, as far as the system shows: on Linux an
    /// Ethernet-type device on a bus, or a bridge, bond or VLAN built only
    /// on such; on macOS an `en` port of the Ethernet media type. Never
    /// loopback, a tunnel or a virtual device, which are `Unknown`.
    Wired,
    /// Wi-Fi.
    Wireless,
    /// No interface holds the address.
    Absent,
    /// The interface is there, but is not known to be wired or wireless:
    /// loopback, a tunnel or VPN, a virtual or container device, a phone
    /// tether that shows as one, or a system that does not say.
    Unknown,
}

/// The kind of link the interface holding `address` is on. `Absent` when
/// no interface holds it; `Unknown` when the interfaces cannot be listed.
///
/// On Linux, `Wireless` when sysfs marks the interface, or any device it
/// is built on (a bridge's port, a bond's member, a VLAN's parent), as
/// wireless; see `sysfs_link_kind` in the source for each case. Tested
/// against a fake sysfs, and on a laptop's Wi-Fi.
///
/// On Linux, `Wired` only on evidence: an Ethernet-type device on a bus
/// that is not known to be another kind of link (a phone tether, a
/// Thunderbolt host-to-host link, a WWAN modem, a USB gadget or Bluetooth
/// link, by driver or by the DEVTYPE in its `uevent`), or a bridge, bond
/// or VLAN built only on such; tunnels, WireGuard, PPP, tap, veth,
/// container and VM bridges and loopback are `Unknown` (see
/// `sysfs_link_kind` in the source). Limits of that heuristic: a phone
/// tethering over CDC Ethernet, and a modem on `cdc_ncm` or `cdc_mbim`
/// that does not set DEVTYPE `wwan`, read `Wired`, as their drivers also
/// drive real USB Ethernet adapters and docks; a virtual network card
/// inside a virtual machine (virtio-net and the like) reads `Wired` by
/// design, as it is that machine's LAN port; and a bridge holding a real
/// card and a VM's tap reads `Unknown`, so a host that refuses links that
/// are not wired refuses it.
///
/// On macOS, `Wireless` when the interface's media word (`SIOCGIFMEDIA`)
/// has the IEEE 802.11 network type. `Wired` only on all of this: the
/// Ethernet media type, a name of `en` and a number, the system listing
/// the interface as a hardware port of the Ethernet type
/// (`SCNetworkInterfaceCopyAll`), and no sign of a phone tether (the
/// expensive or constrained flag, or a port named for an iPhone or iPad;
/// an Android phone tethering over USB probably still reads `Wired`, not
/// tried).
/// Otherwise `Unknown`: a tether, an interface with no listed port,
/// loopback, a bridge, a tunnel, Apple's virtual interfaces, and every
/// interface if the system's list of ports cannot be read (see
/// `mac_link_kind` in the source for the rule and its limits).
///
/// Run on a Mac (macOS 27.2, Apple silicon). On 2026-12-15, with the
/// rule before this one (the media type and the name alone), an iPhone
/// on a cable with Personal Hotspot on read `Wired`, and so did the
/// second, link-local interface it brings: the defect this rule answers.
/// With this rule, the same day: a USB Ethernet adapter `Wired`, loopback
/// `Unknown`, and the iPhone's tether and its second interface both
/// `Unknown` (port name `iPhone USB`, both flags set; no listed port
/// for the second). NOT YET SEEN with this rule: a built-in or
/// Thunderbolt Ethernet port, an Android
/// tether, a VPN tunnel, a bridge, Internet Sharing. With Wi-Fi switched
/// off its interface holds no address, so `link_kind` of the address it
/// had is `Absent`. The ignored test `link_kind_of_every_interface`
/// prints what each interface reads and the facts read for it.
///
/// On Windows, the adapter is found by its IPv4 address
/// (`GetAdaptersAddresses`) and classified by `windows_adapter_kind` in
/// the source: `Wired` only for an Ethernet adapter (IfType 6) that
/// `GetIfEntry2` flags as a hardware interface, with physical medium 802.3
/// or unspecified; `Wireless` for IfType 71 or an 802.11 medium; and
/// `Unknown` for virtual adapters (Hyper-V `vEthernet`, VPN and tunnel
/// types and names), Bluetooth, mobile broadband, phone tethers (RNDIS,
/// Apple Mobile Device Ethernet), Thunderbolt host-to-host networking, and
/// any adapter whose interface row cannot be read. Limits: the name
/// markers are English driver and adapter names; an Android phone
/// tethering over USB NCM probably reads `Wired`, not tried. Run on one
/// Windows desktop: its two Ethernet cards `Wired`, its Hyper-V
/// `vEthernet` `Unknown`. NOT YET SEEN: a VPN, a Wi-Fi card, a tether.
///
/// Elsewhere `Unknown` for any interface that holds the address.
pub fn link_kind(address: Ipv4Addr) -> LinkKind {
    #[cfg(windows)]
    {
        crate::windows::link::link_kind(address)
    }
    #[cfg(not(windows))]
    link_kind_by_name(address)
}

#[cfg(not(windows))]
fn link_kind_by_name(address: Ipv4Addr) -> LinkKind {
    let listing = if_addrs::get_if_addrs()
        .map(|all| all.into_iter().map(|i| (i.name.clone(), i.ip())).collect());
    held_link_kind(listing, address, interface_link_kind)
}

/// The kind of link of the interface holding `address` in `listing`
/// (names and addresses), as `kind_of` tells it by name. A listing that
/// failed says nothing about the address: `Unknown`, not `Absent`.
#[cfg_attr(windows, allow(dead_code))]
fn held_link_kind(
    listing: io::Result<Vec<(String, std::net::IpAddr)>>,
    address: Ipv4Addr,
    kind_of: impl Fn(&str) -> LinkKind,
) -> LinkKind {
    let Ok(listing) = listing else {
        return LinkKind::Unknown;
    };
    match listing
        .iter()
        .find(|(_, held)| *held == std::net::IpAddr::V4(address))
    {
        Some((name, _)) => kind_of(name),
        None => LinkKind::Absent,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn interface_link_kind(name: &str) -> LinkKind {
    sysfs_link_kind(std::path::Path::new("/sys/class/net"), name)
}

#[cfg(target_os = "macos")]
fn interface_link_kind(name: &str) -> LinkKind {
    media_link_kind(name)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
#[cfg_attr(windows, allow(dead_code))]
fn interface_link_kind(_name: &str) -> LinkKind {
    LinkKind::Unknown
}

/// What Windows says of an adapter (`GetAdaptersAddresses` and
/// `GetIfEntry2`), as the facts [`windows_adapter_kind`] rules on.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdapterFacts<'a> {
    /// `IfType`: 6 Ethernet, 71 IEEE 802.11, 131 tunnel, 24 loopback.
    pub if_type: u32,
    /// `NDIS_PHYSICAL_MEDIUM` when read: 14 is 802.3, 9 native 802.11.
    pub medium: Option<i32>,
    /// The `HardwareInterface` flag of the interface row, when read.
    pub hardware: Option<bool>,
    /// The adapter's friendly name ("Ethernet 3", "vEthernet (Default)").
    pub name: &'a str,
    /// The adapter's description (the driver's name for the card).
    pub description: &'a str,
}

const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
const IF_TYPE_IEEE80211: u32 = 71;
const MEDIUM_UNSPECIFIED: i32 = 0;
const MEDIUM_WIRELESS_LAN: i32 = 1;
const MEDIUM_NATIVE_802_11: i32 = 9;
const MEDIUM_802_3: i32 = 14;

/// Names and descriptions of adapters that are not a card's LAN port:
/// Hyper-V and other virtual switches and machines, VPNs and tunnels,
/// Bluetooth and mobile broadband, miniports and loopback.
#[cfg_attr(not(windows), allow(dead_code))]
const VIRTUAL_ADAPTER_MARKERS: [&str; 21] = [
    "vethernet",
    "hyper-v",
    "virtual",
    "vmware",
    "vmnet",
    "virtualbox",
    "tap-windows",
    "wireguard",
    "vpn",
    "tunnel",
    "wintun",
    "tailscale",
    "zerotier",
    "npcap",
    "miniport",
    "bluetooth",
    "loopback",
    // Phone tethers and Thunderbolt host-to-host links, as on Linux and
    // macOS: not a LAN port.
    "remote ndis",
    "rndis",
    "apple mobile device",
    "thunderbolt(tm) networking",
];

/// The kind of link of a Windows adapter. `Wireless` for IfType 71 or an
/// 802.11 physical medium. `Wired` only for IfType 6 (Ethernet) flagged as
/// a hardware interface, with physical medium 802.3 or unspecified: an
/// adapter whose row was not read (`hardware` is `None`) is never wired,
/// whatever its medium. Everything else, and any adapter whose
/// name or description marks it virtual, a VPN or a tunnel (Hyper-V
/// `vEthernet`, TAP, WireGuard, tunnel IfType 131 and so on), is
/// `Unknown`, as are Bluetooth (medium 10) and mobile broadband (8).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_adapter_kind(facts: &AdapterFacts<'_>) -> LinkKind {
    let text = format!("{} {}", facts.name, facts.description).to_lowercase();
    if VIRTUAL_ADAPTER_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
    {
        return LinkKind::Unknown;
    }
    if facts.hardware == Some(false) {
        return LinkKind::Unknown;
    }
    if facts.if_type == IF_TYPE_IEEE80211
        || matches!(
            facts.medium,
            Some(MEDIUM_WIRELESS_LAN | MEDIUM_NATIVE_802_11)
        )
    {
        return LinkKind::Wireless;
    }
    if facts.if_type != IF_TYPE_ETHERNET_CSMACD {
        return LinkKind::Unknown;
    }
    match facts.medium {
        Some(MEDIUM_802_3 | MEDIUM_UNSPECIFIED) | None if facts.hardware == Some(true) => {
            LinkKind::Wired
        }
        _ => LinkKind::Unknown,
    }
}

/// Whether interface `name`, which holds `address`, has a link
/// ([`crate::link::link_up`]).
pub(crate) fn interface_link_up(name: &str, address: Ipv4Addr) -> Option<bool> {
    let _ = (name, address);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return sysfs_link_up(std::path::Path::new("/sys/class/net"), name);
    #[cfg(target_os = "macos")]
    return mac_media(name).and_then(|(status, media)| mac_media_up(name, status, media));
    #[cfg(windows)]
    return crate::windows::link::link_up(address);
    #[allow(unreachable_code)]
    None
}

/// How often interface `name` has found a carrier since it was made, where
/// the system counts that (Linux, `carrier_up_count` in sysfs).
pub(crate) fn interface_link_ups(name: &str) -> Option<u64> {
    if !cfg!(any(target_os = "linux", target_os = "android")) || name.contains('/') {
        return None;
    }
    let count = std::path::Path::new("/sys/class/net")
        .join(name)
        .join("carrier_up_count");
    std::fs::read_to_string(count).ok()?.trim().parse().ok()
}

/// `IFF_UP` of <linux/if.h>: the interface is turned on.
const IFF_UP: u32 = 1;

/// Whether interface `name` has a link, as Linux's sysfs (mounted at
/// `class_net`) tells it: its `flags` (turned off is down) and its
/// `carrier`. No carrier on an interface with no hardware in it or under
/// it says nothing: `None`. `None` too for what cannot be read.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
fn sysfs_link_up(class_net: &std::path::Path, name: &str) -> Option<bool> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return None;
    }
    let dir = class_net.join(name);
    let flags = std::fs::read_to_string(dir.join("flags")).ok()?;
    let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).ok()?;
    if flags & IFF_UP == 0 {
        return Some(false);
    }
    match std::fs::read_to_string(dir.join("carrier")).ok()?.trim() {
        "1" => Some(true),
        "0" if sysfs_hardware(class_net, name, 0) => Some(false),
        _ => None,
    }
}

/// Whether interface `name` is a device on a bus, or is built on one (a
/// VLAN's parent, a bond's member, a bridge's port).
fn sysfs_hardware(class_net: &std::path::Path, name: &str, depth: usize) -> bool {
    let dir = class_net.join(name);
    if dir.join("device").exists() {
        return true;
    }
    let entries = |dir: std::path::PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    depth < MAX_LOWER_DEPTH
        && entries(dir)
            .filter_map(|e| Some(e.file_name().to_str()?.strip_prefix("lower_")?.to_string()))
            .any(|lower| sysfs_hardware(class_net, &lower, depth + 1))
}

/// Whether a Windows adapter has a link, from its operational status
/// (`IF_OPER_STATUS` of <ifdef.h>) and whether it is a hardware interface.
/// An adapter that is not up is believed to be down only when it is
/// hardware; testing, unknown and dormant say nothing.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_link_up(status: i32, hardware: Option<bool>) -> Option<bool> {
    const UP: i32 = 1;
    const DOWN: i32 = 2;
    const NOT_PRESENT: i32 = 6;
    const LOWER_LAYER_DOWN: i32 = 7;
    match status {
        UP => Some(true),
        DOWN | NOT_PRESENT | LOWER_LAYER_DOWN if hardware == Some(true) => Some(false),
        _ => None,
    }
}

/// How far below the interface asked about its lower devices are
/// followed: at most 8 layers (a VLAN on a bond in a bridge is three
/// below the VLAN). A device further down, or a loop, is `Unknown`.
const MAX_LOWER_DEPTH: usize = 8;

/// The hardware type sysfs gives an Ethernet-type device (ARPHRD_ETHER,
/// <linux/if_arp.h>). Tunnels and WireGuard (65534), PPP (512) and
/// loopback (772) are other types.
const ARPHRD_ETHER: &str = "1";

/// Drivers of network devices on a bus that are not LAN ports: RNDIS
/// (Android's USB tethering), Apple's iPhone tether, a Thunderbolt
/// host-to-host link, and a Qualcomm WWAN modem. A heuristic: a phone that
/// tethers as CDC Ethernet, or a modem on `cdc_ncm` or `cdc_mbim` that does
/// not say it is WWAN, cannot be told from a USB Ethernet adapter or dock
/// by its driver, and reads `Wired`, as do adapters on `cdc_ether`,
/// `cdc_ncm`, `r8152`, `ax88179_178a` and the like.
const NOT_LAN_DRIVERS: [&str; 4] = ["rndis_host", "ipheth", "thunderbolt-net", "qmi_wwan"];

/// What the DEVTYPE in interface `dir`'s `uevent` says of its link: Linux
/// sets `wlan` on Wi-Fi interfaces (even where a driver leaves out the
/// `wireless` and `phy80211` markers), and `wwan`, `gadget` (this machine
/// as a USB device) and `bluetooth` on links that are not LAN ports.
/// `None` when it says nothing of those.
fn sysfs_devtype_kind(dir: &std::path::Path) -> Option<LinkKind> {
    let uevent = std::fs::read_to_string(dir.join("uevent")).ok()?;
    let devtype = uevent
        .lines()
        .find_map(|line| line.strip_prefix("DEVTYPE="))?;
    match devtype.trim() {
        "wlan" => Some(LinkKind::Wireless),
        "wwan" | "gadget" | "bluetooth" => Some(LinkKind::Unknown),
        _ => None,
    }
}

/// The kind of link interface `name` is on, as Linux's sysfs (mounted at
/// `class_net`, normally `/sys/class/net`) tells it. `Wired` only on
/// evidence, `Unknown` otherwise:
///
/// - `Wireless` if the interface, or any device it is built on, is marked
///   wireless (`wireless` or `phy80211` in its directory; sysfs marks only
///   the physical Wi-Fi device, so the devices under an interface are
///   followed: its `lower_<name>` links, a VLAN's parent, a bond's
///   members, and a bridge's `brif/` ports).
/// - A device with nothing under it is `Wired` when it is of Ethernet type
///   (`type` 1) and sits on a bus (it has a `device/` directory, which
///   virtual devices do not), unless its driver is one of a link that is
///   not a LAN port ([`NOT_LAN_DRIVERS`]), and its `uevent` names no DEVTYPE of a link
///   that is not a LAN port (`wwan`, `gadget`, `bluetooth`; `wlan` is
///   `Wireless`). So tunnels, WireGuard, PPP, loopback, tap, veth and
///   dummy devices, Thunderbolt host-to-host links, WWAN modems that say
///   so, USB gadget and Bluetooth links are `Unknown`.
/// - A bridge, bond or VLAN is `Wired` when it is of Ethernet type and
///   every device under it is `Wired`; a bridge with no ports or any
///   virtual port (a container's or VM's), or a bond with no members, is
///   `Unknown`.
/// - `Unknown` too when sysfs does not list it, a device under it has
///   gone, or its directory cannot be read (it went while being read).
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
fn sysfs_link_kind(class_net: &std::path::Path, name: &str) -> LinkKind {
    sysfs_kind_at(class_net, name, 0)
}

fn sysfs_kind_at(class_net: &std::path::Path, name: &str, depth: usize) -> LinkKind {
    if depth > MAX_LOWER_DEPTH {
        return LinkKind::Unknown;
    }
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return LinkKind::Unknown;
    }
    let dir = class_net.join(name);
    if !dir.is_dir() {
        return LinkKind::Unknown;
    }
    let devtype = sysfs_devtype_kind(&dir);
    if dir.join("wireless").exists()
        || dir.join("phy80211").exists()
        || devtype == Some(LinkKind::Wireless)
    {
        return LinkKind::Wireless;
    }
    let names = |dir: &std::path::Path| -> io::Result<Vec<String>> {
        std::fs::read_dir(dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect()
    };
    let mut lower: Vec<String> = match names(&dir) {
        Ok(entries) => entries
            .iter()
            .filter_map(|entry| entry.strip_prefix("lower_").map(str::to_string))
            .collect(),
        Err(_) => return LinkKind::Unknown,
    };
    let bridge = match names(&dir.join("brif")) {
        Ok(ports) => {
            lower.extend(ports);
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return LinkKind::Unknown,
    };
    lower.sort();
    lower.dedup();
    let built_on_others = bridge || !lower.is_empty() || dir.join("bonding").is_dir();
    let mut kind = if built_on_others {
        if lower.is_empty() {
            LinkKind::Unknown
        } else {
            LinkKind::Wired
        }
    } else {
        sysfs_leaf_kind(&dir)
    };
    for device in &lower {
        match sysfs_kind_at(class_net, device, depth + 1) {
            LinkKind::Wireless => return LinkKind::Wireless,
            LinkKind::Wired => {}
            _ => kind = LinkKind::Unknown,
        }
    }
    let ethernet = std::fs::read_to_string(dir.join("type"))
        .is_ok_and(|arp_type| arp_type.trim() == ARPHRD_ETHER);
    // Gone while it was read: what was read may be partial.
    if !ethernet || devtype.is_some() || !dir.is_dir() {
        return LinkKind::Unknown;
    }
    kind
}

/// The kind of a device with no lower devices, in its sysfs directory
/// `dir`: `Wired` when it is on a bus and not a phone tether.
fn sysfs_leaf_kind(dir: &std::path::Path) -> LinkKind {
    if !dir.join("device").is_dir() {
        return LinkKind::Unknown;
    }
    let Ok(driver) = std::fs::read_link(dir.join("device").join("driver")) else {
        return LinkKind::Unknown;
    };
    let tether = driver
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| NOT_LAN_DRIVERS.contains(&name));
    if tether {
        LinkKind::Unknown
    } else {
        LinkKind::Wired
    }
}

/// The status and the media word of interface `name` (`SIOCGIFMEDIA`):
/// `None` when it reports none.
#[cfg(target_os = "macos")]
pub(crate) fn mac_media(name: &str) -> Option<(i32, i32)> {
    use libc::{c_char, c_int, c_ulong};

    // `struct ifmediareq` from <net/if.h>, which the SDK packs to 4
    // bytes; libc 0.2 does not declare it for Apple systems.
    #[repr(C, packed(4))]
    struct IfMediaReq {
        ifm_name: [c_char; libc::IFNAMSIZ],
        ifm_current: c_int,
        ifm_mask: c_int,
        ifm_status: c_int,
        ifm_active: c_int,
        ifm_count: c_int,
        ifm_ulist: *mut c_int,
    }
    const _: () = assert!(std::mem::size_of::<IfMediaReq>() == 44);
    // _IOWR('i', 56, struct ifmediareq) from <sys/sockio.h>: 0xc02c6938,
    // the value libc 0.2.191 gives in its own sockio module.
    const SIOCGIFMEDIA: c_ulong = 0xc000_0000
        | ((std::mem::size_of::<IfMediaReq>() as c_ulong & 0x1fff) << 16)
        | ((b'i' as c_ulong) << 8)
        | 56;
    const _: () = assert!(SIOCGIFMEDIA == 0xc02c_6938);
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() >= libc::IFNAMSIZ {
        return None;
    }
    let mut request = IfMediaReq {
        ifm_name: [0; libc::IFNAMSIZ],
        ifm_current: 0,
        ifm_mask: 0,
        ifm_status: 0,
        ifm_active: 0,
        ifm_count: 0,
        ifm_ulist: std::ptr::null_mut(),
    };
    for (to, from) in request.ifm_name.iter_mut().zip(bytes) {
        *to = *from as c_char;
    }
    // SAFETY: a socket only for the request, closed below; the request
    // is a whole `ifmediareq` that the call fills in, and with a count of
    // 0 and no list it writes nothing else.
    let answered = unsafe {
        let socket = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if socket < 0 {
            return None;
        }
        let result = libc::ioctl(socket, SIOCGIFMEDIA, &mut request as *mut IfMediaReq);
        libc::close(socket);
        result == 0
    };
    if !answered {
        return None;
    }
    // Copied out: the fields of a packed struct are read by value.
    let (status, active, current) = (request.ifm_status, request.ifm_active, request.ifm_current);
    Some((status, if active != 0 { active } else { current }))
}

/// The kind of link interface `name` is on, from its media word.
#[cfg(target_os = "macos")]
fn media_link_kind(name: &str) -> LinkKind {
    let Some((_, media)) = mac_media(name) else {
        return LinkKind::Unknown;
    };
    let port = mac_listed_port(name);
    let (expensive, constrained) = mac_tether_flags(name);
    mac_link_kind(&MacLinkFacts {
        name,
        media,
        port: port.as_ref().map(|(kind, display_name)| MacPort {
            kind: *kind,
            display_name: display_name.as_deref(),
        }),
        expensive,
        constrained,
    })
}

/// From <net/if_media.h>: the network type in a media word, and the two
/// types told apart here.
const IFM_NMASK: i32 = 0x0000_00e0;
const IFM_ETHER: i32 = 0x0000_0020;
const IFM_IEEE80211: i32 = 0x0000_0080;

/// From <net/if_media.h>: the status is valid; the link is active.
const IFM_AVALID: i32 = 0x0000_0001;
const IFM_ACTIVE: i32 = 0x0000_0002;

/// Whether a macOS interface has a link, from its status and media word.
/// Inactive is believed only of an `en` interface of the Ethernet or the
/// Wi-Fi type: a bridge or a tunnel reads inactive while it works.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn mac_media_up(name: &str, status: i32, media: i32) -> Option<bool> {
    if status & IFM_AVALID == 0 {
        return None;
    }
    if status & IFM_ACTIVE != 0 {
        return Some(true);
    }
    let hardware = mac_en_name(name) && matches!(media & IFM_NMASK, IFM_ETHER | IFM_IEEE80211);
    hardware.then_some(false)
}

/// `en` and a number: the names macOS gives hardware network ports.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_en_name(name: &str) -> bool {
    name.strip_prefix("en")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// The type of a hardware network port, as macOS lists it
/// (`SCNetworkInterfaceGetInterfaceType`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MacPortType {
    /// `Ethernet`.
    Ethernet,
    /// `IEEE80211`.
    Wifi,
    /// Any other: a bridge, a modem, a VPN, FireWire, Bluetooth.
    Other,
}

/// A hardware network port as macOS lists it (System Settings' Network
/// list; `networksetup -listallhardwareports`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MacPort<'a> {
    kind: MacPortType,
    /// The name shown for it, such as `USB 10/100/1000 LAN` or
    /// `iPhone USB`; `None` when the system gives none.
    display_name: Option<&'a str>,
}

/// What macOS says of one interface, for [`mac_link_kind`].
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MacLinkFacts<'a> {
    /// Its name, such as `en0`.
    name: &'a str,
    /// Its media word (`SIOCGIFMEDIA`), 0 if it reports none.
    media: i32,
    /// The hardware port it is listed as, if it is listed.
    port: Option<MacPort<'a>>,
    /// Marked expensive by the system (`IFEF_EXPENSIVE`), as a personal
    /// hotspot is.
    expensive: bool,
    /// Marked constrained (`IFXF_CONSTRAINED`, Low Data Mode).
    constrained: bool,
}

/// The kind of link a macOS interface is on, from what the system says
/// of it. `Wireless` for the IEEE 802.11 media type. `Wired` only on
/// all of this evidence: the Ethernet media type; a name of `en` and a
/// number, the names macOS gives hardware network ports; the system
/// listing it as a hardware port of the Ethernet type, with a name; and
/// no sign of a phone tether, which is the expensive or the constrained
/// flag, or a port named for an iPhone or iPad (`iPhone USB`). A port
/// with no name is not taken for listed, as the name is what tells a
/// tether; nor is one named as a Thunderbolt port itself
/// (`Thunderbolt 1`), which carries a link between two computers, not
/// a LAN. Everything else is `Unknown`: when in doubt, not wired, since
/// a clock of last resort serves time on a wired link.
///
/// So a tether, the second interface an iPhone on a cable brings (it has
/// no listed port), a bridge (the Thunderbolt Bridge and Internet
/// Sharing's among them), `awdl`, `llw`, `utun`, `gif`, `stf`, `anpi`,
/// loopback, and an interface reporting no media are `Unknown`; and so is
/// every interface when the system's list of ports cannot be read.
///
/// Limits: a phone tether that the system lists as an Ethernet port under
/// another name and does not mark expensive or constrained (an Android
/// phone on USB probably is one; not tried) reads `Wired`. The port
/// names are the ones the system shows, read on a Mac set to English.
/// The Thunderbolt rule is by reasoning: the Mac this was run on has no
/// Thunderbolt port.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_link_kind(facts: &MacLinkFacts<'_>) -> LinkKind {
    let en_name = mac_en_name(facts.name);
    let ethernet_port = facts.port.is_some_and(|port| {
        let Some(shown) = port.display_name.filter(|shown| !shown.is_empty()) else {
            return false;
        };
        // `Thunderbolt 1`: the port itself, not an Ethernet adapter on
        // it (`Thunderbolt Ethernet Slot 1`).
        let thunderbolt_port = shown
            .strip_prefix("Thunderbolt ")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
        port.kind == MacPortType::Ethernet
            && !thunderbolt_port
            && !["iPhone", "iPad"].iter().any(|phone| shown.contains(phone))
    });
    let tether = facts.expensive || facts.constrained;
    match facts.media & IFM_NMASK {
        IFM_IEEE80211 => LinkKind::Wireless,
        IFM_ETHER if en_name && ethernet_port && !tether => LinkKind::Wired,
        _ => LinkKind::Unknown,
    }
}

/// The extended flags of interface `name` that mark a tether: whether it
/// is expensive (`IFEF_EXPENSIVE`) and whether it is constrained
/// (`IFXF_CONSTRAINED`). A flag word that cannot be read counts as set,
/// so that the interface is not taken for wired.
#[cfg(target_os = "macos")]
fn mac_tether_flags(name: &str) -> (bool, bool) {
    use libc::{c_char, c_ulong};

    // `struct ifreq` from <net/if.h> with the 64-bit member of its union
    // (`ifr_eflags`, `ifr_xflags`): 16 bytes of name, 16 of union.
    #[repr(C)]
    struct IfReqFlags {
        ifr_name: [c_char; libc::IFNAMSIZ],
        flags: u64,
        rest: u64,
    }
    const _: () = assert!(std::mem::size_of::<IfReqFlags>() == 32);
    // _IOWR('i', 142, struct ifreq) and _IOWR('i', 206, struct ifreq),
    // from the kernel's <sys/sockio_private.h> (not in the SDK;
    // `ifconfig -v` reads its eflags and xflags lines with them).
    const fn iowr_ifreq(number: c_ulong) -> c_ulong {
        0xc000_0000 | (32 << 16) | ((b'i' as c_ulong) << 8) | number
    }
    const SIOCGIFEFLAGS: c_ulong = iowr_ifreq(142);
    const SIOCGIFXFLAGS: c_ulong = iowr_ifreq(206);
    const IFEF_EXPENSIVE: u64 = 0x0000_4000;
    const IFXF_CONSTRAINED: u64 = 0x0000_0200;

    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() >= libc::IFNAMSIZ {
        return (true, true);
    }
    let read = |request_number: c_ulong| -> Option<u64> {
        let mut request = IfReqFlags {
            ifr_name: [0; libc::IFNAMSIZ],
            flags: 0,
            rest: 0,
        };
        for (to, from) in request.ifr_name.iter_mut().zip(bytes) {
            *to = *from as c_char;
        }
        // SAFETY: a socket only for the request, closed below; the
        // request is a whole `ifreq`, which the call fills in.
        let answered = unsafe {
            let socket = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            if socket < 0 {
                return None;
            }
            let result = libc::ioctl(socket, request_number, &mut request as *mut IfReqFlags);
            libc::close(socket);
            result == 0
        };
        answered.then_some(request.flags)
    };
    (
        read(SIOCGIFEFLAGS).is_none_or(|flags| flags & IFEF_EXPENSIVE != 0),
        read(SIOCGIFXFLAGS).is_none_or(|flags| flags & IFXF_CONSTRAINED != 0),
    )
}

/// The hardware port macOS lists interface `name` as, with its name
/// shown: `None` when it is not in the system's list
/// (`SCNetworkInterfaceCopyAll`, what System Settings' Network list and
/// `networksetup -listallhardwareports` show) or the list cannot be had.
#[cfg(target_os = "macos")]
fn mac_listed_port(name: &str) -> Option<(MacPortType, Option<String>)> {
    mac_listed(name).map(|listed| (listed.kind, listed.shown))
}

/// An interface as macOS lists it among its hardware ports.
#[cfg(target_os = "macos")]
struct MacListed {
    kind: MacPortType,
    /// The name shown for the port.
    shown: Option<String>,
    /// Its hardware address as the system writes it
    /// (`SCNetworkInterfaceGetHardwareAddressString`), if it says.
    hardware: Option<String>,
}

/// Interface `name` in the system's list of hardware ports
/// (`SCNetworkInterfaceCopyAll`); `None` when it is not there or the
/// list cannot be had.
#[cfg(target_os = "macos")]
fn mac_listed(name: &str) -> Option<MacListed> {
    use std::ffi::{c_char, c_long, c_void, CStr};

    type CFTypeRef = *const c_void;
    const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFArrayGetCount(array: CFTypeRef) -> c_long;
        fn CFArrayGetValueAtIndex(array: CFTypeRef, index: c_long) -> CFTypeRef;
        fn CFStringGetCString(
            string: CFTypeRef,
            buffer: *mut c_char,
            size: c_long,
            encoding: u32,
        ) -> u8;
        fn CFRelease(object: CFTypeRef);
    }
    #[link(name = "SystemConfiguration", kind = "framework")]
    extern "C" {
        fn SCNetworkInterfaceCopyAll() -> CFTypeRef;
        fn SCNetworkInterfaceGetBSDName(interface: CFTypeRef) -> CFTypeRef;
        fn SCNetworkInterfaceGetInterfaceType(interface: CFTypeRef) -> CFTypeRef;
        fn SCNetworkInterfaceGetLocalizedDisplayName(interface: CFTypeRef) -> CFTypeRef;
        fn SCNetworkInterfaceGetHardwareAddressString(interface: CFTypeRef) -> CFTypeRef;
    }

    /// A CFString as text; `None` for a null one or one that does not
    /// fit 256 bytes.
    ///
    /// SAFETY (of the caller): `string` is null or a live CFString.
    unsafe fn text(string: CFTypeRef) -> Option<String> {
        if string.is_null() {
            return None;
        }
        let mut buffer = [0 as c_char; 256];
        let fits = CFStringGetCString(string, buffer.as_mut_ptr(), 256, UTF8) != 0;
        fits.then(|| {
            CStr::from_ptr(buffer.as_ptr())
                .to_string_lossy()
                .into_owned()
        })
    }

    // SAFETY: the array is owned here (a Copy function) and released
    // once; its members and the strings got from them (Get functions)
    // are borrowed and used only before that release.
    unsafe {
        let all = SCNetworkInterfaceCopyAll();
        if all.is_null() {
            return None;
        }
        let mut found = None;
        for index in 0..CFArrayGetCount(all) {
            let interface = CFArrayGetValueAtIndex(all, index);
            if interface.is_null()
                || text(SCNetworkInterfaceGetBSDName(interface)).as_deref() != Some(name)
            {
                continue;
            }
            let kind = match text(SCNetworkInterfaceGetInterfaceType(interface)).as_deref() {
                Some("Ethernet") => MacPortType::Ethernet,
                Some("IEEE80211") => MacPortType::Wifi,
                _ => MacPortType::Other,
            };
            let shown = text(SCNetworkInterfaceGetLocalizedDisplayName(interface));
            found = Some(MacListed {
                kind,
                shown,
                hardware: text(SCNetworkInterfaceGetHardwareAddressString(interface)),
            });
            break;
        }
        CFRelease(all);
        found
    }
}

/// The first IPv4 DNS server this machine is set up to use, where the
/// system lists them in `/etc/resolv.conf`.
pub fn system_dns_server() -> Option<Ipv4Addr> {
    let text = std::fs::read_to_string("/etc/resolv.conf").ok()?;
    dns_server_in(&text)
}

fn dns_server_in(resolv_conf: &str) -> Option<Ipv4Addr> {
    resolv_conf.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("nameserver"))
            .then(|| words.next()?.parse().ok())
            .flatten()
    })
}

/// Opens a socket receiving datagrams sent to `destination:port`, joining
/// the group on `interface` when the destination is multicast.
///
/// Of a group it hears only what comes in on `interface`, though another
/// socket or program of this computer listens to the same group in another
/// network. Linux needs an option for that (`IP_MULTICAST_ALL` off). macOS
/// does so of itself (read in XNU's `udp_input` and `imo_multi_filter`, not
/// tried on a Mac in two networks). So does Windows, whose documentation
/// does not say: seen on a real Windows 11 machine with a port in each of
/// two networks, with packets it sent itself, not with another computer's.
/// With an `interface` of 0.0.0.0 (any) it hears the group wherever it is
/// heard.
///
/// With `bind_group`, a multicast socket is bound to the group address so
/// it hears that group only; without it the socket hears what is sent to
/// this computer on the port too, and can also be used to send. On
/// Windows, which cannot bind a group address, it is bound to 0.0.0.0, or
/// to 127.0.0.1 when `interface` is loopback.
pub fn open_receiver(
    destination: Ipv4Addr,
    port: u16,
    interface: Ipv4Addr,
    bind_group: bool,
) -> io::Result<UdpSocket> {
    open_receiver_from(destination, port, interface, bind_group, &[]).map(|(socket, _)| socket)
}

/// The most sources joined for one group at once. Linux allows 10 by
/// default for a socket and group (`igmp_max_msf`); more than this are
/// not joined source by source (see [`join_group`]).
pub const MAX_SSM_SOURCES: usize = 8;

/// How a group was joined (see [`join_group`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GroupJoin {
    /// Whether the join was for the sources given (`IP_ADD_SOURCE_MEMBERSHIP`,
    /// IGMPv3 include mode), not for any source.
    pub source_specific: bool,
    /// Why a join for the sources was not made, if it was asked for: the
    /// group was joined for any source instead, and what arrives from
    /// other sources is left to a check after arrival.
    pub warning: Option<String>,
}

/// As [`open_receiver`], joining a multicast `destination` for the given
/// `sources` only when there are any (see [`join_group`]): the socket is
/// then sent by the system only what those sources send to the group.
/// With no sources this is [`open_receiver`].
pub fn open_receiver_from(
    destination: Ipv4Addr,
    port: u16,
    interface: Ipv4Addr,
    bind_group: bool,
    sources: &[Ipv4Addr],
) -> io::Result<(UdpSocket, GroupJoin)> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    ignore_port_unreachable(&socket);
    socket.set_reuse_address(true)?;
    // Not for a group on Linux. There (from 6.9, read in its source;
    // measured on 6.12 and 7.2, not so on 5.15 and 6.6), a multicast packet
    // that one socket alone is to have goes to any one of the sockets of
    // the same user, address and port that have SO_REUSEPORT, by a hash of
    // its addresses, whatever they joined: of two sockets on one group in
    // two networks each may get the other's packets and not its own.
    // SO_REUSEADDR shares the port as well, with sockets that have both too.
    #[cfg_attr(not(unix), allow(unused_variables))]
    let linux_group =
        cfg!(any(target_os = "linux", target_os = "android")) && destination.is_multicast();
    #[cfg(unix)]
    if !linux_group {
        socket.set_reuse_port(true)?;
    }
    if destination.is_multicast() && !interface.is_unspecified() {
        // Before the bind: from then on packets are queued.
        set_multicast_all(&socket, false);
    }
    let bind_to = if destination.is_multicast() && bind_group && cfg!(unix) {
        destination
    } else if cfg!(windows) && interface.is_loopback() {
        // Windows cannot bind a group address. On loopback, the
        // interface's own address instead of 0.0.0.0, so that nothing
        // from another machine reaches the socket (a test clock serving
        // PTP on loopback could otherwise answer one by unicast); Windows
        // delivers loopback multicast to it (measured, 2026-12-16).
        interface
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    let bind_to = SockAddr::from(SocketAddrV4::new(bind_to, port));
    match socket.bind(&bind_to) {
        // Held by a program that shares it by SO_REUSEPORT alone.
        #[cfg(unix)]
        Err(error) if linux_group && error.kind() == io::ErrorKind::AddrInUse => {
            socket.set_reuse_port(true)?;
            // Then the system would hand it that program's packets of
            // another network, by the hash above, unless this one is held
            // to an interface when it is bound and that program's is not.
            // Refused that (before Linux 5.7, without CAP_NET_RAW), it is
            // shared as it is: those kernels have no such hash.
            if let Some(index) = crate::link::interface_index(interface, None) {
                hold_to_interface(&socket, index);
            }
            socket.bind(&bind_to)?;
        }
        bound => bound?,
    }
    let mut joined = GroupJoin {
        source_specific: false,
        warning: None,
    };
    if destination.is_multicast() {
        joined = join_group(&socket, &destination, &interface, sources)?;
    }
    let _ = socket.set_recv_buffer_size(1 << 20);
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    Ok((socket.into(), joined))
}

/// A socket for a unicast stream sent to `address`, one of this machine's,
/// on `port`, bound to that address rather than to any: so that two
/// streams sent to two of its addresses on one port each reach their own
/// socket. Bound to any address, as [`open_receiver`] binds one, the
/// system may hand either stream to either socket (Linux spreads them by
/// a hash of their addresses and ports, `SO_REUSEPORT`; Windows says the
/// socket a datagram reaches is then not determined, `SO_REUSEADDR`). Fails
/// when `address` is not this machine's.
pub(crate) fn open_unicast_receiver_at(address: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&SockAddr::from(SocketAddrV4::new(address, port)))?;
    let _ = socket.set_recv_buffer_size(1 << 20);
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    Ok(socket.into())
}

/// Joins `group` on `interface`. With `sources`, for those sources only
/// (`IP_ADD_SOURCE_MEMBERSHIP`: IGMPv3 include mode, so the network can
/// deliver by source and the system drops other sources' packets before
/// the socket); with none, for any source. If the system refuses a join
/// for a source (or there are more than [`MAX_SSM_SOURCES`]), what was
/// joined is left again and the group is joined for any source, with
/// the reason in [`GroupJoin::warning`]; only a failing any-source join
/// is an error.
pub fn join_group(
    socket: &Socket,
    group: &Ipv4Addr,
    interface: &Ipv4Addr,
    sources: &[Ipv4Addr],
) -> io::Result<GroupJoin> {
    let mut why = None;
    if sources.len() > MAX_SSM_SOURCES {
        why = Some(format!(
            "{} sources are more than the {MAX_SSM_SOURCES} joined one by one",
            sources.len()
        ));
    } else if !sources.is_empty() {
        for (done, source) in sources.iter().enumerate() {
            if let Err(error) = socket.join_ssm_v4(source, group, interface) {
                for joined in &sources[..done] {
                    let _ = socket.leave_ssm_v4(joined, group, interface);
                }
                why = Some(format!("the system refused it for {source} ({error})"));
                break;
            }
        }
        if why.is_none() {
            return Ok(GroupJoin {
                source_specific: true,
                warning: None,
            });
        }
    }
    socket.join_multicast_v4(group, interface)?;
    Ok(GroupJoin {
        source_specific: false,
        warning: why.map(|why| {
            format!(
                "could not join {group} for its sender only: {why}; joined for any \
                 source, and packets from other sources are dropped after arrival"
            )
        }),
    })
}

/// Leaves what [`join_group`] joined: the sources' memberships if it was
/// `source_specific` (to be given the same `sources`), else the group's.
pub fn leave_group(
    socket: &Socket,
    group: &Ipv4Addr,
    interface: &Ipv4Addr,
    sources: &[Ipv4Addr],
    source_specific: bool,
) -> io::Result<()> {
    if !source_specific {
        return socket.leave_multicast_v4(group, interface);
    }
    let mut result = Ok(());
    for source in sources {
        if let Err(error) = socket.leave_ssm_v4(source, group, interface) {
            result = Err(error);
        }
    }
    result
}

/// Opens a socket for sending multicast out of `interface`. A refused
/// DSCP marking is not reported here: see [`open_sender_reporting`].
pub fn open_sender(interface: Ipv4Addr, ttl: u32, dscp: u8) -> io::Result<UdpSocket> {
    open_sender_reporting(interface, ttl, dscp).map(|(socket, _)| socket)
}

/// As [`open_sender`], and with it the warning, if any, that the DSCP
/// marking was refused (see `dscp_marking_warning`). The socket sends
/// either way.
pub fn open_sender_reporting(
    interface: Ipv4Addr,
    ttl: u32,
    dscp: u8,
) -> io::Result<(UdpSocket, Option<String>)> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    ignore_port_unreachable(&socket);
    socket.bind(&SockAddr::from(SocketAddrV4::new(interface, 0)))?;
    let warning = configure_sending(&socket, interface, ttl, dscp)?;
    Ok((socket.into(), warning))
}

/// Sets `socket` to send multicast out of `interface` and marks it with
/// `dscp`. Marking is best effort, as some systems refuse it without
/// privileges: when it is refused the socket still sends, and the warning
/// says so (see [`dscp_marking_warning`]).
pub(crate) fn configure_sending(
    socket: &Socket,
    interface: Ipv4Addr,
    ttl: u32,
    dscp: u8,
) -> io::Result<Option<String>> {
    socket.set_multicast_if_v4(&interface)?;
    socket.set_multicast_ttl_v4(ttl)?;
    socket.set_multicast_loop_v4(true)?;
    Ok(dscp_marking_warning(dscp, |tos| socket.set_tos_v4(tos)))
}

/// The system's index of the interface that has `address`; failing
/// that, of the one whose subnet holds it (as every address of
/// 127.0.0.0/8 is the loopback interface's on Linux, though only
/// 127.0.0.1 is listed).
pub(crate) fn interface_index(address: Ipv4Addr) -> Option<u32> {
    let all = if_addrs::get_if_addrs().ok()?;
    let v4 = || {
        all.iter().filter_map(|i| match &i.addr {
            if_addrs::IfAddr::V4(v4) => Some((v4, i.index)),
            if_addrs::IfAddr::V6(_) => None,
        })
    };
    let mask = |v4: &if_addrs::Ifv4Addr| u32::from(v4.netmask);
    v4().find(|(v4, _)| v4.ip == address)
        .or_else(|| {
            v4().find(|(v4, _)| u32::from(v4.ip) & mask(v4) == u32::from(address) & mask(v4))
        })?
        .1
}

/// The subnet broadcast address of the interface that has `address`
/// (`address` with every host bit set), if one has it and its subnet has
/// one (not on a /31 or /32).
pub(crate) fn subnet_broadcast(address: Ipv4Addr) -> Option<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if v4.ip == address && v4.prefixlen < 31 => {
                Some(Ipv4Addr::from(u32::from(address) | !u32::from(v4.netmask)))
            }
            _ => None,
        })
}

/// The source address the system picks for a datagram to `to` from a
/// socket bound to no address: the address of the interface its route
/// leaves by. Nothing is sent (a UDP `connect` only looks up the route).
pub(crate) fn route_source(to: Ipv4Addr) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(SocketAddrV4::new(to, 9)).ok()?;
    match socket.local_addr().ok()? {
        std::net::SocketAddr::V4(local) => Some(*local.ip()),
        std::net::SocketAddr::V6(_) => None,
    }
}

/// Holds the unicast datagrams `socket` sends to the interface with index
/// `index`, whatever the routing table says: `IP_UNICAST_IF` on Linux and
/// Windows, `IP_BOUND_IF` on macOS (which holds every datagram, and
/// receiving too). Needs no privilege, unlike Linux's `SO_BINDTODEVICE`.
/// Elsewhere an `Unsupported` error.
pub(crate) fn hold_unicast_to_interface(socket: &UdpSocket, index: u32) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        // In network byte order, for IPv4 (ip(7)).
        let value = index.to_be() as libc::c_int;
        // SAFETY: a live socket, and `value` is the int the option takes,
        // for its size.
        let done = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_UNICAST_IF,
                (&value as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if done != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        socket2::SockRef::from(socket).bind_device_by_index_v4(std::num::NonZeroU32::new(index))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{setsockopt, IPPROTO_IP, IP_UNICAST_IF};
        // In network byte order, for IPv4.
        let value = index.to_be();
        // SAFETY: a live socket, and `value` is the DWORD the option
        // takes, for its size.
        let done = unsafe {
            setsockopt(
                socket.as_raw_socket() as _,
                IPPROTO_IP,
                IP_UNICAST_IF,
                (&value as *const u32).cast(),
                std::mem::size_of::<u32>() as i32,
            )
        };
        if done != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        windows
    )))]
    {
        let _ = (socket, index);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Marks with `dscp` through `set_tos` (given the whole type-of-service
/// byte), and says in words if that is refused, so that a caller can show
/// it once; a refusal is never an error, as sending goes on unmarked.
/// `None` when it worked or when `dscp` is 0 (no marking asked for).
pub(crate) fn dscp_marking_warning(
    dscp: u8,
    set_tos: impl FnOnce(u32) -> io::Result<()>,
) -> Option<String> {
    if dscp == 0 {
        return None;
    }
    set_tos((dscp as u32) << 2).err().map(|error| {
        format!("could not mark packets with DSCP {dscp} ({error}); they go out unmarked")
    })
}

/// True for the errors a socket read returns when its timeout passes.
pub fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// True for a read error that is one datagram's, not the socket's: the
/// read is to be made again at once, not after a pause. Windows only:
/// a datagram longer than the buffer (WSAEMSGSIZE), which Windows
/// reports as an error and discards, and an ICMP port-unreachable for
/// an earlier send (WSAECONNRESET), which [`open_receiver`] and
/// [`open_sender`] turn off. Elsewhere a long datagram is cut short and
/// returned (Linux and macOS), and an unconnected socket gets no ICMP
/// reports, so this is always false.
pub(crate) fn is_datagram_error(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        crate::windows::socket::datagram_error(error).is_some()
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

/// True for a read error that is a datagram longer than the buffer,
/// discarded (Windows' WSAEMSGSIZE; see [`is_datagram_error`]).
pub(crate) fn is_too_long(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        crate::windows::socket::datagram_error(error)
            == Some(crate::windows::socket::DatagramError::TooLong)
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

/// Turns off, on Windows, the report of an ICMP port-unreachable as an
/// error of a later read (`SIO_UDP_CONNRESET`). Nothing elsewhere. Best
/// effort: a provider that refuses it (a layered provider, an emulation)
/// leaves the socket as it was, and the error is then read past as a
/// datagram's ([`is_datagram_error`]). The library logs nothing, so the
/// refusal is not reported.
pub(crate) fn ignore_port_unreachable(socket: &Socket) {
    #[cfg(windows)]
    {
        let _ = crate::windows::socket::ignore_port_unreachable(socket);
    }
    #[cfg(not(windows))]
    {
        let _ = socket;
    }
}

/// Has the system drop every datagram to `socket` that is not from one of
/// `from`, before it takes room in the socket's queue or wakes a reader.
/// Linux only, with a classic BPF program; elsewhere, or if the system
/// refuses, this gives false and the reader must look for itself. `from` are
/// addresses of the socket's own family.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn drop_other_sources(socket: &UdpSocket, from: &[std::net::IpAddr]) -> bool {
    use std::os::fd::AsRawFd;
    let program = source_filter(from);
    let filter = libc::sock_fprog {
        len: program.len() as libc::c_ushort,
        filter: program.as_ptr() as *mut libc::sock_filter,
    };
    // SAFETY: `filter` names `program`, which outlives the call; the system
    // copies and checks it.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            &filter as *const _ as *const libc::c_void,
            std::mem::size_of_val(&filter) as libc::socklen_t,
        )
    };
    result == 0
}

/// The program of [`drop_other_sources`]: for each address, compares the
/// source in the IP header word by word, and keeps the datagram if all are
/// equal; after the last, drops it.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn source_filter(from: &[std::net::IpAddr]) -> Vec<libc::sock_filter> {
    /// Offsets from here on count from the IP header (`SKF_NET_OFF`).
    const IP_HEADER: u32 = -0x10_0000i32 as u32;
    // Load a 32-bit word; jump if equal; return.
    const LOAD: u16 = 0x20;
    const IF_EQUAL: u16 = 0x15;
    const RETURN: u16 = 0x06;
    let step = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let mut program = Vec::new();
    for address in from {
        let (at, bytes) = match address {
            std::net::IpAddr::V4(v4) => (12, v4.octets().to_vec()),
            std::net::IpAddr::V6(v6) => (8, v6.octets().to_vec()),
        };
        let words = bytes.len() as u32 / 4;
        for (index, word) in bytes.chunks(4).enumerate() {
            let index = index as u32;
            let value = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
            program.push(step(LOAD, 0, 0, IP_HEADER + at + 4 * index));
            // Unequal: past the words left and the return, to the next one.
            let past = (2 * (words - index - 1) + 1) as u8;
            program.push(step(IF_EQUAL, 0, past, value));
        }
        program.push(step(RETURN, 0, 0, u32::MAX));
    }
    program.push(step(RETURN, 0, 0, 0));
    program
}

/// Elsewhere there is no such filter.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn drop_other_sources(_socket: &UdpSocket, _from: &[std::net::IpAddr]) -> bool {
    false
}

/// How many datagrams the system dropped at `socket` since it was opened,
/// for want of room or by its filter; `None` where it doesn't say.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn dropped_at(socket: &UdpSocket) -> Option<u32> {
    use std::os::fd::AsRawFd;
    // Of the kernel's sock_diag.h: nine words, the drops last.
    const SO_MEMINFO: libc::c_int = 55;
    const DROPS: usize = 8;
    let mut words = [0u32; 9];
    let mut length = std::mem::size_of_val(&words) as libc::socklen_t;
    // SAFETY: the system writes at most `length` bytes into `words`.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_MEMINFO,
            words.as_mut_ptr() as *mut libc::c_void,
            &mut length,
        )
    };
    (result == 0 && length as usize == std::mem::size_of_val(&words)).then_some(words[DROPS])
}

/// Elsewhere it is not asked.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn dropped_at(_socket: &UdpSocket) -> Option<u32> {
    None
}

/// True for a socket read cut short by a signal (`EINTR`, "Interrupted
/// system call"): nothing went wrong, and the read is to be made again.
/// [`recv_timestamped`] makes it again itself; a loop around a plain
/// `recv` or `recv_from` should treat it as it treats a timeout.
pub fn is_interrupted(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Interrupted
}

/// Makes `read` of `socket` again for as long as a signal cuts it short,
/// within the socket's read timeout as it stood: each retry waits only
/// for what is left of it, and when none is left the read times out.
fn retrying<T>(socket: &UdpSocket, mut read: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let began = std::time::Instant::now();
    // The timeout as it was, once a retry has changed it.
    let mut changed: Option<Option<Duration>> = None;
    let result = loop {
        match read() {
            Err(error) if is_interrupted(&error) => {
                let timeout = match changed {
                    Some(timeout) => timeout,
                    None => socket.read_timeout().unwrap_or(None),
                };
                let Some(timeout) = timeout else {
                    // No timeout: wait as long as it takes, as asked.
                    continue;
                };
                let left = timeout.saturating_sub(began.elapsed());
                if left.is_zero() {
                    break Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                if socket.set_read_timeout(Some(left)).is_ok() {
                    changed = Some(Some(timeout));
                }
            }
            other => break other,
        }
    };
    if let Some(timeout) = changed {
        let _ = socket.set_read_timeout(timeout);
    }
    result
}

/// The most sockets [`wait_readable`] waits on at once: as many as a
/// stream has legs ([`crate::merge::MAX_LEGS`]).
const MAX_WAITED: usize = crate::merge::MAX_LEGS;

/// Waits for at most `timeout` until one of `sockets` has something to
/// read (a datagram, or an error a read would return): the index of the
/// first that has, or `None` when the time ran out. A wait cut short by a
/// signal is made again for what is left of the time. No allocation, so
/// a receiving thread can wait on its legs' sockets together; more than
/// [`MAX_WAITED`] sockets, or none, is InvalidInput.
pub(crate) fn wait_readable(
    sockets: &[&UdpSocket],
    timeout: Duration,
) -> io::Result<Option<usize>> {
    if sockets.is_empty() || sockets.len() > MAX_WAITED {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} sockets to wait on; from 1 to {MAX_WAITED} are",
                sockets.len()
            ),
        ));
    }
    let began = std::time::Instant::now();
    loop {
        let left = timeout.saturating_sub(began.elapsed());
        // Rounded up, so that a wait shorter than a millisecond waits.
        let left_ms = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
        match poll_readable(sockets, left_ms) {
            Err(error) if is_interrupted(&error) => {
                if began.elapsed() >= timeout {
                    return Ok(None);
                }
            }
            other => return other,
        }
    }
}

/// One `poll` of `sockets` for reading, for at most `timeout_ms`.
#[cfg(unix)]
fn poll_readable(sockets: &[&UdpSocket], timeout_ms: i32) -> io::Result<Option<usize>> {
    use std::os::fd::AsRawFd;
    let mut fds = [libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    }; MAX_WAITED];
    for (fd, socket) in fds.iter_mut().zip(sockets) {
        fd.fd = socket.as_raw_fd();
        fd.events = libc::POLLIN;
    }
    let fds = &mut fds[..sockets.len()];
    // SAFETY: `fds` is a valid array of `fds.len()` pollfd structures,
    // each naming a socket held open by the borrow of `sockets`.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fds.iter().position(|fd| fd.revents != 0))
}

/// One `WSAPoll` of `sockets` for reading, for at most `timeout_ms`.
#[cfg(windows)]
fn poll_readable(sockets: &[&UdpSocket], timeout_ms: i32) -> io::Result<Option<usize>> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        WSAGetLastError, WSAPoll, POLLRDNORM, SOCKET_ERROR, WSAPOLLFD,
    };
    let mut fds = [const {
        WSAPOLLFD {
            fd: 0,
            events: 0,
            revents: 0,
        }
    }; MAX_WAITED];
    for (fd, socket) in fds.iter_mut().zip(sockets) {
        fd.fd = socket.as_raw_socket() as usize;
        fd.events = POLLRDNORM;
    }
    let fds = &mut fds[..sockets.len()];
    // SAFETY: `fds` is a valid array of `fds.len()` WSAPOLLFD structures,
    // each naming a socket held open by the borrow of `sockets`.
    let ready = unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, timeout_ms) };
    if ready == SOCKET_ERROR {
        // SAFETY: no arguments; reads this thread's last socket error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(fds.iter().position(|fd| fd.revents != 0))
}

#[cfg(not(any(unix, windows)))]
fn poll_readable(_sockets: &[&UdpSocket], _timeout_ms: i32) -> io::Result<Option<usize>> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// A received datagram and when it arrived.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Received {
    /// The datagram's length, in bytes.
    pub length: usize,
    /// Arrival on the [`local_now_ns`] clock.
    pub arrival_ns: i64,
    /// True when the kernel stamped the arrival; false when the time was
    /// read after the receive call returned, which is later and noisier by
    /// however long this thread took to wake.
    pub kernel_stamped: bool,
    /// The network card's own stamp of the arrival, on the card's clock
    /// (its PTP hardware clock), when the socket asked for hardware stamps
    /// and the card gave one (Linux; see [`crate::timestamping`]).
    pub hardware_ns: Option<i64>,
}

/// Asks the kernel to stamp each datagram on arrival. Returns whether it
/// agreed. Without this, [`recv_timestamped`] still works, less precisely.
pub fn enable_rx_timestamps(socket: &UdpSocket) -> bool {
    stamps::enable(socket)
}

/// Receives one datagram with its arrival time. A read cut short by a
/// signal is made again, not returned as an error.
pub fn recv_timestamped(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Received> {
    retrying(socket, || stamps::recv(socket, buf))
}

/// Receives one datagram with its arrival time, as [`recv_timestamped`],
/// and the address and port it came from, when the system says (it does
/// for IPv4 on Linux and macOS).
pub fn recv_timestamped_from(
    socket: &UdpSocket,
    buf: &mut [u8],
) -> io::Result<(Received, Option<SocketAddrV4>)> {
    recv_addressed(socket, buf).map(|(received, addressing)| (received, addressing.source))
}

/// Who sent a datagram, and the address it was sent to (a multicast
/// group, or this machine's own address for one sent to it alone), when
/// the system says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Addressing {
    pub source: Option<SocketAddrV4>,
    /// Given only once [`enable_destination_address`] has been agreed to.
    pub destination: Option<Ipv4Addr>,
    /// The system's index of the interface it came in on, where the system
    /// says: given with the destination.
    pub interface: Option<u32>,
}

/// Asks the system to say, with each datagram, the address it was sent to
/// (`IP_PKTINFO`). Returns whether it agreed.
pub(crate) fn enable_destination_address(socket: &UdpSocket) -> bool {
    stamps::enable_destination(socket)
}

/// Receives one datagram with its arrival time and its sender, IPv4 or
/// IPv6. A read cut short by a signal is made again.
pub(crate) fn recv_from_any(
    socket: &UdpSocket,
    buf: &mut [u8],
) -> io::Result<(Received, Option<SocketAddr>)> {
    retrying(socket, || stamps::recv_from_any(socket, buf))
}

/// Receives one datagram with its arrival time, its sender and the address
/// it was sent to. A read cut short by a signal is made again.
pub(crate) fn recv_addressed(
    socket: &UdpSocket,
    buf: &mut [u8],
) -> io::Result<(Received, Addressing)> {
    retrying(socket, || stamps::recv_addressed(socket, buf))
}

/// Asks Linux to give a socket bound to the wildcard address only the
/// multicast of groups joined on that socket (`IP_MULTICAST_ALL` off),
/// not that of every group any socket of this machine joined on its port.
/// Nor is it given what comes to a group it joined on one interface when
/// it comes in on another. Returns whether the system agreed; false
/// elsewhere, where there is no such option (see [`open_receiver`] for what
/// macOS and Windows do).
pub(crate) fn set_multicast_all(socket: &Socket, on: bool) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        let value = libc::c_int::from(on);
        // SAFETY: sets one integer option on a socket this process owns.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_MULTICAST_ALL,
                &value as *const _ as *const libc::c_void,
                std::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        result == 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (socket, on);
        false
    }
}

/// Holds `socket` to the interface with the system's index `index`: it is
/// given only what comes in there (what this computer sends to that
/// interface's own address too), before any socket held to none, and what
/// it sends leaves there, whatever the routing table says. Linux
/// (`SO_BINDTOIFINDEX`); elsewhere nothing. Returns whether it is held.
///
/// From Linux 5.7 this needs no rights on a socket held to none, and
/// before that `CAP_NET_RAW`; refused, the socket is left as it was, held
/// to none. An index is not used again: when the interface is made anew,
/// or its address moves to another, the socket hears nothing until it is
/// held to the new one ([`Membership::poll`](crate::link::Membership::poll)
/// does that). Holding it to another takes `CAP_NET_RAW` still, so it is
/// let go first ([`let_go_of_interface`]).
pub(crate) fn hold_to_interface(socket: &Socket, index: u32) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        match held_to_interface(socket) {
            Some(held) if held == index => return true,
            Some(_) => let_go_of_interface(socket),
            None => {}
        }
        let value = index as libc::c_int;
        // SAFETY: sets one integer option on a socket this process owns.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTOIFINDEX,
                &value as *const _ as *const libc::c_void,
                std::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        result == 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (socket, index);
        false
    }
}

/// The index of the interface `socket` is held to
/// ([`hold_to_interface`]), if it is.
pub(crate) fn held_to_interface(socket: &Socket) -> Option<u32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        let mut value: libc::c_int = 0;
        let mut length = std::mem::size_of_val(&value) as libc::socklen_t;
        // SAFETY: a live socket, and `value` and `length` are the int and
        // its size the option reads into.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTOIFINDEX,
                &mut value as *mut _ as *mut libc::c_void,
                &mut length,
            )
        };
        (result == 0 && value != 0).then_some(value as u32)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = socket;
        None
    }
}

/// Lets go of the interface `socket` is held to, if it is to one. Its
/// address, port and groups stay. Not for a connected socket.
///
/// The option itself takes `CAP_NET_RAW` for this. Dissolving a UDP
/// socket's association (`connect` to `AF_UNSPEC`, connect(2)) does it with
/// no rights: read in the sources of Linux 4.19 to 6.18
/// (`__udp_disconnect`), measured on 7.2. It would take away a port that
/// the system chose, so that one is bound again.
pub(crate) fn let_go_of_interface(socket: &Socket) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        if held_to_interface(socket).is_none() {
            return;
        }
        let bound_to = socket.local_addr();
        // SAFETY: an all-zero sockaddr is valid, and its family is
        // AF_UNSPEC (0); the length is its size.
        unsafe {
            let nowhere: libc::sockaddr = std::mem::zeroed();
            libc::connect(
                socket.as_raw_fd(),
                &nowhere,
                std::mem::size_of_val(&nowhere) as libc::socklen_t,
            );
        }
        let port = |address: &SockAddr| address.as_socket().map(|a| a.port());
        if let (Ok(before), Ok(now)) = (bound_to, socket.local_addr()) {
            if port(&before) != port(&now) {
                let _ = socket.bind(&before);
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = socket;
}

/// Whether a socket of any program, bound to `port` and to no address, is
/// held to the interface with the system's index `index`. Of two such the
/// system gives what is sent by unicast to the one bound last, so one is to
/// be held only where there is none ([`hold_to_interface`]). `None` where
/// the system does not say: elsewhere than on Linux, and there without its
/// `udp_diag` module. Asks the system for its list of sockets on that port
/// (`NETLINK_SOCK_DIAG`, sock_diag(7), which needs no rights); waits for the
/// answer, so not for a real-time thread that plays or sends audio.
pub(crate) fn port_held_on(port: u16, index: u32) -> Option<bool> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut held = false;
        bound_udp_sockets(port, |address, on| {
            held |= address.is_unspecified() && on == index;
        })
        .then_some(held)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (port, index);
        None
    }
}

/// Tells `each` the local address and the interface's index (0: held to
/// none) of every IPv4 UDP socket on `port` in this network namespace.
/// Whether the system gave the whole list.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn bound_udp_sockets(port: u16, mut each: impl FnMut(Ipv4Addr, u32)) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    const NETLINK_SOCK_DIAG: libc::c_int = 4;
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const DONE: u16 = 3;
    const HEADER: usize = 16;
    // SAFETY: opens a socket; checked before it is owned.
    let raw = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            NETLINK_SOCK_DIAG,
        )
    };
    if raw < 0 {
        return false;
    }
    // SAFETY: a socket just opened, owned by nobody else.
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    let wait = libc::timeval {
        tv_sec: 0,
        tv_usec: 20_000,
    };
    // `nlmsghdr` (16 bytes) and `inet_diag_req_v2` (56), in the machine's
    // byte order but for the port, which is in the network's.
    let mut ask = [0u8; 72];
    ask[0..4].copy_from_slice(&72u32.to_ne_bytes());
    ask[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    ask[6..8].copy_from_slice(&((libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16).to_ne_bytes());
    ask[16] = libc::AF_INET as u8;
    ask[17] = libc::IPPROTO_UDP as u8;
    ask[20..24].copy_from_slice(&u32::MAX.to_ne_bytes()); // in every state
    ask[24..26].copy_from_slice(&port.to_be_bytes());
    // SAFETY: a live socket; the option takes a timeval of its size, and
    // `ask` is read for its length.
    let sent = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&wait as *const libc::timeval).cast(),
            std::mem::size_of_val(&wait) as libc::socklen_t,
        );
        libc::send(socket.as_raw_fd(), ask.as_ptr().cast(), ask.len(), 0)
    };
    if sent != ask.len() as isize {
        return false;
    }
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        // SAFETY: `buf` is writable for its length.
        let read = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_TRUNC,
            )
        };
        if read <= 0 || read as usize > buf.len() {
            return false;
        }
        let mut rest = &buf[..read as usize];
        while rest.len() >= HEADER {
            let length = u32::from_ne_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            let kind = u16::from_ne_bytes([rest[4], rest[5]]);
            if length < HEADER || length > rest.len() || kind != SOCK_DIAG_BY_FAMILY {
                // The end of the list, or an error (no such module).
                return kind == DONE;
            }
            // `inet_diag_msg`: the ports from byte 4, the local address from
            // 8, the interface at 40.
            if let Some(&[a, b, c, d]) = rest.get(HEADER + 8..HEADER + 12) {
                if let Some(&[i, j, k, l]) = rest.get(HEADER + 40..HEADER + 44) {
                    if rest[HEADER + 4..HEADER + 6] == port.to_be_bytes() {
                        each(Ipv4Addr::new(a, b, c, d), u32::from_ne_bytes([i, j, k, l]));
                    }
                }
            }
            rest = &rest[length.next_multiple_of(4).min(rest.len())..];
        }
    }
}

/// Which of `holders`, the indexes of the interfaces that hold `address`,
/// the system takes when it is given the address alone, to join a group or
/// to send one: on Linux the one that got it last. Asked by joining the
/// group every interface is in always (224.0.0.1, which is never reported)
/// on a socket of its own. Elsewhere, or if that fails, the first.
pub(crate) fn interface_taken(address: Ipv4Addr, holders: &[u32]) -> Option<u32> {
    if cfg!(any(target_os = "linux", target_os = "android")) && holders.len() > 1 {
        let everyone = Ipv4Addr::new(224, 0, 0, 1);
        if let Ok(probe) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) {
            if probe.join_multicast_v4(&everyone, &address).is_ok() {
                let left = |&index: &u32| {
                    let on = socket2::InterfaceIndexOrAddress::Index(index);
                    probe.leave_multicast_v4_n(&everyone, &on).is_ok()
                };
                if let Some(taken) = holders.iter().copied().find(|index| left(index)) {
                    return Some(taken);
                }
            }
        }
    }
    holders.first().copied()
}

/// Whether `socket` has joined `group`, for any source or for some, on the
/// interface with the system's index `index`. True where that cannot be
/// told (only Linux is asked).
pub(crate) fn joined_on(socket: &Socket, group: &Ipv4Addr, index: u32) -> bool {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return true;
    }
    let on = socket2::InterfaceIndexOrAddress::Index(index);
    match socket.join_multicast_v4_n(group, &on) {
        Ok(()) => {
            let _ = socket.leave_multicast_v4_n(group, &on);
            false
        }
        // "Address in use": joined there already.
        Err(_) => true,
    }
}

/// The system's index of the interface holding `address`, and that
/// address's netmask, when the system lists them.
#[allow(dead_code)] // Work under way asks it; until then only a test does.
pub(crate) fn interface_index_and_netmask(address: Ipv4Addr) -> Option<(u32, Ipv4Addr)> {
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) if v4.ip == address => Some((interface.index?, v4.netmask)),
            _ => None,
        })
}

/// The IPv4 addresses the interface with the system's index `index` holds
/// now, each with its netmask; none when the system does not list them.
pub(crate) fn interface_addresses(index: u32) -> Vec<(Ipv4Addr, Ipv4Addr)> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|interface| interface.index == Some(index))
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.netmask)),
            _ => None,
        })
        .collect()
}

/// As [`recv_addressed`], and the index of the interface the datagram
/// came in on, where the system says (`IP_PKTINFO`'s `ipi_ifindex` on
/// Linux and macOS, once [`enable_destination_address`] is agreed to).
pub(crate) fn recv_addressed_on(
    socket: &UdpSocket,
    buf: &mut [u8],
) -> io::Result<(Received, Addressing, Option<u32>)> {
    retrying(socket, || stamps::recv_addressed_on(socket, buf))
}

/// Whether the system clock says it is kept to UTC by a time service (the
/// kernel's NTP state is neither unsynchronised nor in error), so that the
/// TAI − UTC offset can be announced as valid. False when the system does
/// not say (Linux other than with glibc, and systems other than Linux and
/// macOS). Read-only: asks for no change to the clock.
pub(crate) fn system_clock_synchronised() -> bool {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    {
        // SAFETY: an all-zero timex asks for no change (modes 0); the
        // call only fills it in.
        let mut timex: libc::timex = unsafe { std::mem::zeroed() };
        let state = unsafe { libc::ntp_adjtime(&mut timex) };
        state >= 0 && state != libc::TIME_ERROR && timex.status & libc::STA_UNSYNC == 0
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")))]
    {
        false
    }
}

#[cfg(unix)]
mod stamps {
    use super::{local_now_ns, Addressing, Received};
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
    use std::os::fd::AsRawFd;

    /// A stamp older than this, or from the future, is not believed.
    const MAX_AGE_NS: i64 = 1_000_000_000;

    /// The destination address and interface index (when above 0) an
    /// `IP_PKTINFO` control message carries; `None` for any other control
    /// message, or one whose length does not hold a whole `in_pktinfo`
    /// (security review 2 part 3, F-31; the kernel writes these, so this
    /// is hardening).
    ///
    /// # Safety
    /// `header` must point at a control message header within a control
    /// buffer, as `CMSG_FIRSTHDR` and `CMSG_NXTHDR` give it.
    pub(super) unsafe fn pktinfo(header: *const libc::cmsghdr) -> Option<(Ipv4Addr, Option<u32>)> {
        let (level, kind) = ((*header).cmsg_level, (*header).cmsg_type);
        if level != libc::IPPROTO_IP || kind != libc::IP_PKTINFO {
            return None;
        }
        let whole = libc::CMSG_LEN(std::mem::size_of::<libc::in_pktinfo>() as _) as usize;
        // usize on Linux, a socklen_t on macOS.
        #[allow(clippy::unnecessary_cast)]
        let stated = (*header).cmsg_len as usize;
        if stated < whole {
            return None;
        }
        let info = std::ptr::read_unaligned(libc::CMSG_DATA(header) as *const libc::in_pktinfo);
        // c_int on Linux, c_uint on macOS.
        let index = info.ipi_ifindex as i64;
        Some((
            Ipv4Addr::from(u32::from_be(info.ipi_addr.s_addr)),
            u32::try_from(index).ok().filter(|&i| i > 0),
        ))
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    mod platform {
        use crate::net::ClockReading;

        /// The local clock; the kernel's stamps are on it already, so the
        /// wall clock is not read.
        pub fn now() -> ClockReading {
            let local = crate::net::local_now_ns();
            ClockReading {
                local_before_ns: local,
                wall_ns: 0,
                local_after_ns: local,
            }
        }

        /// Not in the `libc` crate: a `u64` of `mach_absolute_time` ticks.
        const SCM_TIMESTAMP_MONOTONIC: libc::c_int = 0x04;
        pub const OPTION: libc::c_int = libc::SO_TIMESTAMP_MONOTONIC;

        /// Nanoseconds per tick as a fraction, fetched once.
        fn timebase() -> (u64, u64) {
            #[repr(C)]
            struct Timebase {
                numer: u32,
                denom: u32,
            }
            extern "C" {
                fn mach_timebase_info(info: *mut Timebase) -> i32;
            }
            static TIMEBASE: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
            *TIMEBASE.get_or_init(|| {
                let mut info = Timebase { numer: 1, denom: 1 };
                // SAFETY: fills in one small structure.
                unsafe { mach_timebase_info(&mut info) };
                (info.numer.max(1) as u64, info.denom.max(1) as u64)
            })
        }

        /// The arrival time a control message carries, on the local clock.
        ///
        /// # Safety
        /// `data` must point at the payload of a control message of the
        /// given level and type.
        pub unsafe fn decode(
            level: libc::c_int,
            kind: libc::c_int,
            data: *const u8,
            _now: &ClockReading,
        ) -> Option<i64> {
            if level != libc::SOL_SOCKET || kind != SCM_TIMESTAMP_MONOTONIC {
                return None;
            }
            let ticks = std::ptr::read_unaligned(data as *const u64);
            let (numer, denom) = timebase();
            // The uptime clock is these same ticks in nanoseconds.
            Some((ticks as u128 * numer as u128 / denom as u128) as i64)
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    mod platform {
        use crate::net::{wall_stamp_to_local, ClockReading};

        pub const OPTION: libc::c_int = libc::SO_TIMESTAMPNS;

        /// The local clock, with the wall clock read beside it.
        pub fn now() -> ClockReading {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                crate::net::read_clocks()
            }
            // Other systems with this option: no seam to the wall clock
            // here, so stamps are not used (see `decode`).
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            {
                let local = crate::net::local_now_ns();
                ClockReading {
                    local_before_ns: local,
                    wall_ns: i64::MIN,
                    local_after_ns: local,
                }
            }
        }

        /// The arrival time a control message carries, on the local clock.
        /// The kernel stamps with the wall clock, so the stamp's age on
        /// that clock is taken off the local clock's reading (see
        /// [`wall_stamp_to_local`]).
        ///
        /// # Safety
        /// `data` must point at the payload of a control message of the
        /// given level and type.
        pub unsafe fn decode(
            level: libc::c_int,
            kind: libc::c_int,
            data: *const u8,
            now: &ClockReading,
        ) -> Option<i64> {
            if level != libc::SOL_SOCKET || kind != libc::SCM_TIMESTAMPNS {
                return None;
            }
            let stamp = std::ptr::read_unaligned(data as *const libc::timespec);
            // The fields are narrower than 64 bits on 32-bit systems.
            #[allow(clippy::unnecessary_cast)]
            let stamp_ns = (stamp.tv_sec as i64)
                .checked_mul(1_000_000_000)?
                .checked_add(stamp.tv_nsec as i64)?;
            wall_stamp_to_local(stamp_ns, now)
        }
    }

    fn set(socket: &UdpSocket, on: bool) -> bool {
        let value: libc::c_int = on.into();
        // SAFETY: sets one integer option on a socket this process owns.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                platform::OPTION,
                &value as *const _ as *const libc::c_void,
                std::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        result == 0
    }

    pub fn enable_destination(socket: &UdpSocket) -> bool {
        let value: libc::c_int = 1;
        // SAFETY: sets one integer option on a socket this process owns.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_PKTINFO,
                &value as *const _ as *const libc::c_void,
                std::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        result == 0
    }

    pub fn enable(socket: &UdpSocket) -> bool {
        if !set(socket, true) {
            return false;
        }
        if cfg!(any(target_os = "macos", target_os = "ios")) || arrivals_are_stamped() {
            return true;
        }
        // Stamps that might be read times are worse than none: they
        // would pass for arrival times.
        set(socket, false);
        false
    }

    /// Whether the kernel now stamps datagrams when they arrive.
    ///
    /// Linux turns arrival stamping on for the whole system a moment after
    /// the first socket asks for it, and until then stamps a datagram when
    /// it is read, with nothing to say so. This sends datagrams to itself
    /// over loopback, each read a few milliseconds late, until one carries
    /// a stamp older than its reading. The switch is system-wide, so once
    /// one socket sees it on, every socket that asked does.
    fn arrivals_are_stamped() -> bool {
        use std::net::{Ipv4Addr, SocketAddrV4};
        use std::time::{Duration, Instant};

        const HELD: Duration = Duration::from_millis(3);
        const GIVE_UP: Duration = Duration::from_secs(1);
        let bind = || UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let (Ok(receiver), Ok(sender)) = (bind(), bind()) else {
            return false;
        };
        let Ok(target) = receiver.local_addr() else {
            return false;
        };
        if !set(&receiver, true)
            || receiver
                .set_read_timeout(Some(Duration::from_millis(100)))
                .is_err()
        {
            return false;
        }
        let started = Instant::now();
        let mut buf = [0u8; 1];
        while started.elapsed() < GIVE_UP {
            if sender.send_to(&[0], target).is_err() {
                return false;
            }
            std::thread::sleep(HELD);
            match recv(&receiver, &mut buf) {
                Ok(probe) if probe.kernel_stamped => {
                    let age = local_now_ns() - probe.arrival_ns;
                    if age >= HELD.as_nanos() as i64 / 2 {
                        return true;
                    }
                }
                Ok(_) => return false,
                Err(_) => return false,
            }
        }
        false
    }

    pub fn recv(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Received> {
        recv_addressed(socket, buf).map(|(received, _)| received)
    }

    pub fn recv_addressed(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(Received, Addressing)> {
        recv_addressed_on(socket, buf).map(|(received, addressing, _)| (received, addressing))
    }

    pub fn recv_addressed_on(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(Received, Addressing, Option<u32>)> {
        let (received, source, destination, interface) = recv_all(socket, buf)?;
        let source = match source {
            Some(SocketAddr::V4(source)) => Some(source),
            _ => None,
        };
        let addressing = Addressing {
            source,
            destination,
            interface,
        };
        Ok((received, addressing, interface))
    }

    pub fn recv_from_any(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(Received, Option<SocketAddr>)> {
        recv_all(socket, buf).map(|(received, source, ..)| (received, source))
    }

    /// The address the kernel wrote, if it is an IPv4 or IPv6 one.
    fn sender(name: &libc::sockaddr_storage, length: usize) -> Option<SocketAddr> {
        let family = name.ss_family as libc::c_int;
        let at = name as *const libc::sockaddr_storage;
        if family == libc::AF_INET && length >= std::mem::size_of::<libc::sockaddr_in>() {
            // SAFETY: the family says which address it is, the length that
            // it is whole; a sockaddr_storage is aligned and large enough
            // for either.
            let v4 = unsafe { &*(at as *const libc::sockaddr_in) };
            return Some(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr)),
                u16::from_be(v4.sin_port),
            )));
        }
        if family == libc::AF_INET6 && length >= std::mem::size_of::<libc::sockaddr_in6>() {
            // SAFETY: as above.
            let v6 = unsafe { &*(at as *const libc::sockaddr_in6) };
            return Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(v6.sin6_addr.s6_addr),
                u16::from_be(v6.sin6_port),
                v6.sin6_flowinfo,
                v6.sin6_scope_id,
            )));
        }
        None
    }

    /// A datagram, its sender, and the address and interface it came to.
    type All = (Received, Option<SocketAddr>, Option<Ipv4Addr>, Option<u32>);

    fn recv_all(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<All> {
        // Room for the stamps' and the destination's control messages,
        // aligned for their headers.
        let mut control = [0u64; 32];
        // SAFETY: an all-zero sockaddr_storage is valid; the kernel writes
        // the sender's address into it, within the length given.
        let mut name: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        };
        // SAFETY: an all-zero msghdr is valid; the pointers set below
        // outlive the call, and the kernel writes within the given lengths.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_name = &mut name as *mut libc::sockaddr_storage as *mut libc::c_void;
        message.msg_namelen = std::mem::size_of_val(&name) as libc::socklen_t;
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        message.msg_controllen = std::mem::size_of_val(&control) as _;

        // SAFETY: as above.
        let length = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, 0) };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }
        // Read once, before the control messages: on Linux the wall clock
        // between two readings of the local one, so that a stamp's age is
        // taken off the local time the wall clock was read at.
        let reading = platform::now();
        let now = reading.local_after_ns;

        let mut stamp = None;
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut hardware_ns = None;
        let mut destination = None;
        let mut interface = None;
        // SAFETY: walks the control messages the kernel just wrote into
        // `control`, using the libc macros made for that, and reads each
        // payload as the type its level and type say.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                let (level, kind) = ((*header).cmsg_level, (*header).cmsg_type);
                let data = libc::CMSG_DATA(header);
                if let Some((to, on)) = pktinfo(header) {
                    destination = Some(to);
                    interface = on;
                }
                stamp = stamp.or(platform::decode(level, kind, data, &reading));
                // SO_TIMESTAMPING's: the software stamp (wall clock) and
                // the card's.
                #[cfg(target_os = "linux")]
                if let Some([software, _, hardware]) =
                    crate::timestamping::linux::timestamping(header)
                {
                    if hardware != 0 {
                        hardware_ns = Some(hardware);
                    }
                    if software != 0 {
                        stamp = stamp.or(crate::net::wall_stamp_to_local(software, &reading));
                    }
                }
                header = libc::CMSG_NXTHDR(&message, header);
            }
        }
        let stamp = stamp.filter(|&at| at <= now && now - at < MAX_AGE_NS);
        let source = sender(&name, message.msg_namelen as usize);
        Ok((
            Received {
                length: length as usize,
                arrival_ns: stamp.unwrap_or(now),
                kernel_stamped: stamp.is_some(),
                hardware_ns,
            },
            source,
            destination,
            interface,
        ))
    }
}

#[cfg(not(unix))]
mod stamps {
    use super::{local_now_ns, Addressing, Received};
    use std::io;
    use std::net::{SocketAddr, UdpSocket};

    pub fn enable(_socket: &UdpSocket) -> bool {
        false
    }

    pub fn enable_destination(_socket: &UdpSocket) -> bool {
        false
    }

    pub fn recv(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Received> {
        recv_addressed(socket, buf).map(|(received, _)| received)
    }

    pub fn recv_addressed_on(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(Received, Addressing, Option<u32>)> {
        recv_addressed(socket, buf).map(|(received, addressing)| (received, addressing, None))
    }

    pub fn recv_from_any(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(Received, Option<SocketAddr>)> {
        let (length, from) = socket.recv_from(buf)?;
        let received = Received {
            length,
            arrival_ns: local_now_ns(),
            kernel_stamped: false,
            hardware_ns: None,
        };
        Ok((received, Some(from)))
    }

    pub fn recv_addressed(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(Received, Addressing)> {
        let (length, from) = socket.recv_from(buf)?;
        let source = match from {
            SocketAddr::V4(address) => Some(address),
            SocketAddr::V6(_) => None,
        };
        Ok((
            Received {
                length,
                arrival_ns: local_now_ns(),
                kernel_stamped: false,
                hardware_ns: None,
            },
            Addressing {
                source,
                destination: None,
                interface: None,
            },
        ))
    }
}

#[cfg(test)]
mod tai_tests {
    use super::*;

    const LIST: &str = "# a comment\n#$ 3929093303\n#@ 4023129600\n\
        2272060800 10 # 1 Jan 1972\n3644697600 36 # 1 Jul 2015\n3692217600 37 # 1 Jan 2017\n";

    /// The same through the offset's cache, as [`HostUtc::read`] looks: with
    /// no list, on 4 October, whatever part of its minute the cache is in
    /// when the kernel makes the leap second, 38 is never known.
    #[test]
    fn an_offset_kept_from_before_does_not_end_a_conflict() {
        const S: i64 = 1_000_000_000;
        let midnight = 20_000 * 86_400;
        for by in [1, -1] {
            for phase in 0..60 {
                let (mut host, mut cache) = (HostUtc::default(), TaiCache(None));
                for at in -200 - phase..300 {
                    let kernel = (-150..0).contains(&at).then_some(by);
                    let read = || TaiOffset {
                        seconds: if at < 0 { 37 } else { 37 + by },
                        known: true,
                    };
                    let known = host.look(
                        kernel,
                        None,
                        |fresh| cache.get(at * S, fresh, read),
                        (midnight + at) * S,
                    );
                    let truth = (at < -150).then_some(37);
                    assert_eq!((known.offset, known.leap), (truth, None), "{phase} {at}");
                }
            }
        }
    }

    /// Review M2: the offset comes from the list in force, and none is
    /// taken from a list that has expired.
    #[test]
    fn the_leap_second_list_gives_the_offset_until_it_expires() {
        let unix = |ntp: u64| ntp - NTP_TO_UNIX_S;
        assert_eq!(leap_seconds_offset(LIST, unix(3_700_000_000)), Some(37));
        assert_eq!(leap_seconds_offset(LIST, unix(3_650_000_000)), Some(36));
        assert_eq!(leap_seconds_offset(LIST, unix(2_272_060_799)), None);
        assert_eq!(
            leap_seconds_offset(LIST, unix(4_023_129_600)),
            None,
            "expired"
        );
        let no_expiry = "3692217600 37\n";
        assert_eq!(leap_seconds_offset(no_expiry, unix(3_700_000_000)), None);
    }

    /// 9.4 and the review of 2026-12-22: the kernel's word alone, from one
    /// NTP server that is wrong, makes no leap second on another day than 30
    /// June and 31 December, nor against a list that has not expired; the
    /// offset is not known then, nor after the kernel made it all the same,
    /// until the kernel has the old one again or the list the new one.
    #[test]
    fn a_leap_second_the_kernel_is_wrongly_told_is_not_known() {
        const S: i64 = 1_000_000_000;
        let of = |seconds, known| TaiOffset { seconds, known };
        let tai = |seconds, known| move |_: bool| of(seconds, known);
        let unknown = KnownUtc {
            offset: None,
            leap: None,
        };
        let plain = |seconds| KnownUtc {
            offset: Some(seconds),
            leap: None,
        };
        let day_end = |day: i64| day * 86_400;
        let (october, december) = (day_end(20_000), day_end(20_819));
        let list_of = |by| {
            Some(LeapAhead {
                at_s: december as u64,
                by,
            })
        };
        // On 4 October, with no list; and on 31 December, the list knowing
        // of none or of the other kind.
        for (midnight, listed) in [
            (october, None),
            (october, Some(None)),
            (december, Some(None)),
            (december, Some(list_of(-1))),
        ] {
            let mut host = HostUtc::default();
            let noon = (midnight - 43_200) * S;
            assert_eq!(host.look(None, None, tai(37, true), noon), plain(37));
            assert_eq!(host.look(Some(1), listed, tai(37, true), noon), unknown);
            // The kernel makes it: 38, which an unexpired list disputes.
            let after = (midnight + 100) * S;
            let made = tai(38, listed.is_none());
            assert_eq!(host.look(None, listed, made, after), unknown);
            // Put right.
            assert_eq!(host.look(None, listed, tai(37, true), after), plain(37));
            // Taken back before it was made.
            assert_eq!(host.look(Some(1), listed, tai(37, true), noon), unknown);
            let back = host.look(None, listed, tai(37, true), noon + S);
            let listed_by = listed.flatten().map(|l| l.by);
            assert_eq!(
                (back.offset, back.leap.map(|l| l.by)),
                (Some(37), listed_by)
            );
        }
        // Believed: on 31 December, with no list or with one that agrees,
        // and from the list alone; how long until midnight is with it.
        for (kernel, listed) in [
            (Some(1), None),
            (Some(1), Some(list_of(1))),
            (None, Some(list_of(1))),
        ] {
            let mut host = HostUtc::default();
            let known = host.look(kernel, listed, tai(37, true), (december - 60) * S);
            let leap = HostLeap {
                by: 1,
                in_ns: 60 * S,
            };
            assert_eq!((known.offset, known.leap), (Some(37), Some(leap)));
            assert_eq!(
                host.look(None, listed, tai(38, true), (december + 1) * S),
                plain(38)
            );
        }
        // The kernel's offset and the list's.
        assert_eq!(settled_tai_offset(Some(38), Some(37)), of(37, false));
        assert_eq!(settled_tai_offset(Some(37), Some(37)), of(37, true));
        assert_eq!(settled_tai_offset(Some(38), None), of(38, true));
        assert_eq!(settled_tai_offset(None, Some(37)), of(37, true));
        assert!(!settled_tai_offset(None, None).known);
    }

    /// IEEE 1588-2019 9.4: the leap second a list gives is known through the
    /// UTC day it ends, not before, not after, and not from a list that has
    /// expired.
    #[test]
    fn the_leap_second_list_gives_the_leap_second_of_the_day() {
        let unix = |ntp: u64| ntp - NTP_TO_UNIX_S;
        // The leap second at the end of 2016, and one made up to take one
        // away a year later.
        let list = "#@ 4000000000\n3644697600 36\n3692217600 37\n3723753600 36\n";
        for (midnight, by) in [(3_692_217_600, 1), (3_723_753_600, -1)] {
            let at = |ntp: u64| next_leap(list, unix(ntp)).and_then(|l| l.today(unix(ntp)));
            assert_eq!(at(midnight - 86_401), None);
            assert_eq!(at(midnight - 86_400), Some(by));
            assert_eq!(at(midnight - 1), Some(by));
            assert_eq!(at(midnight), None);
        }
        let expired = list.replace("4000000000", "3692000000");
        assert_eq!(next_leap(&expired, unix(3_692_217_599)), None);
    }

    #[test]
    fn an_offset_not_known_is_the_fallback() {
        let o = read_tai_offset();
        if !o.known {
            assert_eq!(i64::from(o.seconds), TAI_OFFSET_S);
        }
        assert_eq!(tai_offset(), tai_offset());
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn the_system_drops_what_is_not_from_the_sources_given() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let from = ["127.0.0.2", "127.0.0.4"].map(|a| a.parse().unwrap());
        assert!(drop_other_sources(&receiver, &from));
        receiver
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let to = receiver.local_addr().unwrap();
        for last in 1..=5u8 {
            let sender = UdpSocket::bind((Ipv4Addr::new(127, 0, 0, last), 0)).unwrap();
            sender.send_to(&[last; 9], to).unwrap();
        }
        let mut heard = Vec::new();
        let mut buffer = [0; 100];
        while let Ok(length) = receiver.recv(&mut buffer) {
            assert_eq!(length, 9, "whole");
            heard.push(buffer[0]);
        }
        assert_eq!(heard, [2, 4]);
        assert_eq!(dropped_at(&receiver), Some(3));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_source_filter_tells_ipv6_addresses_apart_by_every_word() {
        use std::net::{IpAddr, Ipv6Addr};
        // Run here, as a machine has only one loopback IPv6 address.
        let run = |program: &[libc::sock_filter], source: Ipv6Addr| {
            let octets = source.octets();
            let (mut at, mut word) = (0, 0);
            loop {
                let step = program[at];
                at += 1;
                match step.code {
                    0x20 => {
                        let from = (step.k.wrapping_add(0x10_0000) - 8) as usize;
                        word = u32::from_be_bytes(octets[from..from + 4].try_into().unwrap());
                    }
                    0x15 => at += usize::from(if word == step.k { step.jt } else { step.jf }),
                    _ => return step.k != 0,
                }
            }
        };
        let allowed = [[1, 2, 3, 4, 5, 6, 7, 8], [1, 2, 3, 4, 5, 6, 7, 9]].map(Ipv6Addr::from);
        let program = source_filter(&allowed.map(IpAddr::V6));
        assert!(allowed.iter().all(|&address| run(&program, address)));
        for word in 0..8 {
            let mut other = allowed[0].segments();
            other[word] ^= 0x100;
            assert!(!run(&program, Ipv6Addr::from(other)), "{word}");
        }
        if let Ok(receiver) = UdpSocket::bind("[::1]:0") {
            assert!(drop_other_sources(
                &receiver,
                &[IpAddr::V6(Ipv6Addr::LOCALHOST)]
            ));
            let to = receiver.local_addr().unwrap();
            receiver.send_to(b"self", to).unwrap();
            receiver
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            assert_eq!(receiver.recv(&mut [0; 9]).unwrap(), 4);
        }
    }

    /// F-31: an `IP_PKTINFO` control message whose stated length is too
    /// short for an `in_pktinfo` is not read past.
    #[cfg(unix)]
    #[test]
    fn a_pktinfo_control_message_too_short_for_its_payload_is_not_read() {
        let mut control = [0u64; 16];
        // SAFETY: an all-zero msghdr is valid; it only points at `control`.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        message.msg_controllen = std::mem::size_of_val(&control) as _;
        // SAFETY: the header and its payload lie within `control` (128
        // bytes), which outlives every use; each is written before read.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&message);
            assert!(!header.is_null());
            (*header).cmsg_level = libc::IPPROTO_IP;
            (*header).cmsg_type = libc::IP_PKTINFO;
            let mut info: libc::in_pktinfo = std::mem::zeroed();
            info.ipi_ifindex = 7;
            info.ipi_addr.s_addr = u32::from(Ipv4Addr::new(224, 0, 1, 129)).to_be();
            std::ptr::write_unaligned(libc::CMSG_DATA(header) as *mut libc::in_pktinfo, info);
            let whole = std::mem::size_of::<libc::in_pktinfo>();
            (*header).cmsg_len = libc::CMSG_LEN(whole as _) as _;
            assert_eq!(
                stamps::pktinfo(header),
                Some((Ipv4Addr::new(224, 0, 1, 129), Some(7)))
            );
            (*header).cmsg_len = libc::CMSG_LEN(4) as _;
            assert_eq!(stamps::pktinfo(header), None);
        }
    }
    #[test]
    fn a_refused_dscp_marking_is_reported_not_swallowed() {
        let refused = |_: u32| Err(io::Error::from(io::ErrorKind::PermissionDenied));
        let warning = dscp_marking_warning(DSCP_MEDIA, refused).expect("a warning");
        assert!(warning.contains("DSCP 34"), "{warning}");
        assert!(warning.contains("unmarked"), "{warning}");
        // A marking that works says nothing.
        let mut asked = None;
        let ok = |tos: u32| {
            asked = Some(tos);
            Ok(())
        };
        assert_eq!(dscp_marking_warning(DSCP_MEDIA, ok), None);
        assert_eq!(asked, Some(34 << 2));
        // No marking asked for, none tried, nothing to say.
        let never = |_: u32| panic!("not to be called");
        assert_eq!(dscp_marking_warning(0, never), None);
    }

    #[test]
    fn a_sender_that_marks_fine_has_no_warning() {
        let (_socket, warning) = open_sender_reporting(Ipv4Addr::LOCALHOST, 0, DSCP_MEDIA).unwrap();
        assert_eq!(warning, None);
    }

    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    /// On Linux the local clock is CLOCK_MONOTONIC_RAW as the system reads
    /// it (one a card's driver can read too), not a clock counted from the
    /// process's first use of it, and not CLOCK_MONOTONIC, which an NTP
    /// daemon slews.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_local_clock_on_linux_is_the_raw_monotonic_reading() {
        let raw = || {
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: writes one timespec.
            unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut time) };
            time.tv_sec * 1_000_000_000 + time.tv_nsec
        };
        let before = raw();
        let local = local_now_ns();
        let after = raw();
        assert!(
            before <= local && local <= after,
            "{before} {local} {after}"
        );
    }

    /// Runs a wait against a clock that only moves when the wait sleeps.
    fn naps(wait_ns: i64, longest_ns: Option<i64>) -> Vec<i64> {
        let clock = std::cell::Cell::new(5_000_000i64);
        let mut naps = Vec::new();
        sleep_in_naps(
            clock.get() + wait_ns,
            longest_ns,
            false,
            || clock.get(),
            |ns| {
                naps.push(ns);
                clock.set(clock.get() + ns);
            },
        );
        naps
    }

    #[test]
    fn link_kind_of_an_unheld_address_is_absent() {
        // A documentation address no machine running the tests holds.
        assert_eq!(link_kind(Ipv4Addr::new(192, 0, 2, 254)), LinkKind::Absent);
        // An address this machine holds is some kind of link.
        for (_, address) in interfaces() {
            assert_ne!(link_kind(address), LinkKind::Absent, "{address}");
        }
    }

    fn facts<'a>(
        if_type: u32,
        medium: Option<i32>,
        hardware: Option<bool>,
        name: &'a str,
        description: &'a str,
    ) -> AdapterFacts<'a> {
        AdapterFacts {
            if_type,
            medium,
            hardware,
            name,
            description,
        }
    }

    #[test]
    fn windows_wired_cards_read_wired() {
        for (name, description) in [
            ("Ethernet 3", "Intel(R) Ethernet Controller I225-LM"),
            ("Ethernet 4", "Realtek PCIe GbE Family Controller"),
        ] {
            let real = facts(6, Some(14), Some(true), name, description);
            assert_eq!(windows_adapter_kind(&real), LinkKind::Wired, "{name}");
            let unspecified = facts(6, Some(0), Some(true), name, description);
            assert_eq!(
                windows_adapter_kind(&unspecified),
                LinkKind::Wired,
                "{name}"
            );
            let no_medium = facts(6, None, Some(true), name, description);
            assert_eq!(windows_adapter_kind(&no_medium), LinkKind::Wired, "{name}");
        }
    }

    #[test]
    fn windows_wifi_reads_wireless() {
        let wifi = facts(71, Some(9), Some(true), "Wi-Fi", "Intel(R) Wi-Fi 6E AX211");
        assert_eq!(windows_adapter_kind(&wifi), LinkKind::Wireless);
        let by_type = facts(71, None, None, "Wi-Fi", "Some Card");
        assert_eq!(windows_adapter_kind(&by_type), LinkKind::Wireless);
        let by_medium = facts(6, Some(9), Some(true), "WLAN", "Some Card");
        assert_eq!(windows_adapter_kind(&by_medium), LinkKind::Wireless);
    }

    #[test]
    fn windows_virtual_and_other_links_read_unknown() {
        let unknown = [
            facts(
                6,
                Some(14),
                Some(false),
                "vEthernet (Default Switch)",
                "Hyper-V Virtual Ethernet Adapter",
            ),
            facts(
                6,
                Some(0),
                Some(false),
                "vEthernet (WSL)",
                "Hyper-V Virtual Ethernet Adapter #2",
            ),
            facts(
                6,
                Some(14),
                Some(true),
                "Ethernet 5",
                "TAP-Windows Adapter V9",
            ),
            facts(6, None, None, "Ethernet 6", "Intel I225-LM"),
            facts(6, Some(0), Some(false), "Ethernet 7", "Intel I225-LM"),
            facts(
                131,
                None,
                None,
                "Tunnel",
                "Teredo Tunneling Pseudo-Interface",
            ),
            facts(24, None, None, "Loopback", "Software Loopback Interface 1"),
            facts(53, None, None, "Proxy", "Some proxy"),
            facts(
                6,
                Some(10),
                Some(true),
                "Bluetooth Network Connection",
                "Bluetooth Device (PAN)",
            ),
            facts(
                6,
                Some(8),
                Some(true),
                "Cellular",
                "Mobile Broadband Adapter",
            ),
            facts(23, None, Some(true), "VPN", "WAN Miniport (PPP)"),
            facts(6, Some(14), Some(true), "Tailscale", "Tailscale Tunnel"),
            // An 802.3 medium without the hardware flag read is not wired.
            facts(6, Some(14), None, "Ethernet 3", "Intel I225-LM"),
            facts(
                6,
                Some(14),
                Some(true),
                "Ethernet 8",
                "Remote NDIS based Internet Sharing Device",
            ),
            facts(
                6,
                Some(14),
                Some(true),
                "Ethernet 9",
                "Apple Mobile Device Ethernet",
            ),
            facts(
                6,
                Some(0),
                Some(true),
                "Ethernet 10",
                "Thunderbolt(TM) Networking",
            ),
            facts(
                6,
                Some(14),
                Some(true),
                "OpenVPN",
                "OpenVPN Data Channel Offload",
            ),
            facts(
                6,
                Some(14),
                Some(true),
                "Ethernet 11",
                "Fortinet SSL VPN Virtual Ethernet Adapter",
            ),
        ];
        for adapter in unknown {
            assert_eq!(
                windows_adapter_kind(&adapter),
                LinkKind::Unknown,
                "{adapter:?}"
            );
        }
    }

    #[test]
    fn a_failed_interface_listing_is_unknown_not_absent() {
        let here = Ipv4Addr::new(192, 0, 2, 7);
        let listing = |names: &[(&str, Ipv4Addr)]| {
            Ok(names
                .iter()
                .map(|(name, address)| (name.to_string(), std::net::IpAddr::V4(*address)))
                .collect())
        };
        let kind_of = |name: &str| match name {
            "wlan0" => LinkKind::Wireless,
            _ => LinkKind::Wired,
        };
        let failed = Err(std::io::Error::other("no listing"));
        assert_eq!(held_link_kind(failed, here, kind_of), LinkKind::Unknown);
        assert_eq!(
            held_link_kind(
                listing(&[("eth0", Ipv4Addr::new(192, 0, 2, 8))]),
                here,
                kind_of
            ),
            LinkKind::Absent
        );
        assert_eq!(
            held_link_kind(
                listing(&[("eth0", Ipv4Addr::new(192, 0, 2, 8)), ("wlan0", here)]),
                here,
                kind_of
            ),
            LinkKind::Wireless
        );
    }

    /// A fake `/sys/class/net`: each interface with its hardware type
    /// (`type`), its markers (files or directories by these names) and, as
    /// `lower_<name>` entries or under `brif/`, its lower devices; a real
    /// network card has a `device/` directory whose `driver` links to its
    /// driver.
    struct FakeSysfs(std::path::PathBuf);

    /// ARPHRD_ETHER, ARPHRD_PPP, ARPHRD_LOOPBACK, ARPHRD_NONE (tun and
    /// WireGuard), from <linux/if_arp.h>.
    const ETHER: u32 = 1;
    const PPP: u32 = 512;
    const LOOPBACK: u32 = 772;
    const NONE: u32 = 65534;

    impl FakeSysfs {
        fn new(tag: &str) -> FakeSysfs {
            FakeSysfs(std::env::temp_dir().join(format!(
                "anyway-sysfs-{tag}-{}-{}",
                std::process::id(),
                local_now_ns()
            )))
        }

        /// A device with no bus device under it, of this hardware type.
        fn device(&self, name: &str, arp_type: u32, entries: &[&str]) -> &FakeSysfs {
            let dir = self.0.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("mtu"), "1500\n").unwrap();
            std::fs::write(dir.join("type"), format!("{arp_type}\n")).unwrap();
            for entry in entries {
                let path = dir.join(entry);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                if entry.ends_with('/') {
                    std::fs::create_dir_all(&path).unwrap();
                } else {
                    std::fs::write(path, "").unwrap();
                }
            }
            self
        }

        /// An Ethernet-type device with no bus device under it: a bridge, a
        /// bond, a VLAN, a veth or tap.
        fn interface(&self, name: &str, entries: &[&str]) -> &FakeSysfs {
            self.device(name, ETHER, entries)
        }

        /// A network card on a bus, driven by `driver`.
        fn nic(&self, name: &str, driver: &str, entries: &[&str]) -> &FakeSysfs {
            self.interface(name, entries);
            let device = self.0.join(name).join("device");
            std::fs::create_dir_all(&device).unwrap();
            #[cfg(unix)]
            use std::os::unix::fs::symlink;
            #[cfg(windows)]
            use std::os::windows::fs::symlink_dir as symlink;
            symlink(
                format!("../../../../bus/drivers/{driver}"),
                device.join("driver"),
            )
            .unwrap();
            self
        }

        /// Gives interface `name` a `uevent` naming its DEVTYPE, as Linux
        /// gives Wi-Fi, WWAN, USB gadget and Bluetooth interfaces.
        fn devtype(&self, name: &str, devtype: &str) -> &FakeSysfs {
            let text = format!("DEVTYPE={devtype}\nINTERFACE={name}\nIFINDEX=9\n");
            std::fs::write(self.0.join(name).join("uevent"), text).unwrap();
            self
        }

        fn kind(&self, name: &str) -> LinkKind {
            sysfs_link_kind(&self.0, name)
        }

        /// Gives interface `name` its flags, and its carrier if it can be
        /// read (it cannot while the interface is turned off).
        fn link(&self, name: &str, flags: &str, carrier: Option<&str>) -> &FakeSysfs {
            let dir = self.0.join(name);
            std::fs::write(dir.join("flags"), format!("{flags}\n")).unwrap();
            if let Some(carrier) = carrier {
                std::fs::write(dir.join("carrier"), format!("{carrier}\n")).unwrap();
            }
            self
        }
    }

    impl Drop for FakeSysfs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "a fake sysfs; Windows links need a privilege")]
    fn a_link_reads_down_only_where_there_is_hardware_or_it_is_turned_off() {
        let sysfs = FakeSysfs::new("up");
        sysfs
            .nic("eth0", "e1000e", &[])
            .link("eth0", "0x1003", Some("1"))
            .nic("eth1", "e1000e", &[])
            .link("eth1", "0x1003", Some("0"))
            .nic("eth2", "e1000e", &[])
            .link("eth2", "0x1002", None)
            // On and unreadable, and with no flags at all.
            .nic("eth3", "e1000e", &[])
            .link("eth3", "0x1003", None)
            .nic("eth4", "e1000e", &[])
            .interface("vlan1", &["lower_eth1"])
            .link("vlan1", "0x1003", Some("0"))
            .interface("br0", &["brif/", "lower_vlan1"])
            .link("br0", "0x1003", Some("0"))
            // Nothing real in it or under it.
            .interface("veth0", &[])
            .link("veth0", "0x1003", Some("0"))
            .interface("br1", &["brif/", "lower_veth0"])
            .link("br1", "0x1003", Some("0"))
            .device("wg0", NONE, &[])
            .link("wg0", "0x10d1", Some("1"))
            .device("tun0", NONE, &[])
            .link("tun0", "0x1091", Some("0"))
            .device("tun1", NONE, &[])
            .link("tun1", "0x1090", None)
            // One built on itself.
            .interface("loop0", &["lower_loop0"])
            .link("loop0", "0x1003", Some("0"));
        for (name, want) in [
            ("eth0", Some(true)),
            ("eth1", Some(false)),
            ("eth2", Some(false)),
            ("eth3", None),
            ("eth4", None),
            ("vlan1", Some(false)),
            ("br0", Some(false)),
            ("veth0", None),
            ("br1", None),
            ("wg0", Some(true)),
            ("tun0", None),
            ("tun1", Some(false)),
            ("loop0", None),
            ("eth9", None),
            ("..", None),
            ("", None),
        ] {
            assert_eq!(sysfs_link_up(&sysfs.0, name), want, "{name:?}");
        }
    }

    #[test]
    fn a_mac_link_is_down_only_on_a_port_that_says_so() {
        // Autoselect Ethernet and Wi-Fi, and a bridge's unknown type.
        let (ether, wifi, none) = (0x20, 0x80, 0);
        for (name, status, media, want) in [
            ("en0", 3, wifi, Some(true)),
            ("en0", 1, wifi, Some(false)),
            ("en7", 3, ether, Some(true)),
            ("en7", 1, ether, Some(false)),
            ("en7", 0, ether, None),
            ("en7", 2, ether, None),
            ("bridge0", 1, none, None),
            ("bridge0", 3, none, Some(true)),
            ("awdl0", 1, wifi, None),
            ("en", 1, ether, None),
        ] {
            assert_eq!(
                mac_media_up(name, status, media),
                want,
                "{name} {status} {media}"
            );
        }
    }

    #[test]
    fn a_windows_link_is_down_only_on_hardware() {
        for (status, hardware, want) in [
            (1, Some(true), Some(true)),
            (1, Some(false), Some(true)),
            (1, None, Some(true)),
            (2, Some(true), Some(false)),
            (6, Some(true), Some(false)),
            (7, Some(true), Some(false)),
            (2, Some(false), None),
            (2, None, None),
            (3, Some(true), None),
            (4, Some(true), None),
            (5, Some(true), None),
        ] {
            assert_eq!(
                windows_link_up(status, hardware),
                want,
                "{status} {hardware:?}"
            );
        }
    }

    /// `Wired` only on evidence: an Ethernet-type device on a bus, not a
    /// tether, or devices built only on such.
    #[test]
    #[cfg_attr(not(unix), ignore = "a fake sysfs; Windows links need a privilege")]
    fn each_kind_of_device_reads_as_it_is() {
        use LinkKind::{Unknown, Wired, Wireless};
        let sysfs = FakeSysfs::new("kinds");
        sysfs
            // Real cards: PCI, USB adapters, Wi-Fi.
            .nic("eth0", "e1000e", &[])
            .nic("eth1", "igb", &[])
            .nic("usbeth0", "r8152", &[])
            .nic("usbeth1", "ax88179_178a", &[])
            .nic("usbeth2", "cdc_ether", &[])
            .nic("wlan0", "iwlwifi", &["wireless/"])
            .nic("wlan1", "mt7921e", &["phy80211"])
            // Phone tethers.
            .nic("usb0", "rndis_host", &[])
            .nic("iph0", "ipheth", &[])
            // Tunnels, point to point, loopback.
            .device("tun0", NONE, &[])
            .device("wg0", NONE, &[])
            .device("ppp0", PPP, &[])
            .device("lo", LOOPBACK, &[])
            // Ethernet-type but virtual.
            .interface("tap0", &["tun_flags"])
            .interface("veth0", &[])
            .interface("dummy0", &[])
            // Bridges.
            .interface("docker0", &["bridge/", "brif/veth0"])
            .interface("empty0", &["bridge/", "brif/"])
            .interface("br0", &["bridge/", "brif/eth0"])
            .interface("br1", &["bridge/", "brif/eth0", "brif/veth0"])
            .interface("br2", &["bridge/", "brif/eth0", "brif/wlan0"])
            .interface("br3", &["bridge/", "brif/eth1", "brif/gone0"])
            .interface("br4", &["bridge/", "brif/gone0", "brif/wlan0"])
            // Bonds.
            .interface("bond0", &["bonding/", "lower_eth0", "lower_eth1"])
            .interface("bond1", &["bonding/", "lower_eth0", "lower_wlan1"])
            .interface("bond2", &["bonding/"])
            // VLANs.
            .interface("eth0.10", &["lower_eth0"])
            .interface("bond0.20", &["lower_bond0"])
            .interface("bond1.30", &["lower_bond1"])
            .interface("br1.40", &["lower_br1"])
            .interface("tun0.50", &["lower_tun0"])
            // Not LAN ports, though on a bus and of Ethernet type.
            .nic("thunderbolt0", "thunderbolt-net", &[])
            .nic("wwan0", "cdc_ncm", &[])
            .devtype("wwan0", "wwan")
            .nic("wwan1", "qmi_wwan", &[])
            .devtype("wwan1", "wwan")
            .nic("usb1", "g_ether", &[])
            .devtype("usb1", "gadget")
            .nic("bnep0", "btusb", &[])
            .devtype("bnep0", "bluetooth")
            // A USB Ethernet dock on cdc_ncm, saying no DEVTYPE.
            .nic("dock0", "cdc_ncm", &[])
            // A Wi-Fi driver that sets neither marker, only DEVTYPE.
            .nic("wlan2", "vendorwifi", &[])
            .devtype("wlan2", "wlan")
            .interface("br5", &["bridge/", "brif/eth0", "brif/wlan2"]);
        for (name, kind) in [
            ("eth0", Wired),
            ("usbeth0", Wired),
            ("usbeth1", Wired),
            ("usbeth2", Wired),
            ("wlan0", Wireless),
            ("wlan1", Wireless),
            ("usb0", Unknown),
            ("iph0", Unknown),
            ("tun0", Unknown),
            ("wg0", Unknown),
            ("ppp0", Unknown),
            ("lo", Unknown),
            ("tap0", Unknown),
            ("veth0", Unknown),
            ("dummy0", Unknown),
            ("docker0", Unknown),
            ("empty0", Unknown),
            ("br0", Wired),
            ("br1", Unknown),
            ("br2", Wireless),
            ("br3", Unknown),
            ("br4", Wireless),
            ("bond0", Wired),
            ("bond1", Wireless),
            ("bond2", Unknown),
            ("eth0.10", Wired),
            ("bond0.20", Wired),
            ("bond1.30", Wireless),
            ("br1.40", Unknown),
            ("tun0.50", Unknown),
            ("thunderbolt0", Unknown),
            ("wwan0", Unknown),
            ("wwan1", Unknown),
            ("usb1", Unknown),
            ("bnep0", Unknown),
            ("dock0", Wired),
            ("wlan2", Wireless),
            ("br5", Wireless),
        ] {
            assert_eq!(sysfs.kind(name), kind, "{name}");
        }
    }

    /// What macOS says of an interface, for [`mac_link_kind`]: its name,
    /// media word, hardware port (type and name) if listed, and the
    /// expensive and constrained flags.
    fn mac(
        name: &'static str,
        media: i32,
        port: Option<(MacPortType, &'static str)>,
        expensive: bool,
        constrained: bool,
    ) -> LinkKind {
        mac_link_kind(&MacLinkFacts {
            name,
            media,
            port: port.map(|(kind, display_name)| MacPort {
                kind,
                display_name: Some(display_name),
            }),
            expensive,
            constrained,
        })
    }

    const MAC_ETHER: i32 = IFM_ETHER | 0x10;

    #[test]
    fn a_mac_ethernet_port_the_system_lists_is_wired() {
        use MacPortType::Ethernet;
        for (name, port) in [
            ("en3", "USB 10/100/1G/2.5G LAN"),
            ("en7", "Ethernet"),
            ("en12", "Thunderbolt Ethernet Slot 1"),
        ] {
            assert_eq!(
                mac(name, MAC_ETHER, Some((Ethernet, port)), false, false),
                LinkKind::Wired,
                "{name} {port}"
            );
        }
    }

    #[test]
    fn a_mac_wifi_interface_is_wireless() {
        let wifi = Some((MacPortType::Wifi, "Wi-Fi"));
        assert_eq!(
            mac("en0", IFM_IEEE80211, wifi, false, false),
            LinkKind::Wireless
        );
        // The access point interface of Internet Sharing: no listed port.
        assert_eq!(
            mac("ap1", IFM_IEEE80211, None, false, false),
            LinkKind::Wireless
        );
    }

    #[test]
    fn a_phone_tether_on_a_mac_is_unknown() {
        use MacPortType::Ethernet;
        // As an iPhone on a cable read on 2026-12-15: an `en` interface of
        // the Ethernet media type, listed as the port "iPhone USB", marked
        // expensive and constrained.
        let seen = mac("en2", MAC_ETHER, Some((Ethernet, "iPhone USB")), true, true);
        assert_eq!(seen, LinkKind::Unknown);
        // Each sign alone is enough.
        for (port, expensive, constrained) in [
            ("iPhone USB", false, false),
            ("iPad USB", false, false),
            ("USB 10/100/1000 LAN", true, false),
            ("USB 10/100/1000 LAN", false, true),
        ] {
            assert_eq!(
                mac(
                    "en2",
                    MAC_ETHER,
                    Some((Ethernet, port)),
                    expensive,
                    constrained
                ),
                LinkKind::Unknown,
                "{port} {expensive} {constrained}"
            );
        }
    }

    #[test]
    fn a_mac_interface_with_no_listed_hardware_port_is_unknown() {
        // The second interface an iPhone on a cable brings: `en`, Ethernet
        // media, a link-local address, no flags, and no hardware port.
        assert_eq!(mac("en4", MAC_ETHER, None, false, false), LinkKind::Unknown);
    }

    #[test]
    fn a_mac_port_the_system_gives_no_name_is_unknown() {
        // The name is what tells a tether, so a port without one is not
        // taken for a listed Ethernet port.
        for display_name in [None, Some("")] {
            let kind = mac_link_kind(&MacLinkFacts {
                name: "en2",
                media: MAC_ETHER,
                port: Some(MacPort {
                    kind: MacPortType::Ethernet,
                    display_name,
                }),
                expensive: false,
                constrained: false,
            });
            assert_eq!(kind, LinkKind::Unknown, "{display_name:?}");
        }
    }

    #[test]
    fn a_mac_bridge_tunnel_or_virtual_interface_is_unknown() {
        use MacPortType::{Ethernet, Other};
        for (name, media, port) in [
            ("bridge0", MAC_ETHER, Some((Other, "Thunderbolt Bridge"))),
            ("bridge100", MAC_ETHER, None),
            // Whatever the port is called, a name that is not `en` and a
            // number is not a hardware network port.
            ("bridge0", MAC_ETHER, Some((Ethernet, "Ethernet"))),
            ("utun3", 0, None),
            ("utun3", 0, Some((Other, "VPN"))),
            ("awdl0", MAC_ETHER, None),
            ("llw0", MAC_ETHER, None),
            ("ap1", MAC_ETHER, None),
            ("anpi0", MAC_ETHER, None),
            ("lo0", 0, None),
            ("en", MAC_ETHER, Some((Ethernet, "Ethernet"))),
            ("enx1", MAC_ETHER, Some((Ethernet, "Ethernet"))),
            // A listed Ethernet port that reports no media.
            ("en5", 0, Some((Ethernet, "Ethernet"))),
            // A port of another type on an `en` name.
            ("en6", MAC_ETHER, Some((Other, "Thunderbolt 1"))),
            // A Thunderbolt port itself (a member of the Thunderbolt
            // Bridge, or a link to another computer), should the system
            // type it Ethernet and it hold an address.
            ("en1", MAC_ETHER, Some((Ethernet, "Thunderbolt 1"))),
            ("en2", MAC_ETHER, Some((Ethernet, "Thunderbolt 12"))),
        ] {
            assert_eq!(
                mac(name, media, port, false, false),
                LinkKind::Unknown,
                "{name}"
            );
        }
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "a fake sysfs; Windows links need a privilege")]
    fn lower_devices_in_a_loop_or_too_deep_are_unknown() {
        let sysfs = FakeSysfs::new("deep");
        sysfs
            .interface("a", &["lower_b"])
            .interface("b", &["lower_a"]);
        assert_eq!(sysfs.kind("a"), LinkKind::Unknown);
        let mut name = "eth0".to_string();
        sysfs.nic(&name, "e1000e", &[]);
        for depth in 0..20 {
            let upper = format!("v{depth}");
            sysfs.interface(&upper, &[&format!("lower_{name}")]);
            name = upper;
        }
        assert_eq!(sysfs.kind(&name), LinkKind::Unknown);
        assert_eq!(sysfs.kind("v2"), LinkKind::Wired);
        // v7 has eth0 eight layers below it, the most followed; v8 nine.
        assert_eq!(sysfs.kind("v7"), LinkKind::Wired);
        assert_eq!(sysfs.kind("v8"), LinkKind::Unknown);
    }

    /// A unicast and a multicast datagram, both on loopback only (multicast
    /// with a time to live of 0, so it cannot leave this machine), each say
    /// who sent them and to what address.
    #[test]
    fn a_datagram_says_where_it_came_from_and_was_sent_to() {
        let group = Ipv4Addr::new(239, 255, 77, 78);
        let receiver = open_receiver(group, 0, Ipv4Addr::LOCALHOST, false).unwrap();
        let port = receiver.local_addr().unwrap().port();
        // Not yet on Windows (no IP_PKTINFO there: #25).
        assert_eq!(enable_destination_address(&receiver), cfg!(unix));
        enable_rx_timestamps(&receiver);
        let sender = open_sender(Ipv4Addr::LOCALHOST, 0, DSCP_CLOCK).unwrap();
        let from = match sender.local_addr().unwrap() {
            std::net::SocketAddr::V4(address) => address,
            other => panic!("{other}"),
        };
        let mut buf = [0u8; 16];
        for to in [Ipv4Addr::LOCALHOST, group] {
            sender.send_to(b"ptp", SocketAddrV4::new(to, port)).unwrap();
            let (received, addressing) = recv_addressed(&receiver, &mut buf).unwrap();
            assert_eq!(&buf[..received.length], b"ptp");
            assert_eq!(addressing.source, Some(from), "sent to {to}");
            if cfg!(unix) {
                assert_eq!(addressing.destination, Some(to));
            }
        }
    }

    /// A stream's packets go with a time to live of 32 (`SendSession`),
    /// the tests above with 0: both leave a socket bound to loopback, on
    /// loopback only, and arrive. On Windows the first run of CI saw every
    /// send of a session on loopback fail; this names the error.
    #[test]
    fn a_multicast_packet_with_a_time_to_live_leaves_a_loopback_socket() {
        let group = Ipv4Addr::new(239, 255, 77, 80);
        let receiver = open_receiver(group, 0, Ipv4Addr::LOCALHOST, false).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let port = receiver.local_addr().unwrap().port();
        let mut buf = [0u8; 16];
        for ttl in [0, 1, 32] {
            let sender = open_sender(Ipv4Addr::LOCALHOST, ttl, DSCP_MEDIA).unwrap();
            sender
                .send_to(b"ttl", SocketAddrV4::new(group, port))
                .unwrap_or_else(|error| panic!("time to live {ttl}: {error:?}"));
            let (length, _) = receiver
                .recv_from(&mut buf)
                .unwrap_or_else(|error| panic!("time to live {ttl}, nothing heard: {error}"));
            assert_eq!(&buf[..length], b"ttl");
        }
    }

    #[test]
    fn a_timestamped_receive_can_say_who_sent_it() {
        // Loopback only, multicast with a time to live of 0.
        let group = Ipv4Addr::new(239, 255, 77, 79);
        let receiver = open_receiver(group, 0, Ipv4Addr::LOCALHOST, false).unwrap();
        let port = receiver.local_addr().unwrap().port();
        enable_rx_timestamps(&receiver);
        let sender = open_sender(Ipv4Addr::LOCALHOST, 0, DSCP_MEDIA).unwrap();
        let from = match sender.local_addr().unwrap() {
            std::net::SocketAddr::V4(address) => address,
            other => panic!("{other}"),
        };
        sender
            .send_to(b"rtp", SocketAddrV4::new(group, port))
            .unwrap();
        let mut buf = [0u8; 16];
        let (received, source) = recv_timestamped_from(&receiver, &mut buf).unwrap();
        assert_eq!(&buf[..received.length], b"rtp");
        assert_eq!(source, Some(from));
        assert!(received.arrival_ns > 0);
    }

    #[test]
    fn loopback_is_not_wireless() {
        let kind = link_kind(Ipv4Addr::LOCALHOST);
        assert_ne!(kind, LinkKind::Wireless);
        assert_ne!(kind, LinkKind::Absent);
        // Loopback is not a wired link either.
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert_eq!(kind, LinkKind::Unknown);
        }
    }

    /// A bench check: the interface holding the address in
    /// `ANYWAY_STREAM_WIFI_ADDRESS` (an address this machine has on Wi-Fi)
    /// reads `Wireless`.
    /// `ANYWAY_STREAM_WIFI_ADDRESS=<address> cargo test -p anyway-stream --lib wifi_interface_reports_wireless -- --ignored`
    #[test]
    #[ignore = "needs a Wi-Fi interface, named by ANYWAY_STREAM_WIFI_ADDRESS"]
    fn wifi_interface_reports_wireless() {
        let address: Ipv4Addr = crate::env_alias::var("ANYWAY_STREAM_WIFI_ADDRESS")
            .expect("ANYWAY_STREAM_WIFI_ADDRESS names this machine's Wi-Fi address")
            .parse()
            .expect("ANYWAY_STREAM_WIFI_ADDRESS is an IPv4 address");
        assert_eq!(link_kind(address), LinkKind::Wireless);
    }

    #[test]
    fn the_loopback_has_no_hardware_address() {
        // On every system the loopback interface has none (or all zero),
        // which a clock identity must never be made from.
        assert_eq!(hardware_address(Ipv4Addr::LOCALHOST), None);
    }

    #[test]
    fn a_hardware_address_is_six_bytes_that_are_not_nothing() {
        assert_eq!(
            usable_hardware_address(&[0x00, 0x1b, 0x21, 1, 2, 3]),
            Some([0x00, 0x1b, 0x21, 1, 2, 3])
        );
        // Windows gives 8 bytes for some adapters (tunnels, InfiniBand),
        // none for others (loopback): neither is a card's address.
        assert_eq!(usable_hardware_address(&[0; 8]), None);
        assert_eq!(usable_hardware_address(&[]), None);
        assert_eq!(usable_hardware_address(&[0x00, 0x1b, 0x21, 1, 2]), None);
        assert_eq!(usable_hardware_address(&[0; 6]), None);
        assert_eq!(usable_hardware_address(&[2, 0, 0, 0, 0, 0]), None);
    }

    /// Prints, for each interface with an IPv4 address, the lasting clock
    /// identity a serving clock would take from it. Reads only: no lock
    /// file made, no PTP port opened, nothing sent.
    ///
    /// `cargo test -p anyway-stream --lib derived_clock_identity_of_every_interface -- --ignored --nocapture`
    #[test]
    #[ignore = "prints this machine's interfaces; run by hand"]
    fn derived_clock_identity_of_every_interface() {
        let all = if_addrs::get_if_addrs().expect("the interfaces are listed");
        for interface in all {
            if let std::net::IpAddr::V4(address) = interface.ip() {
                // Domain 0, slot 0: the first clock on the card.
                let identity = clock_card_address(address).map(|mac| {
                    crate::identity_claim::identity_in_slot(
                        mac,
                        0,
                        0,
                        crate::identity_claim::install_key().0,
                    )
                });
                println!(
                    "{:<24} {:<15} {:?} identity {}",
                    interface.name,
                    address,
                    link_kind(address),
                    identity.map_or("none (made up for the run)".to_string(), |id| id
                        .to_string())
                );
            }
        }
    }

    /// Not a check: prints what [`link_kind`] says of every interface, to
    /// be read on a machine whose links are known (the bench Mac):
    /// `cargo test -p anyway-stream --lib link_kind_of_every_interface -- --ignored --nocapture`
    #[test]
    #[ignore = "prints this machine's interfaces; run by hand"]
    fn link_kind_of_every_interface() {
        // A Mac's hardware ports by name as well, so that one holding no
        // address (a tether that is not up) is read too.
        #[cfg(target_os = "macos")]
        for number in 0..16 {
            let name = format!("en{number}");
            if let Some(port) = mac_listed_port(&name) {
                println!(
                    "{name:<16} by name         {:?}\n    listed port {port:?}, (expensive, constrained) {:?}",
                    interface_link_kind(&name),
                    mac_tether_flags(&name)
                );
            }
        }
        let all = if_addrs::get_if_addrs().expect("the interfaces are listed");
        for interface in all {
            if let std::net::IpAddr::V4(address) = interface.ip() {
                println!(
                    "{:<16} {:<15} {:?}",
                    interface.name,
                    address,
                    link_kind(address)
                );
                #[cfg(target_os = "macos")]
                println!(
                    "    listed port {:?}, (expensive, constrained) {:?}",
                    mac_listed_port(&interface.name),
                    mac_tether_flags(&interface.name)
                );
                println!(
                    "    clock identity from {:02x?} (the card's own: {})",
                    clock_card_address(address),
                    clock_card_address(address)
                        .is_some_and(|from| Some(from) == hardware_address(address))
                );
            }
        }
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "a fake sysfs; Windows links need a privilege")]
    fn sysfs_names_that_are_not_interfaces_are_unknown() {
        let sysfs = FakeSysfs::new("names");
        sysfs.nic("wlan0", "iwlwifi", &["wireless/"]);
        for name in ["eth9", "..", ".", "wlan0/wireless", ""] {
            assert_eq!(sysfs.kind(name), LinkKind::Unknown, "{name:?}");
        }
    }

    #[test]
    fn a_wait_is_cut_into_naps_too_short_for_a_slow_sleep_state() {
        // One packet's wait, where a processor needs 700 µs of idleness
        // to justify the state that takes 350 µs to leave.
        assert_eq!(naps(970_000, Some(490_000)), [490_000, 480_000]);
        assert_eq!(
            naps(2_000_000, Some(490_000)).iter().sum::<i64>(),
            2_000_000
        );
        assert!(naps(2_000_000, Some(490_000))
            .iter()
            .all(|&nap| nap <= 490_000));
    }

    #[test]
    fn a_wait_is_one_sleep_when_no_sleep_state_is_slow() {
        assert_eq!(naps(970_000, None), [970_000]);
        assert_eq!(naps(300_000, Some(490_000)), [300_000]);
        assert!(naps(-1_000, Some(490_000)).is_empty());
    }

    #[test]
    fn the_longest_nap_is_set_by_the_slow_state_that_pays_off_soonest() {
        // (microseconds to leave, microseconds of idleness that justify it)
        let laptop = [(0, 0), (1, 2), (18, 36), (350, 700)];
        assert_eq!(longest_nap_ns(laptop), Some(490_000));
        assert_eq!(longest_nap_ns([(133, 400), (890, 5_000)]), Some(280_000));
        // Nothing slow: sleep as long as you like.
        assert_eq!(longest_nap_ns([(0, 0), (1, 2), (18, 36)]), None);
        assert_eq!(longest_nap_ns([]), None);
        // Never cut a wait finer than this, whatever the processor says.
        assert_eq!(longest_nap_ns([(200, 50)]), Some(100_000));
    }

    /// A self-assigned address: one in the link-local block (0xA9FE0000/16).
    fn link_local(c: u8, d: u8) -> Ipv4Addr {
        Ipv4Addr::from_bits(0xA9FE_0000 | u32::from(c) << 8 | u32::from(d))
    }

    #[test]
    fn self_assigned_addresses_are_listed_after_given_ones() {
        assert!(link_local(20, 7).is_link_local());
        let listed = in_order(
            [
                ("en7", link_local(20, 7)),
                ("en0", Ipv4Addr::new(192, 0, 2, 68)),
                ("en8", link_local(1, 1)),
                ("en5", Ipv4Addr::new(198, 51, 100, 5)),
            ]
            .into_iter()
            .map(|(name, address)| (name.to_string(), address)),
        );
        let names: Vec<&str> = listed.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["en0", "en5", "en7", "en8"]);
    }

    #[test]
    fn reads_the_dns_server_from_the_system_list() {
        let text = "# comment\nsearch example.com\nnameserver fe80::1%en0\n\
                    nameserver 203.0.113.53\nnameserver 203.0.113.54\n";
        assert_eq!(dns_server_in(text), Some(Ipv4Addr::new(203, 0, 113, 53)));
        assert_eq!(dns_server_in("search example.com\n"), None);
    }

    #[test]
    fn a_hardware_address_is_read_from_the_systems_text() {
        assert_eq!(
            parse_hardware_text("02:00:5e:12:34:56"),
            Some([0x02, 0x00, 0x5e, 0x12, 0x34, 0x56])
        );
        assert_eq!(
            parse_hardware_text("02:00:5E:12:34:56"),
            Some([0x02, 0x00, 0x5e, 0x12, 0x34, 0x56])
        );
        for bad in [
            "",
            "02:00:5e:12:34",
            "02:00:5e:12:34:56:00",
            "02:00:5e:12:34:zz",
            "0200:5e:12:34:56:00",
            "2:00:5e:12:34:56",
            "02-00-5e-12-34-56",
        ] {
            assert_eq!(parse_hardware_text(bad), None, "{bad:?}");
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn an_identity_made_for_an_interface_is_fixed_and_cannot_pass_for_a_cards() {
        let machine = *b"\x00\x11\x22\x33\x44\x55\x66\x77\x88\x99\xaa\xbb\xcc\xdd\xee\xff";
        let made = address_made_for(&machine, "en0");
        assert_eq!(
            made,
            address_made_for(&machine, "en0"),
            "the same every time"
        );
        // Pinned (worked out with `shasum -a 256`), so that it stays the
        // same from one build to the next.
        assert_eq!(made, [0xda, 0xd0, 0x67, 0x5d, 0x2b, 0x56]);
        assert_eq!(made[0] & 0x03, 0x02, "locally administered, not a group");
        let other_interface = address_made_for(&machine, "en1");
        assert_ne!(made, other_interface);
        assert_eq!(other_interface[0] & 0x03, 0x02);
        let mut other_machine = machine;
        other_machine[15] ^= 1;
        assert_ne!(made, address_made_for(&other_machine, "en0"));
    }

    /// The macOS rule for a clock identity's six bytes, on every system:
    /// the card's own address on a wired link and nowhere else, and a
    /// wired link with no address found has none (not the made one).
    #[test]
    fn a_clock_identity_takes_the_cards_address_only_on_a_wired_link() {
        const CARD: [u8; 6] = [0x00, 0x00, 0x5e, 0x00, 0x53, 0x01];
        const MADE: [u8; 6] = [0x02, 0x00, 0x5e, 0x00, 0x53, 0x02];
        let unread = || -> Option<[u8; 6]> { panic!("read, and must not be") };

        assert_eq!(
            mac_clock_address(LinkKind::Wired, || Some(CARD), unread),
            Some(CARD)
        );
        assert_eq!(mac_clock_address(LinkKind::Wired, || None, unread), None);
        assert_eq!(
            mac_clock_address(LinkKind::Wired, || None, || Some(MADE)),
            None,
            "a wired link with no address found must not take the made one"
        );
        for link in [LinkKind::Wireless, LinkKind::Absent, LinkKind::Unknown] {
            assert_eq!(
                mac_clock_address(link, unread, || Some(MADE)),
                Some(MADE),
                "{link:?}"
            );
            assert_eq!(mac_clock_address(link, unread, || None), None, "{link:?}");
            assert_eq!(
                mac_clock_address(link, || Some(CARD), || None),
                None,
                "{link:?}: the card's address must not stand in"
            );
        }
    }

    /// The defect of 2026-12-15: on macOS `getifaddrs` gave a placeholder
    /// for a USB Ethernet adapter's address, so the clock identity was
    /// made up anew on each run. And the rule for which address goes
    /// out: the card's own on a wired link only.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_macs_clock_address_is_lasting_and_the_cards_own_only_when_wired() {
        for (name, address) in interfaces() {
            let first = clock_card_address(address);
            assert!(first.is_some(), "{name} has no lasting clock address");
            assert_eq!(first, clock_card_address(address), "{name}");
            let card = hardware_address(address);
            if link_kind(address) == LinkKind::Wired {
                assert!(card.is_some(), "{name} has no hardware address");
                assert_eq!(first, card, "{name}");
            } else {
                assert_ne!(first, card, "{name}: the card's address must not go out");
                assert_eq!(first.unwrap()[0] & 0x03, 0x02, "{name}");
            }
        }
    }

    #[test]
    fn finds_the_hardware_address_of_a_network_card() {
        assert_eq!(hardware_address(Ipv4Addr::LOCALHOST), None);
        assert_eq!(hardware_address(Ipv4Addr::new(203, 0, 113, 77)), None);
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            // Tunnels have no hardware address; a card does, and two
            // cards never share one.
            let found: Vec<[u8; 6]> = interfaces()
                .iter()
                .filter_map(|(_, address)| hardware_address(*address))
                .collect();
            for (index, mac) in found.iter().enumerate() {
                assert_ne!(*mac, [0xff; 6]);
                assert_ne!(
                    *mac,
                    [2, 0, 0, 0, 0, 0],
                    "the placeholder for a hidden address"
                );
                assert!(!found[..index].contains(mac), "two cards share {mac:02x?}");
            }
        }
    }

    #[test]
    fn a_received_datagram_carries_a_believable_arrival_time() {
        let receiver = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let stamped = enable_rx_timestamps(&receiver);
        let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();

        let before = local_now_ns();
        sender
            .send_to(b"hello", receiver.local_addr().unwrap())
            .unwrap();
        // Read late on purpose: the stamp should say when it arrived, not
        // when it was read.
        std::thread::sleep(Duration::from_millis(30));
        let mut buf = [0u8; 16];
        let received = recv_timestamped(&receiver, &mut buf).unwrap();
        let after = local_now_ns();

        assert_eq!(&buf[..received.length], b"hello");
        assert!(received.arrival_ns >= before && received.arrival_ns <= after);
        assert_eq!(received.kernel_stamped, stamped);
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert!(stamped, "this system should stamp arrivals");
            let late_by = received.arrival_ns - before;
            assert!(late_by < 10_000_000, "stamp is {late_by} ns after sending");
        }
    }

    /// A read cut short by a signal, as one is when the program is told
    /// something (a handler without `SA_RESTART`, or any handler for a
    /// socket with a read timeout), is made again rather than failing.
    #[cfg(unix)]
    #[test]
    fn a_read_cut_short_by_a_signal_is_made_again() {
        extern "C" fn nothing(_: libc::c_int) {}
        // SAFETY: installs a handler that does nothing, without
        // SA_RESTART, for a signal nothing else in these tests uses.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = nothing as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
                0
            );
        }
        let receiver = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let to = receiver.local_addr().unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            // SAFETY: only reads this thread's own handle.
            tell.send(unsafe { libc::pthread_self() } as usize).unwrap();
            let mut buf = [0u8; 16];
            recv_timestamped(&receiver, &mut buf).map(|received| received.length)
        });
        let thread = told.recv().unwrap() as libc::pthread_t;
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: the thread is alive until it has read the datagram,
            // which is sent only after this.
            assert_eq!(unsafe { libc::pthread_kill(thread, libc::SIGUSR2) }, 0);
        }
        let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        sender.send_to(b"after", to).unwrap();
        assert_eq!(reader.join().unwrap().unwrap(), 5);
        assert!(is_interrupted(&io::Error::from(io::ErrorKind::Interrupted)));
        assert!(!is_interrupted(&io::Error::from(io::ErrorKind::TimedOut)));
    }

    /// Signals every 40 ms on a socket with a 300 ms read timeout and
    /// nothing to read: it still times out after 300 ms, not never.
    #[cfg(unix)]
    #[test]
    fn retries_after_a_signal_keep_to_the_timeout() {
        extern "C" fn nothing(_: libc::c_int) {}
        // SAFETY: as in `a_read_cut_short_by_a_signal_is_made_again`.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = nothing as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
                0
            );
        }
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        use std::sync::atomic::{AtomicBool, Ordering};
        let socket = std::sync::Arc::new(socket);
        let (tell, told) = std::sync::mpsc::channel();
        let (finished, result) = std::sync::mpsc::channel();
        let (may_exit, exit) = std::sync::mpsc::channel::<()>();
        let reading = socket.clone();
        let reader = std::thread::spawn(move || {
            // SAFETY: only reads this thread's own handle.
            tell.send(unsafe { libc::pthread_self() } as usize).unwrap();
            let began = std::time::Instant::now();
            let result = recv_timestamped(&reading, &mut [0u8; 16]);
            finished
                .send((result.map(|r| r.length), began.elapsed()))
                .unwrap();
            // Alive until no more signals can come its way.
            let _ = exit.recv();
        });
        let thread = told.recv().unwrap() as libc::pthread_t;
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let signalling = {
            let done = done.clone();
            std::thread::spawn(move || {
                for _ in 0..25 {
                    std::thread::sleep(Duration::from_millis(40));
                    if done.load(Ordering::Relaxed) {
                        return;
                    }
                    // SAFETY: the reader stays alive until this thread
                    // has been joined.
                    unsafe { libc::pthread_kill(thread, libc::SIGUSR2) };
                }
            })
        };
        let (result, took) = result.recv().unwrap();
        done.store(true, Ordering::Relaxed);
        signalling.join().unwrap();
        may_exit.send(()).unwrap();
        reader.join().unwrap();
        assert!(is_timeout(&result.unwrap_err()));
        assert!(
            took >= Duration::from_millis(290) && took < Duration::from_millis(600),
            "{took:?}"
        );
        assert_eq!(
            socket.read_timeout().unwrap(),
            Some(Duration::from_millis(300)),
            "the timeout is as it was"
        );
    }

    #[test]
    fn a_quiet_socket_times_out() {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let error = recv_timestamped(&socket, &mut [0u8; 16]).unwrap_err();
        assert!(is_timeout(&error));
    }

    // ---- source-specific joins (loopback only, groups of the tests' own)

    const OTHER_LOOPBACK: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

    /// A socket to send to a group from `from`, out of loopback, with a
    /// time to live of 0 (it cannot leave this machine). `None` where the
    /// system will not bind that address.
    fn loopback_sender(from: Ipv4Addr) -> Option<UdpSocket> {
        let socket = UdpSocket::bind((from, 0)).ok()?;
        let options = socket2::SockRef::from(&socket);
        options.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).ok()?;
        options.set_multicast_ttl_v4(0).ok()?;
        Some(socket)
    }

    /// What `socket` is told it may receive for `group` (Linux
    /// `IP_MSFILTER`): whether in include mode, and the sources.
    #[cfg(target_os = "linux")]
    fn source_filter_of(socket: &UdpSocket, group: Ipv4Addr) -> (bool, Vec<Ipv4Addr>) {
        use std::os::fd::AsRawFd;
        // struct ip_msfilter: multiaddr, interface, fmode, numsrc, slist[].
        const IP_MSFILTER: libc::c_int = 41;
        const MCAST_INCLUDE: u32 = 1;
        let mut words = [0u32; 4 + 8];
        words[0] = u32::from_ne_bytes(group.octets());
        words[1] = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
        // How many sources there is room for; the system says how many
        // there are (and fills in no more than there is room for).
        words[3] = 8;
        let mut length = std::mem::size_of_val(&words) as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                IP_MSFILTER,
                words.as_mut_ptr().cast(),
                &mut length,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        let sources = words[4..4 + words[3] as usize]
            .iter()
            .map(|word| Ipv4Addr::from(word.to_ne_bytes()))
            .collect();
        (words[2] == MCAST_INCLUDE, sources)
    }

    #[test]
    fn a_group_is_joined_for_its_source_not_for_any() {
        // Runs wherever the system accepts the join on loopback: the join
        // for a source is the one that was made, not the any-source one.
        let group = Ipv4Addr::new(239, 255, 83, 210);
        let (socket, how) =
            open_receiver_from(group, 0, Ipv4Addr::LOCALHOST, true, &[Ipv4Addr::LOCALHOST])
                .expect("a socket");
        if !how.source_specific {
            eprintln!("skipped: the system refused a source-specific join ({how:?})");
            return;
        }
        assert_eq!(how.warning, None);
        #[cfg(target_os = "linux")]
        assert_eq!(
            source_filter_of(&socket, group),
            (true, vec![Ipv4Addr::LOCALHOST]),
            "the system holds an include filter of the one source"
        );
        // The matching drop leaves it; there is nothing to leave twice.
        let handle = socket2::SockRef::from(&socket);
        leave_group(
            &handle,
            &group,
            &Ipv4Addr::LOCALHOST,
            &[Ipv4Addr::LOCALHOST],
            true,
        )
        .expect("left by the matching drop");
        assert!(leave_group(
            &handle,
            &group,
            &Ipv4Addr::LOCALHOST,
            &[Ipv4Addr::LOCALHOST],
            true
        )
        .is_err());
        // With no sources the join is the any-source one, as before.
        let (_any, how) = open_receiver_from(group, 0, Ipv4Addr::LOCALHOST, true, &[]).unwrap();
        assert_eq!((how.source_specific, how.warning), (false, None));
    }

    #[test]
    fn more_sources_than_can_be_joined_fall_back_to_any_source_and_say_so() {
        let group = Ipv4Addr::new(239, 255, 83, 211);
        let sources: Vec<Ipv4Addr> = (1..=MAX_SSM_SOURCES as u8 + 1)
            .map(|n| Ipv4Addr::new(198, 51, 100, n))
            .collect();
        let (_socket, how) =
            open_receiver_from(group, 0, Ipv4Addr::LOCALHOST, true, &sources).unwrap();
        assert!(!how.source_specific);
        let warning = how.warning.expect("a warning the caller can show");
        assert!(warning.contains("239.255.83.211"), "{warning}");
        assert!(warning.contains("any source"), "{warning}");
        assert!(warning.contains("after arrival"), "{warning}");
    }

    #[test]
    fn a_join_that_cannot_be_made_is_an_error_and_a_refused_source_is_said() {
        // 192.0.2.254 is no machine's address: the system refuses a join
        // on it, for a source as for any source, so the fallback fails
        // as well and the error is the join's.
        let group = Ipv4Addr::new(239, 255, 83, 212);
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        let refused = Ipv4Addr::new(192, 0, 2, 254);
        let result = join_group(&socket, &group, &refused, &[Ipv4Addr::LOCALHOST]);
        assert!(result.is_err(), "{result:?}");
        // A source the system refuses on a working interface: an address
        // that is not a unicast source (the group itself).
        let how = join_group(&socket, &group, &Ipv4Addr::LOCALHOST, &[group]);
        match how {
            Ok(how) if !how.source_specific => {
                assert!(how.warning.expect("said").contains("refused"));
            }
            // Some systems accept it: nothing to say then.
            Ok(_) => {}
            Err(error) => panic!("the any-source fallback failed: {error}"),
        }
    }

    #[test]
    fn only_the_joined_source_is_delivered_to_the_socket() {
        let group = Ipv4Addr::new(239, 255, 83, 213);
        let (socket, how) =
            open_receiver_from(group, 0, Ipv4Addr::LOCALHOST, true, &[Ipv4Addr::LOCALHOST])
                .unwrap();
        if !how.source_specific {
            eprintln!(
                "skipped: the system joined for any source ({:?})",
                how.warning
            );
            return;
        }
        let port = socket.local_addr().unwrap().port();
        socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let (Some(ours), Some(other)) = (
            loopback_sender(Ipv4Addr::LOCALHOST),
            loopback_sender(OTHER_LOOPBACK),
        ) else {
            eprintln!("skipped: no second loopback address here");
            return;
        };
        let mut seen = Vec::new();
        let mut buf = [0u8; 8];
        for n in 0..5u8 {
            ours.send_to(&[n], (group, port)).unwrap();
            other.send_to(&[100 + n], (group, port)).unwrap();
        }
        while let Ok((length, from)) = socket.recv_from(&mut buf) {
            seen.push((from.ip(), buf[..length].to_vec()));
        }
        if !seen.iter().any(|(from, _)| *from == Ipv4Addr::LOCALHOST) {
            eprintln!("skipped: multicast sent on loopback is not heard here");
            return;
        }
        let from_other = seen
            .iter()
            .filter(|(from, _)| *from == OTHER_LOOPBACK)
            .count();
        // Measured on Linux: the kernel filters by source, so the socket
        // is not given the other source's packets at all. Elsewhere this
        // says what the system did, and fails nothing: the check after
        // arrival is what the session relies on there.
        if cfg!(target_os = "linux") {
            assert_eq!(from_other, 0, "the kernel delivered {seen:?}");
        } else if from_other > 0 {
            eprintln!("this system delivers {from_other} packets of the other source on loopback");
        }
    }

    /// A socket held to the loopback interface reads back that
    /// interface's index (network byte order) from `IP_UNICAST_IF`; the
    /// loopback interface is found from 127.0.0.1 and from another
    /// address of 127.0.0.0/8; its subnet broadcast address is
    /// 127.255.255.255.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_is_held_to_the_loopback_interface() {
        use std::os::fd::AsRawFd;
        let index = interface_index(Ipv4Addr::LOCALHOST).expect("loopback has an index");
        assert_eq!(interface_index(Ipv4Addr::new(127, 0, 0, 2)), Some(index));
        assert_eq!(
            subnet_broadcast(Ipv4Addr::LOCALHOST),
            Some(Ipv4Addr::new(127, 255, 255, 255))
        );
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        hold_unicast_to_interface(&socket, index).unwrap();
        let mut value: libc::c_int = 0;
        let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: a live socket, and `value` and `length` are the int and
        // its size the option reads into.
        let done = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_UNICAST_IF,
                (&mut value as *mut libc::c_int).cast(),
                &mut length,
            )
        };
        assert_eq!(done, 0, "{}", io::Error::last_os_error());
        assert_eq!(u32::from_be(value as u32), index);
    }

    // ---- arrivals told apart by interface (loopback only)

    #[test]
    #[cfg(target_os = "linux")]
    fn a_socket_with_multicast_all_off_hears_only_the_groups_it_joined() {
        // Two sockets on one port, each joining its own group: with
        // IP_MULTICAST_ALL on (the system's default), each would be given
        // what was sent to either group.
        let (joined, other) = (
            Ipv4Addr::new(239, 255, 83, 220),
            Ipv4Addr::new(239, 255, 83, 221),
        );
        let first = open_receiver(joined, 0, Ipv4Addr::LOCALHOST, false).expect("a socket");
        let port = first.local_addr().unwrap().port();
        let _second = open_receiver(other, port, Ipv4Addr::LOCALHOST, false).expect("a socket");
        let sender = loopback_sender(Ipv4Addr::LOCALHOST).expect("a loopback sender");
        sender.send_to(b"other", (other, port)).unwrap();
        sender.send_to(b"joined", (joined, port)).unwrap();
        let mut buf = [0u8; 16];
        let (received, _) = recv_addressed(&first, &mut buf).expect("the joined group's");
        assert_eq!(&buf[..received.length], b"joined");
        first
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert!(
            recv_addressed(&first, &mut buf).is_err(),
            "heard another group's"
        );
    }

    /// Held to an interface and let go of it with no rights, a socket keeps
    /// its port, also one the system chose, and its group.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_socket_is_held_to_an_interface_and_let_go_of_it() {
        let group = Ipv4Addr::new(239, 255, 83, 224);
        let index = interface_index(Ipv4Addr::LOCALHOST).expect("loopback");
        for bind_group in [false, true] {
            let socket = open_receiver(group, 0, Ipv4Addr::LOCALHOST, bind_group).unwrap();
            let bound_to = socket.local_addr().unwrap();
            let sender = loopback_sender(Ipv4Addr::LOCALHOST).expect("a loopback sender");
            let hears = || {
                let to = (group, bound_to.port());
                sender.send_to(b"here", to).unwrap();
                recv_addressed(&socket, &mut [0; 16]).is_ok()
            };
            let options = socket2::SockRef::from(&socket);
            assert_eq!(held_to_interface(&options), None);
            if !hold_to_interface(&options, index) {
                eprintln!("not allowed here (before Linux 5.7): skipped");
                return;
            }
            assert_eq!(held_to_interface(&options), Some(index));
            assert!(hears(), "held");
            // To another: an index no interface has.
            assert!(hold_to_interface(&options, 1 << 30));
            assert!(!hears(), "held to another interface");
            let_go_of_interface(&options);
            assert_eq!(held_to_interface(&options), None);
            assert_eq!(socket.local_addr().unwrap(), bound_to);
            assert!(hears(), "let go");
        }
    }

    /// Whether a socket held to an interface has a port there is told, also
    /// of many, and not of one held to none, to another or on an address.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_port_held_on_an_interface_is_told() {
        let index = interface_index(Ipv4Addr::LOCALHOST).expect("loopback");
        let bound = |address, port| {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
            socket.set_reuse_address(true).unwrap();
            socket
                .bind(&SockAddr::from(SocketAddrV4::new(address, port)))
                .unwrap();
            socket
        };
        let first = bound(Ipv4Addr::UNSPECIFIED, 0);
        let port = first.local_addr().unwrap().as_socket().unwrap().port();
        let Some(held) = port_held_on(port, index) else {
            eprintln!("the system does not list its sockets here: skipped");
            return;
        };
        assert!(!held, "held to none");
        let on_an_address = bound(Ipv4Addr::LOCALHOST, port);
        if !hold_to_interface(&on_an_address, index) {
            eprintln!("not allowed here (before Linux 5.7): skipped");
            return;
        }
        assert_eq!(port_held_on(port, index), Some(false), "on an address");
        let many: Vec<_> = (0..700)
            .map(|_| bound(Ipv4Addr::UNSPECIFIED, port))
            .collect();
        assert!(hold_to_interface(&many[0], index));
        assert_eq!(port_held_on(port, index), Some(true));
        assert_eq!(port_held_on(port, index + 1), Some(false));
        let_go_of_interface(&many[0]);
        assert_eq!(port_held_on(port, index), Some(false), "let go");
    }

    /// Of one holder of an address nothing is asked; a socket says where it
    /// joined.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_interface_a_group_was_joined_on_is_told() {
        let lo = Ipv4Addr::LOCALHOST;
        let index = interface_index(lo).expect("loopback");
        assert_eq!(interface_taken(lo, &[]), None);
        assert_eq!(interface_taken(lo, &[4_000]), Some(4_000));
        assert_eq!(interface_taken(lo, &[4_000, index]), Some(index));
        let group = Ipv4Addr::new(239, 255, 83, 225);
        let socket: Socket = open_receiver(group, 0, lo, true).unwrap().into();
        assert!(joined_on(&socket, &group, index));
        socket.leave_multicast_v4(&group, &lo).unwrap();
        assert!(!joined_on(&socket, &group, index));
        assert!(!joined_on(&socket, &group, index), "not left joined");
    }

    /// A group's port held by a program that shares it by SO_REUSEPORT
    /// alone, or by both options, is shared with it.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_groups_port_is_shared_with_every_program_that_shares_it() {
        let group = Ipv4Addr::new(239, 255, 83, 223);
        for reuse_address in [false, true] {
            let theirs = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
            theirs.set_reuse_address(reuse_address).unwrap();
            theirs.set_reuse_port(true).unwrap();
            theirs
                .bind(&SockAddr::from(SocketAddrV4::new(group, 0)))
                .unwrap();
            let port = theirs
                .local_addr()
                .unwrap()
                .as_socket_ipv4()
                .unwrap()
                .port();
            open_receiver(group, port, Ipv4Addr::LOCALHOST, true)
                .unwrap_or_else(|e| panic!("reuse_address {reuse_address}: {e}"));
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn an_arrival_says_the_interface_it_came_in_on() {
        let group = Ipv4Addr::new(239, 255, 83, 222);
        let socket = open_receiver(group, 0, Ipv4Addr::LOCALHOST, false).expect("a socket");
        assert!(enable_destination_address(&socket));
        let port = socket.local_addr().unwrap().port();
        let (index, mask) = interface_index_and_netmask(Ipv4Addr::LOCALHOST).expect("loopback");
        assert!(index > 0);
        assert_eq!(mask, Ipv4Addr::new(255, 0, 0, 0));
        let sender = loopback_sender(Ipv4Addr::LOCALHOST).expect("a loopback sender");
        sender.send_to(b"here", (group, port)).unwrap();
        let mut buf = [0u8; 16];
        let (received, addressing, on) = recv_addressed_on(&socket, &mut buf).expect("it");
        assert_eq!(&buf[..received.length], b"here");
        assert_eq!(addressing.destination, Some(group));
        assert_eq!(on, Some(index));
    }

    #[test]
    fn a_wait_on_sockets_says_which_has_a_datagram_or_that_none_came() {
        let bind = || UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (first, second, sender) = (bind(), bind(), bind());
        let sockets = [&first, &second];
        // Nothing sent: the time runs out.
        let began = std::time::Instant::now();
        assert_eq!(
            wait_readable(&sockets, Duration::from_millis(20)).unwrap(),
            None
        );
        // With margin: a poll can wake a little early on a coarse system timer.
        assert!(began.elapsed() >= Duration::from_millis(10));
        // A datagram on the second: that one is said, and left to read.
        sender
            .send_to(b"leg", second.local_addr().unwrap())
            .unwrap();
        assert_eq!(
            wait_readable(&sockets, Duration::from_secs(5)).unwrap(),
            Some(1)
        );
        let mut buf = [0u8; 8];
        assert_eq!(second.recv(&mut buf).unwrap(), 3);
        // None, or more than a stream has legs, is refused.
        let refused =
            |sockets: &[&UdpSocket]| wait_readable(sockets, Duration::ZERO).unwrap_err().kind();
        assert_eq!(refused(&[]), io::ErrorKind::InvalidInput);
        assert_eq!(
            refused(&[&first; MAX_WAITED + 1]),
            io::ErrorKind::InvalidInput
        );
    }
}
