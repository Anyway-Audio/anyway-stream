// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Linux's side of the clock tools: the PHC read against the system
//! clock, the system clock steered, a pin set to external timestamps and
//! their events read, and the programs that already steer a clock found.
//!
//! Written from `linux/ptp_clock.h`, `linux/timex.h` and
//! Documentation/driver-api/ptp.rst. The card's clock itself is opened and
//! steered by [`crate::timestamping`]'s `Phc`.

use std::io;
use std::os::fd::RawFd;
use std::time::Duration;

use super::ptp_sys::KernelSync;
use super::sys::{best_of, Method, Reading};
use super::utc_offset::Leap;

/// `ptp_extts_request.flags` (linux/ptp_clock.h).
pub const PTP_ENABLE_FEATURE: u32 = 1 << 0;
/// See [`PTP_ENABLE_FEATURE`].
pub const PTP_RISING_EDGE: u32 = 1 << 1;
/// See [`PTP_ENABLE_FEATURE`].
pub const PTP_FALLING_EDGE: u32 = 1 << 2;
/// See [`PTP_ENABLE_FEATURE`].
pub const PTP_STRICT_FLAGS: u32 = 1 << 3;
/// `PTP_PF_EXTTS`: a pin's function, external timestamps.
pub const PTP_PF_EXTTS: u32 = 1;

const PTP_CLK_MAGIC: u32 = b'=' as u32;
/// `PTP_MASK_CLEAR_ALL` (Linux 6.7 on): this reader takes no channel's
/// events.
const PTP_MASK_CLEAR_ALL: libc::Ioctl = libc::_IO(PTP_CLK_MAGIC, 19);
/// `PTP_MASK_EN_SINGLE` (Linux 6.7 on): this reader takes one channel's.
const PTP_MASK_EN_SINGLE: libc::Ioctl = libc::_IOW::<libc::c_uint>(PTP_CLK_MAGIC, 20);

/// The largest `n_samples` of `PTP_SYS_OFFSET_EXTENDED` and
/// `PTP_SYS_OFFSET` (`PTP_MAX_SAMPLES`).
pub const MAX_SAMPLES: usize = 25;

fn ioctl<T>(fd: RawFd, request: libc::Ioctl, arg: &mut T) -> io::Result<()> {
    // SAFETY: `arg` is the structure the request names, valid for the
    // kernel to read and write.
    let r = unsafe { libc::ioctl(fd, request as _, arg as *mut T) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn time_ns(t: libc::ptp_clock_time) -> i64 {
    t.sec
        .saturating_mul(1_000_000_000)
        .saturating_add(i64::from(t.nsec))
}

/// What a PHC offers (`PTP_CLOCK_GETCAPS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Largest frequency adjustment, ppb.
    pub max_adj_ppb: i32,
    /// External timestamp channels.
    pub n_ext_ts: i32,
    /// Programmable pins.
    pub n_pins: i32,
    /// Whether `PTP_SYS_OFFSET_PRECISE` is offered.
    pub cross_timestamping: bool,
}

/// Reads a PHC's capabilities.
pub fn caps(fd: RawFd) -> io::Result<Caps> {
    // SAFETY: all-zero is a valid ptp_clock_caps.
    let mut c: libc::ptp_clock_caps = unsafe { std::mem::zeroed() };
    ioctl(fd, libc::PTP_CLOCK_GETCAPS, &mut c)?;
    Ok(Caps {
        max_adj_ppb: c.max_adj,
        n_ext_ts: c.n_ext_ts,
        n_pins: c.n_pins,
        cross_timestamping: c.cross_timestamping != 0,
    })
}

/// Reads a PHC against `CLOCK_REALTIME`, by the best method it offers:
/// `PTP_SYS_OFFSET_PRECISE`, else the narrowest of `samples`
/// `PTP_SYS_OFFSET_EXTENDED` brackets, else of `PTP_SYS_OFFSET`'s. What
/// fails once is not tried again.
#[derive(Debug)]
pub struct RealtimeReader {
    fd: RawFd,
    samples: usize,
    precise: bool,
    extended: bool,
}

impl RealtimeReader {
    /// A reader of the clock open as `fd`, taking the best of `samples`
    /// (1 to [`MAX_SAMPLES`]). `fd` must stay open while it is used.
    pub fn new(fd: RawFd, samples: usize) -> Self {
        RealtimeReader {
            fd,
            samples: samples.clamp(1, MAX_SAMPLES),
            precise: true,
            extended: true,
        }
    }

    /// Only the method named (for a comparison that must use one).
    pub fn only(mut self, method: Method) -> Self {
        self.precise = method == Method::Precise;
        self.extended = method == Method::Extended;
        self
    }

    /// One reading.
    pub fn read(&mut self) -> io::Result<Reading> {
        if self.precise {
            match self.read_precise() {
                Ok(r) => return Ok(r),
                Err(_) => self.precise = false,
            }
        }
        if self.extended {
            match self.read_extended() {
                Ok(r) => return Ok(r),
                Err(_) => self.extended = false,
            }
        }
        self.read_basic()
    }

    fn read_precise(&self) -> io::Result<Reading> {
        // SAFETY: all-zero is valid.
        let mut o: libc::ptp_sys_offset_precise = unsafe { std::mem::zeroed() };
        ioctl(self.fd, libc::PTP_SYS_OFFSET_PRECISE, &mut o)?;
        Ok(Reading {
            sys_ns: time_ns(o.sys_realtime),
            phc_ns: time_ns(o.device),
            window_ns: 0,
            method: Method::Precise,
        })
    }

    fn read_extended(&self) -> io::Result<Reading> {
        // SAFETY: all-zero is valid; clockid 0 is CLOCK_REALTIME, which
        // kernels before the field existed read too.
        let mut o: libc::ptp_sys_offset_extended = unsafe { std::mem::zeroed() };
        o.n_samples = self.samples as _;
        o.clockid = libc::CLOCK_REALTIME as _;
        ioctl(self.fd, libc::PTP_SYS_OFFSET_EXTENDED, &mut o)?;
        let brackets: Vec<(i64, i64, i64)> = o.ts[..self.samples]
            .iter()
            .map(|[b, p, a]| (time_ns(*b), time_ns(*p), time_ns(*a)))
            .collect();
        best_of(&brackets, Method::Extended).ok_or_else(|| io::Error::other("no reading in order"))
    }

    fn read_basic(&self) -> io::Result<Reading> {
        // SAFETY: all-zero is valid.
        let mut o: libc::ptp_sys_offset = unsafe { std::mem::zeroed() };
        o.n_samples = self.samples as _;
        ioctl(self.fd, libc::PTP_SYS_OFFSET, &mut o)?;
        // System, PHC, system, PHC, ..., system.
        let brackets: Vec<(i64, i64, i64)> = (0..self.samples)
            .map(|i| {
                (
                    time_ns(o.ts[2 * i]),
                    time_ns(o.ts[2 * i + 1]),
                    time_ns(o.ts[2 * i + 2]),
                )
            })
            .collect();
        best_of(&brackets, Method::Basic).ok_or_else(|| io::Error::other("no reading in order"))
    }
}

/// The system clock, `CLOCK_REALTIME`, steered through `clock_adjtime`
/// (needs `CAP_SYS_TIME` to change it).
#[derive(Debug, Default)]
pub struct SystemClock;

/// The kernel's largest frequency adjustment of the system clock through
/// `ADJ_FREQUENCY`: 500 ppm (`MAXFREQ`).
pub const SYSTEM_MAX_PPB: f64 = 500_000.0;

impl SystemClock {
    fn adjtime(timex: &mut libc::timex) -> io::Result<libc::c_int> {
        // SAFETY: `timex` is a valid timex for the kernel to read and fill.
        let r = unsafe { libc::clock_adjtime(libc::CLOCK_REALTIME, timex) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(r)
    }

    fn read() -> io::Result<libc::timex> {
        // SAFETY: an all-zero timex (modes 0) only reads.
        let mut t: libc::timex = unsafe { std::mem::zeroed() };
        Self::adjtime(&mut t)?;
        Ok(t)
    }

    /// The frequency adjustment now, ppb.
    pub fn frequency_ppb(&self) -> io::Result<f64> {
        // Scaled ppm: ppm with a 16-bit fraction.
        #[allow(clippy::unnecessary_cast)]
        Ok(Self::read()?.freq as f64 / 65.536)
    }

    /// Sets it, ppb (held to ±500 ppm).
    pub fn set_frequency_ppb(&self, ppb: f64) -> io::Result<()> {
        // SAFETY: as above.
        let mut t: libc::timex = unsafe { std::mem::zeroed() };
        t.modes = libc::ADJ_FREQUENCY;
        t.freq = (ppb.clamp(-SYSTEM_MAX_PPB, SYSTEM_MAX_PPB) * 65.536).round() as _;
        Self::adjtime(&mut t).map(drop)
    }

    /// Steps it by `by_ns`.
    pub fn step_ns(&self, by_ns: i64) -> io::Result<()> {
        // SAFETY: as above.
        let mut t: libc::timex = unsafe { std::mem::zeroed() };
        t.modes = libc::ADJ_SETOFFSET | libc::ADJ_NANO;
        t.time.tv_sec = by_ns.div_euclid(1_000_000_000) as _;
        // With ADJ_NANO the field holds nanoseconds, 0 to 1e9.
        t.time.tv_usec = by_ns.rem_euclid(1_000_000_000) as _;
        Self::adjtime(&mut t).map(drop)
    }

    /// Takes the clock over from the kernel's own discipline: cancels an
    /// offset still being slewed (`ADJ_OFFSET` 0) and turns off the
    /// kernel's PLL and FLL (`STA_PLL`, `STA_FLL`, `STA_PPSFREQ`,
    /// `STA_PPSTIME`), which an NTP daemon may have left on, so that only
    /// the frequency set here moves the clock. A leap second armed
    /// (`STA_INS`, `STA_DEL`) is cleared too, as stale (the leap table
    /// arms its own, [`SystemClock::set_leap`]), unless `keep_leap`: run
    /// alongside another program, the bit may be that program's.
    ///
    /// The offset is cancelled with `STA_PLL` on, in a call of its own
    /// before the status is changed: the kernel takes a new `ADJ_OFFSET`
    /// only while its PLL is on, so with the PLL already off a slew an
    /// NTP daemon left (systemd-timesyncd uses the kernel's PLL) would go
    /// on moving the clock, at up to 500 ppm, for minutes after the start.
    /// The two calls are [`take_over_calls`]. Returns the offset that was
    /// still being slewed, ns.
    pub fn take_over(&self, keep_leap: bool) -> io::Result<i64> {
        let now = Self::read()?;
        let left = pending_offset_ns(&now);
        for mut t in take_over_calls(now.status, keep_leap) {
            Self::adjtime(&mut t)?;
        }
        Ok(left)
    }

    /// Tells the kernel whether its clock is synchronised, with what
    /// errors, and TAI − UTC when the leader vouches for it
    /// ([`kernel_sync_call`]). To be called at every update: the kernel
    /// lets `maxerror` grow by 500 ppm by itself, sets `STA_UNSYNC` when
    /// it passes 16 s, and sets it at every step of the clock.
    pub fn set_sync(&self, sync: KernelSync) -> io::Result<()> {
        let now = Self::read()?;
        #[allow(clippy::unnecessary_cast)]
        let mut t = kernel_sync_call(now.status, now.tai as i32, sync);
        Self::adjtime(&mut t).map(drop)
    }

    /// The offset the kernel is still slewing now, ns.
    pub fn pending_offset_ns(&self) -> io::Result<i64> {
        Ok(pending_offset_ns(&Self::read()?))
    }

    /// Arms the kernel for the leap second due at the next UTC midnight
    /// (or disarms it): the kernel then inserts or deletes the second in
    /// the system clock itself, at the moment.
    pub fn set_leap(&self, leap: Leap) -> io::Result<()> {
        let now = Self::read()?;
        let status = leap_status(now.status, leap);
        if status == now.status {
            return Ok(());
        }
        // SAFETY: as above.
        let mut t: libc::timex = unsafe { std::mem::zeroed() };
        t.modes = libc::ADJ_STATUS;
        t.status = status;
        Self::adjtime(&mut t).map(drop)
    }

    /// The kernel's TAI − UTC (`tai`), 0 when nothing has set it.
    pub fn kernel_tai(&self) -> io::Result<i32> {
        #[allow(clippy::unnecessary_cast)]
        Ok(Self::read()?.tai as i32)
    }
}

/// The two `clock_adjtime` calls that take the clock over from kernel
/// status `status`, in the order they are made: the offset cancelled
/// with the PLL on (`ADJ_STATUS | ADJ_OFFSET`, `STA_PLL` set, offset 0),
/// then the status alone, [`taken_over_status`]. See
/// [`SystemClock::take_over`].
pub fn take_over_calls(status: libc::c_int, keep_leap: bool) -> [libc::timex; 2] {
    // SAFETY: an all-zero timex is valid.
    let mut cancel: libc::timex = unsafe { std::mem::zeroed() };
    cancel.modes = libc::ADJ_STATUS | libc::ADJ_OFFSET;
    cancel.status = status | libc::STA_PLL;
    cancel.offset = 0;
    // SAFETY: as above.
    let mut off: libc::timex = unsafe { std::mem::zeroed() };
    off.modes = libc::ADJ_STATUS;
    off.status = taken_over_status(status, keep_leap);
    [cancel, off]
}

/// The error the kernel itself gives an unsynchronised clock, µs
/// (`NTP_PHASE_LIMIT`, 16 s: adjtimex(2)).
pub const UNSYNC_ERROR_US: i64 = 16_000_000;

/// The adjtimex call that tells the kernel `sync`, with `status` and
/// `tai` as the kernel has them now. Synchronised: `STA_UNSYNC` clear,
/// `esterror` and `maxerror` as given (µs), and TAI − UTC set
/// (`ADJ_TAI`) when one is given that differs from the kernel's.
/// Unsynchronised: `STA_UNSYNC` set and both errors 16 s, as the kernel
/// has them before anything has set its clock; TAI − UTC is left alone.
/// No other status bit changes.
pub fn kernel_sync_call(status: libc::c_int, tai: i32, sync: KernelSync) -> libc::timex {
    // SAFETY: an all-zero timex is valid.
    let mut t: libc::timex = unsafe { std::mem::zeroed() };
    t.modes = libc::ADJ_STATUS | libc::ADJ_MAXERROR | libc::ADJ_ESTERROR;
    match sync {
        KernelSync::Unsynchronised => {
            t.status = status | libc::STA_UNSYNC;
            t.esterror = UNSYNC_ERROR_US as _;
            t.maxerror = UNSYNC_ERROR_US as _;
        }
        KernelSync::Synchronised {
            est_error_us,
            max_error_us,
            tai_offset,
        } => {
            t.status = status & !libc::STA_UNSYNC;
            t.esterror = est_error_us.clamp(0, UNSYNC_ERROR_US) as _;
            t.maxerror = max_error_us.clamp(0, UNSYNC_ERROR_US) as _;
            if let Some(seconds) = tai_offset.filter(|s| *s != tai && *s > 0) {
                // With ADJ_TAI the figure travels in `constant`.
                t.modes |= libc::ADJ_TAI;
                t.constant = seconds as _;
            }
        }
    }
    t
}

/// A timex's offset in ns (it is in µs unless `STA_NANO`).
#[allow(clippy::unnecessary_cast)]
fn pending_offset_ns(t: &libc::timex) -> i64 {
    let offset = t.offset as i64;
    if t.status & libc::STA_NANO != 0 {
        offset
    } else {
        offset.saturating_mul(1000)
    }
}

/// The kernel status bits once taken over: see [`SystemClock::take_over`].
pub fn taken_over_status(status: libc::c_int, keep_leap: bool) -> libc::c_int {
    let leap = if keep_leap {
        0
    } else {
        libc::STA_INS | libc::STA_DEL
    };
    status & !(libc::STA_PLL | libc::STA_FLL | libc::STA_PPSFREQ | libc::STA_PPSTIME | leap)
}

/// The kernel status bits with `leap` armed and nothing else changed.
pub fn leap_status(status: libc::c_int, leap: Leap) -> libc::c_int {
    let rest = status & !(libc::STA_INS | libc::STA_DEL);
    match leap {
        Leap::None => rest,
        Leap::Insert => rest | libc::STA_INS,
        Leap::Delete => rest | libc::STA_DEL,
    }
}

/// A program already steering a clock, found by name in `/proc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Steerer {
    /// Its process id.
    pub pid: u32,
    /// Its name (`/proc/PID/comm`, at most 15 characters).
    pub name: String,
}

/// Programs that steer the system clock: NTP daemons (chronyd but with
/// `-x`, which leaves the clock alone), linuxptp's (phc2sys, timemaster,
/// and ptp4l with `-S`, software timestamps, where the system clock is
/// its port's clock; a ptp4l on hardware timestamps steers its card's
/// clock, not this one, and is phc2sys's usual partner), and another
/// `anyway phc sys` or `anyway ptp sys` (not observing).
///
/// Not found: a ptp4l whose configuration file, not its command line,
/// asks for software timestamps; a hypervisor's guest agent that sets
/// the clock (Hyper-V's `hv_utils` time sync, in the kernel, VMware's
/// `vmtoolsd`, QEMU's `qemu-ga` when asked); a program in another PID
/// namespace (outside this container).
///
/// Each entry is a program's name (`/proc/PID/comm`), then words that
/// must follow in its arguments, in order, and words after `!` that
/// must not be there; see [`is_steerer`].
pub const SYSTEM_CLOCK_STEERERS: &[&str] = &[
    "chronyd !-x",
    "ntpd",
    "ntpsec",
    "openntpd",
    "systemd-timesyn",
    "timemaster",
    "phc2sys",
    "ptp4l -S",
    "anyway phc sys",
    "anyway ptp sys",
];

/// Programs that may steer a PHC: linuxptp's (ptp4l steers its card's
/// clock when it follows a grandmaster, phc2sys can steer one from
/// another, ts2phc from a pulse, timemaster runs them), and another
/// `anyway phc gnss` that is not only observing, the service of `anyway ptp
/// audio`, and an `anyway` that follows PTP with `--ptp-steer-card-clock`.
/// Some of them may not be steering this PHC: `--alongside` is for then.
pub const PHC_STEERERS: &[&str] = &[
    "ts2phc",
    "ptp4l",
    "phc2sys",
    "timemaster",
    "anyway phc gnss",
    "anyway ptp audio run",
    "anyway --ptp-steer-card-clock",
];

/// The one-letter options of `comm` that take a value, which may be
/// written against them (`-fS` is `-f S`: a configuration file named
/// `S`, not `-S`). From each program's manual page; a program not listed
/// is taken to have none.
fn options_with_a_value(comm: &str) -> &'static str {
    match comm {
        // ptp4l(8): -f config, -i interface, -p phc-device, -l level.
        "ptp4l" => "filp",
        // chronyd(8): -f file, -l file, -L level, -F level, -P priority,
        // -t timeout, -u user.
        "chronyd" => "flLFPtu",
        _ => "",
    }
}

/// Whether argument `arg` is `word`: the same, or, for a one-letter
/// option (`-S`), a cluster of one-letter options that holds it (`-mS`)
/// before any option of `with_value` (those that take a value: what
/// follows one in a cluster is its value, not more options).
fn arg_is(arg: &str, word: &str, with_value: &str) -> bool {
    if arg == word {
        return true;
    }
    let (Some(letter), Some(cluster)) = (word.strip_prefix('-'), arg.strip_prefix('-')) else {
        return false;
    };
    if letter.len() != 1 || cluster.starts_with('-') || cluster.len() < 2 {
        return false;
    }
    let options = match cluster.find(|c| with_value.contains(c)) {
        Some(at) => &cluster[..at],
        None if cluster.chars().all(|c| c.is_ascii_alphabetic()) => cluster,
        None => return false,
    };
    options.chars().all(|c| c.is_ascii_alphabetic()) && options.contains(letter)
}

/// The name an entry is shown by: its words less those after `!`.
pub fn entry_name(entry: &str) -> String {
    entry
        .split(' ')
        .filter(|w| !w.starts_with('!'))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a process (its `comm` and arguments, the program first) is
/// the one `entry` names: the name, then each further word of the entry
/// among the arguments, in that order, and none of the words after `!`.
/// An `anyway` run with `--observe` steers nothing and is not one.
pub fn is_steerer(entry: &str, comm: &str, args: &[&str]) -> bool {
    let mut words = entry.split(' ');
    if words.next() != Some(comm) {
        return false;
    }
    let (not, rest): (Vec<&str>, Vec<&str>) = words.partition(|w| w.starts_with('!'));
    let with_value = options_with_a_value(comm);
    let given = || args.iter().skip(1);
    if not
        .iter()
        .any(|w| given().any(|a| arg_is(a, &w[1..], with_value)))
    {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    if comm == "anyway" && args.contains(&"--observe") {
        return false;
    }
    let mut at = given();
    rest.iter().all(|w| at.any(|a| arg_is(a, w, with_value)))
}

/// The running programs `entries` name (other than this process), of root,
/// of the program's own user or of this one; see [`is_steerer`]. Another
/// user's is passed over: it has no right to a clock, and its name proves
/// nothing. Nothing found when it cannot look: see
/// [`look_for_steerers`] for why.
pub fn steerers(entries: &[&str]) -> Vec<Steerer> {
    look_for_steerers(entries).0
}

/// [`steerers`], and why the answer may be incomplete, if it may: `/proc`
/// unreadable, or hiding other users' processes (mounted `hidepid`).
pub fn look_for_steerers(entries: &[&str]) -> (Vec<Steerer>, Option<String>) {
    look_for_steerers_in(std::path::Path::new("/proc"), entries)
}

/// Whether a program of one of these `names` runs here, whoever started it.
/// Good for a sentence and for nothing else: any user can call a program so.
pub fn runs_by_name(names: &[&str]) -> bool {
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter(|entry| process_number(entry).is_some_and(|pid| pid != std::process::id()))
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("comm")).ok())
        .any(|comm| names.contains(&comm.trim_end()))
}

/// The arguments of process `pid`, the program first, as far as 64 KiB go.
/// Only of one that [`steerers`] gave: reading another user's may wait for as
/// long as that user likes.
pub fn arguments(pid: u32) -> Vec<String> {
    let line = arguments_in(&std::path::Path::new("/proc").join(pid.to_string()));
    let line = String::from_utf8_lossy(&line).into_owned();
    let all = line.split('\0').filter(|a| !a.is_empty());
    all.map(str::to_string).collect()
}

fn arguments_in(process: &std::path::Path) -> Vec<u8> {
    let mut line = Vec::new();
    if let Ok(file) = std::fs::File::open(process.join("cmdline")) {
        let _ = io::Read::read_to_end(&mut io::Read::take(file, 64 * 1024), &mut line);
    }
    line
}

fn process_number(entry: &std::fs::DirEntry) -> Option<u32> {
    entry.file_name().to_str()?.parse().ok()
}

/// The user that the program `comm` changes to once it runs, where it does.
fn own_users(comm: &str) -> &'static [&'static str] {
    match comm {
        "chronyd" => &["chrony", "_chrony"],
        "ntpd" | "ntpsec" | "openntpd" => &["ntp", "ntpsec", "openntpd", "_ntp", "_openntpd"],
        "systemd-timesyn" => &["systemd-timesync"],
        _ => &[],
    }
}

/// The number of the user called `name`.
fn user_number(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: all-zero is a valid passwd; getpwnam_r fills it, with what it
    // points to in `room`, both of which live until the number is copied.
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let mut room = [0 as libc::c_char; 4096];
        let mut found = std::ptr::null_mut();
        libc::getpwnam_r(
            name.as_ptr(),
            &mut entry,
            room.as_mut_ptr(),
            room.len(),
            &mut found,
        );
        (!found.is_null()).then_some(entry.pw_uid)
    }
}

/// Whether the process in the folder `process`, which calls itself `comm`, is
/// one of the system's own: root's, or of the user that this program is known
/// to change to; or this user's. A name proves nothing: any user can start a
/// program called `chronyd`, which steers no clock.
///
/// Its real, effective and saved user must all be so. A program that every
/// user may start with root's rights (`su`) keeps the real one of who did, and
/// one that does not (`sudo` while it asks) is known by its file where this
/// program may look at that, which root may.
fn is_the_systems(process: &std::path::Path, comm: &str) -> bool {
    let Ok(status) = std::fs::read_to_string(process.join("status")) else {
        return false;
    };
    let line = status.lines().find_map(|line| line.strip_prefix("Uid:"));
    let users: Vec<u32> = line
        .unwrap_or("")
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect();
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let known = |user: &u32| {
        [0, me].contains(user)
            || own_users(comm)
                .iter()
                .any(|name| user_number(name) == Some(*user))
    };
    if users.len() != 4 || !users.iter().all(known) {
        return false;
    }
    let borrowed = std::fs::metadata(process.join("exe")).is_ok_and(|program| {
        use std::os::unix::fs::MetadataExt;
        program.mode() & libc::S_ISUID != 0
    });
    !borrowed
}

/// [`look_for_steerers`] in `proc`, a directory laid out as `/proc` is.
fn look_for_steerers_in(
    proc: &std::path::Path,
    entries: &[&str],
) -> (Vec<Steerer>, Option<String>) {
    let own = std::process::id();
    let dir = match std::fs::read_dir(proc) {
        Ok(dir) => dir,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!(
                    "could not read /proc ({e}): no other program steering the clock could be \
                     looked for"
                )),
            )
        }
    };
    let mut found = Vec::new();
    let mut saw_init = false;
    for entry in dir.flatten() {
        let Some(pid) = process_number(&entry) else {
            continue;
        };
        if pid == own {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        saw_init |= pid == 1;
        let name = comm.trim_end();
        let of_that_name = |e: &&str| e.split(' ').next() == Some(name);
        // Whose it is comes first: the system reads the arguments out of the
        // process itself, which can keep the reader waiting.
        if !entries.iter().any(of_that_name) || !is_the_systems(&entry.path(), name) {
            continue;
        }
        let cmdline = if entries.iter().any(|e| of_that_name(&e) && e.contains(' ')) {
            arguments_in(&entry.path())
        } else {
            Vec::new()
        };
        let cmdline = String::from_utf8_lossy(&cmdline);
        let args: Vec<&str> = cmdline.split('\0').filter(|a| !a.is_empty()).collect();
        if let Some(e) = entries.iter().find(|e| is_steerer(e, name, &args)) {
            found.push(Steerer {
                pid,
                name: entry_name(e),
            });
        }
    }
    found.sort_by_key(|s| s.pid);
    let unknown = (!saw_init).then(|| {
        "/proc does not show every process (mounted hidepid, or a container): another \
         program steering the clock may be there unseen"
            .to_string()
    });
    (found, unknown)
}

/// The running kernel's version, (major, minor).
pub fn kernel_version() -> Option<(u32, u32)> {
    // SAFETY: an all-zero utsname is valid; uname fills it.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::uname(&mut u) } != 0 {
        return None;
    }
    // c_char is i8 on some targets, u8 on others.
    #[allow(clippy::unnecessary_cast)]
    let release: Vec<u8> = u
        .release
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    parse_release(std::str::from_utf8(&release).ok()?)
}

/// (major, minor) of a kernel release string such as `6.12.25-v8+`.
pub fn parse_release(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Whether the kernel gives each reader of a PHC its own copy of the
/// external timestamp events (Linux 6.7 on). Before it, two readers
/// share one queue, and each takes events from the other.
pub fn events_per_reader(version: (u32, u32)) -> bool {
    version >= (6, 7)
}

/// Sets pin `pin` of the PHC to external timestamps on `channel`
/// (`PTP_PIN_SETFUNC`).
pub fn pin_to_extts(fd: RawFd, pin: u32, channel: u32) -> io::Result<()> {
    // SAFETY: all-zero is a valid ptp_pin_desc.
    let mut d: libc::ptp_pin_desc = unsafe { std::mem::zeroed() };
    d.index = pin;
    d.func = PTP_PF_EXTTS;
    d.chan = channel;
    ioctl(fd, libc::PTP_PIN_SETFUNC, &mut d)
}

/// How an external timestamp channel was enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enabled {
    /// `PTP_EXTTS_REQUEST2`: the driver checked the edges asked for
    /// (strict).
    Strict,
    /// `PTP_EXTTS_REQUEST`: the driver may stamp other edges than asked.
    Loose,
}

/// An external timestamp channel this program enabled, disabled when
/// dropped.
#[derive(Debug)]
pub struct ExttsChannel {
    fd: RawFd,
    channel: u32,
    /// How it was enabled.
    pub enabled: Enabled,
}

impl ExttsChannel {
    /// Enables `channel` for the edges in `edges` ([`PTP_RISING_EDGE`],
    /// [`PTP_FALLING_EDGE`] or both): strictly where the kernel can,
    /// loosely where it cannot (a kernel before `PTP_EXTTS_REQUEST2`, or a
    /// driver that refuses strict flags).
    pub fn enable(fd: RawFd, channel: u32, edges: u32) -> io::Result<Self> {
        let request = |strict: bool| {
            // SAFETY: all-zero is a valid ptp_extts_request.
            let mut r: libc::ptp_extts_request = unsafe { std::mem::zeroed() };
            r.index = channel;
            r.flags = PTP_ENABLE_FEATURE | edges | if strict { PTP_STRICT_FLAGS } else { 0 };
            let call = if strict {
                libc::PTP_EXTTS_REQUEST2
            } else {
                libc::PTP_EXTTS_REQUEST
            };
            ioctl(fd, call, &mut r)
        };
        let enabled = match request(true) {
            Ok(()) => Enabled::Strict,
            Err(strict) => match request(false) {
                Ok(()) => Enabled::Loose,
                Err(loose) => {
                    return Err(io::Error::new(
                        loose.kind(),
                        format!(
                            "external timestamps on channel {channel}: {loose} \
                             (strict request: {strict})"
                        ),
                    ))
                }
            },
        };
        Ok(ExttsChannel {
            fd,
            channel,
            enabled,
        })
    }
}

impl Drop for ExttsChannel {
    fn drop(&mut self) {
        // SAFETY: all-zero is valid: flags 0 disables the channel.
        let mut r: libc::ptp_extts_request = unsafe { std::mem::zeroed() };
        r.index = self.channel;
        let _ = ioctl(self.fd, libc::PTP_EXTTS_REQUEST, &mut r);
    }
}

/// Asks the kernel for only `channel`'s events on this reader (Linux 6.7
/// on); `false` where it cannot (and then every channel's come, which
/// [`read_events`]'s caller filters).
pub fn mask_to_channel(fd: RawFd, channel: u32) -> bool {
    // SAFETY: the request takes no argument.
    if unsafe { libc::ioctl(fd, PTP_MASK_CLEAR_ALL as _) } < 0 {
        return false;
    }
    let mut c: libc::c_uint = channel;
    ioctl(fd, PTP_MASK_EN_SINGLE, &mut c).is_ok()
}

/// One external timestamp event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExttsEvent {
    /// The channel.
    pub channel: u32,
    /// The PHC's time of the edge, ns.
    pub phc_ns: i64,
    /// The event's flags: [`PTP_RISING_EDGE`] or [`PTP_FALLING_EDGE`]
    /// when the driver says which edge it was, else 0 (most drivers).
    pub flags: u32,
}

/// Whether an event is of an edge wanted: `edges` the edges asked for.
/// An event whose driver does not say its edge is taken.
pub fn edge_wanted(event_flags: u32, edges: u32) -> bool {
    let said = event_flags & (PTP_RISING_EDGE | PTP_FALLING_EDGE);
    said == 0 || said & edges != 0
}

/// Sets a descriptor non-blocking, so that a read after `poll` cannot
/// wait (another reader may have taken the events in between, before
/// Linux 6.7).
pub fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor the caller holds open.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `struct ptp_extts_event` (linux/ptp_clock.h), declared here because
/// the libc crate keeps its channel field private.
#[repr(C)]
#[derive(Clone, Copy)]
struct RawExttsEvent {
    sec: i64,
    nsec: u32,
    reserved: u32,
    index: u32,
    flags: u32,
    rsv: [u32; 2],
}

/// Waits up to `timeout` for external timestamp events and reads those
/// queued (at most 16).
pub fn read_events(fd: RawFd, timeout: Duration) -> io::Result<Vec<ExttsEvent>> {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: one pollfd.
    let r = unsafe { libc::poll(&mut p, 1, ms) };
    if r < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(Vec::new());
        }
        return Err(e);
    }
    if r == 0 || p.revents & libc::POLLIN == 0 {
        return Ok(Vec::new());
    }
    const N: usize = 16;
    let mut buf = [RawExttsEvent {
        sec: 0,
        nsec: 0,
        reserved: 0,
        index: 0,
        flags: 0,
        rsv: [0; 2],
    }; N];
    // SAFETY: reads at most the buffer's size into it.
    let got = unsafe {
        libc::read(
            fd,
            buf.as_mut_ptr() as *mut libc::c_void,
            std::mem::size_of_val(&buf),
        )
    };
    if got < 0 {
        let e = io::Error::last_os_error();
        if matches!(
            e.kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
        ) {
            return Ok(Vec::new());
        }
        return Err(e);
    }
    let n = got as usize / std::mem::size_of::<RawExttsEvent>();
    Ok(buf[..n]
        .iter()
        .map(|e| ExttsEvent {
            channel: e.index,
            phc_ns: e
                .sec
                .saturating_mul(1_000_000_000)
                .saturating_add(i64::from(e.nsec)),
            flags: e.flags,
        })
        .collect())
}

/// Opens a serial port for NMEA at `baud`, raw, 8N1, reading only.
pub fn open_serial(path: &str, baud: u32) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let speed = match baud {
        4800 => libc::B4800,
        9600 => libc::B9600,
        19200 => libc::B19200,
        38400 => libc::B38400,
        57600 => libc::B57600,
        115200 => libc::B115200,
        230400 => libc::B230400,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{baud} baud: use 4800, 9600, 19200, 38400, 57600, 115200 or 230400"),
            ))
        }
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)?;
    let fd = file.as_raw_fd();
    // SAFETY: all-zero is a valid termios; tcgetattr fills it.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open; `t` is valid.
    unsafe {
        if libc::tcgetattr(fd, &mut t) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::cfmakeraw(&mut t);
        libc::cfsetispeed(&mut t, speed);
        libc::cfsetospeed(&mut t, speed);
        t.c_cflag |= libc::CLOCAL | libc::CREAD;
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
        if libc::tcsetattr(fd, libc::TCSANOW, &t) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leap_seconds_are_armed_and_stale_ones_cleared() {
        let other = libc::STA_UNSYNC | libc::STA_NANO;
        assert_eq!(leap_status(other, Leap::Insert), other | libc::STA_INS);
        assert_eq!(
            leap_status(other | libc::STA_INS, Leap::Delete),
            other | libc::STA_DEL
        );
        assert_eq!(leap_status(other | libc::STA_DEL, Leap::None), other);
        let stale = other | libc::STA_PLL | libc::STA_INS | libc::STA_DEL | libc::STA_FLL;
        assert_eq!(taken_over_status(stale, false), other);
        // Alongside another program: its leap bit is left.
        assert_eq!(
            taken_over_status(stale, true),
            other | libc::STA_INS | libc::STA_DEL
        );
    }

    #[test]
    fn taking_over_cancels_the_offset_with_the_pll_on_then_turns_it_off() {
        let left = libc::STA_PLL | libc::STA_NANO | libc::STA_INS;
        let [first, second] = take_over_calls(left, false);
        // First: the offset, with STA_PLL set (the kernel takes ADJ_OFFSET
        // only while its PLL is on), the rest of the status as it was.
        assert_eq!(first.modes, libc::ADJ_STATUS | libc::ADJ_OFFSET);
        assert_eq!(first.status, left);
        assert_eq!(first.offset, 0);
        // A status with the PLL off: it is turned on for the first call.
        let [first, _] = take_over_calls(libc::STA_NANO, false);
        assert_ne!(first.status & libc::STA_PLL, 0);
        // Then the status alone, the PLL off, no offset sent.
        assert_eq!(second.modes, libc::ADJ_STATUS);
        assert_eq!(second.modes & libc::ADJ_OFFSET, 0);
        assert_eq!(second.status, libc::STA_NANO);
        let [_, kept] = take_over_calls(left, true);
        assert_eq!(kept.status, libc::STA_NANO | libc::STA_INS);
    }

    #[test]
    fn the_pending_offset_is_microseconds_unless_nano() {
        // SAFETY: an all-zero timex is valid.
        let mut t: libc::timex = unsafe { std::mem::zeroed() };
        t.offset = -33;
        assert_eq!(pending_offset_ns(&t), -33_000);
        t.status = libc::STA_NANO;
        assert_eq!(pending_offset_ns(&t), -33);
        t.status = 0;
        // Saturates rather than wraps (at i64::MAX where a long is 64 bits).
        t.offset = libc::c_long::MAX;
        #[allow(clippy::useless_conversion)]
        let max = i64::from(libc::c_long::MAX);
        assert_eq!(pending_offset_ns(&t), max.saturating_mul(1000));
    }

    #[test]
    fn steerers_are_known_by_name_and_arguments() {
        assert!(is_steerer("ptp4l", "ptp4l", &["ptp4l", "-i", "eth0"]));
        assert!(!is_steerer("ptp4l", "ptp4l-x", &[]));
        let gnss = ["anyway", "phc", "gnss", "--phc", "0"];
        assert!(is_steerer("anyway phc gnss", "anyway", &gnss));
        assert!(!is_steerer("anyway phc sys", "anyway", &gnss));
        assert!(!is_steerer(
            "anyway phc gnss",
            "anyway",
            &["anyway", "phc", "offset"]
        ));
        assert!(!is_steerer(
            "anyway phc gnss",
            "anyway",
            &["anyway", "gnss", "phc"]
        ));
        assert!(!is_steerer(
            "anyway phc gnss",
            "anyway",
            &["anyway", "phc", "gnss", "--observe"]
        ));
        assert!(!is_steerer("anyway phc gnss", "anyway-x", &gnss));
        for entry in [
            "ts2phc",
            "ptp4l",
            "phc2sys",
            "timemaster",
            "anyway phc gnss",
        ] {
            assert!(PHC_STEERERS.contains(&entry), "{entry}");
        }
        assert!(SYSTEM_CLOCK_STEERERS.contains(&"anyway phc sys"));
        assert!(SYSTEM_CLOCK_STEERERS.contains(&"anyway ptp sys"));
        // chronyd steers unless -x; ptp4l only with -S (software stamps).
        let chrony = |args: &[&str]| {
            SYSTEM_CLOCK_STEERERS
                .iter()
                .any(|e| is_steerer(e, "chronyd", args))
        };
        assert!(chrony(&["chronyd", "-u", "chrony"]));
        assert!(!chrony(&["chronyd", "-x"]));
        assert!(!chrony(&["chronyd", "-dx", "-f", "/etc/chrony.conf"]));
        assert!(chrony(&["chronyd", "-f", "x.conf"]));
        let ptp4l = |args: &[&str]| {
            SYSTEM_CLOCK_STEERERS
                .iter()
                .any(|e| is_steerer(e, "ptp4l", args))
        };
        assert!(ptp4l(&["ptp4l", "-i", "eth0", "-S", "-s"]));
        assert!(ptp4l(&["ptp4l", "-i", "eth0", "-mS"]));
        assert!(!ptp4l(&["ptp4l", "-i", "eth0", "-H", "-s"]));
        assert!(!ptp4l(&["ptp4l", "--summary_interval", "4"]));
        // -f takes a value: `-fS` is a configuration file named S, and
        // what follows -i in a cluster is the interface.
        assert!(!ptp4l(&["ptp4l", "-fS", "-i", "eth0"]));
        assert!(!ptp4l(&["ptp4l", "-mfS"]));
        assert!(!ptp4l(&["ptp4l", "-iSeth0", "-H"]));
        assert!(ptp4l(&["ptp4l", "-Sf", "ptp4l.conf"]));
        assert!(ptp4l(&["ptp4l", "-mSieth0"]));
        // chronyd's -u takes a value too: a user named x is not -x.
        assert!(chrony(&["chronyd", "-ux"]));
        assert!(!chrony(&["chronyd", "-xu", "chrony"]));
        assert_eq!(entry_name("chronyd !-x"), "chronyd");
        assert_eq!(entry_name("ptp4l -S"), "ptp4l -S");
        let ptp_sys = ["anyway", "--domain", "0", "ptp", "sys"];
        assert!(is_steerer("anyway ptp sys", "anyway", &ptp_sys));
        assert!(!is_steerer(
            "anyway ptp sys",
            "anyway",
            &["anyway", "ptp", "sys", "--observe"]
        ));
        assert!(!is_steerer("anyway ptp sys", "anyway", &["anyway", "ptp"]));
        assert!(!is_steerer("anyway phc sys", "anyway", &ptp_sys));
    }

    /// A `/proc` of a test's own: each process a directory with `comm`
    /// and `cmdline`.
    fn fake_proc(name: &str, processes: &[(u32, &str, &[&str])]) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("anyway-fake-proc-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (pid, comm, args) in processes {
            let process = dir.join(pid.to_string());
            std::fs::create_dir_all(&process).unwrap();
            std::fs::write(process.join("comm"), format!("{comm}\n")).unwrap();
            let cmdline: String = args.iter().map(|a| format!("{a}\0")).collect();
            std::fs::write(process.join("cmdline"), cmdline).unwrap();
            of_users(&dir, *pid, [0; 4]);
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The process `pid` is of these users: real, effective, saved, files'.
    fn of_users(proc: &std::path::Path, pid: u32, users: [u32; 4]) {
        let [r, e, s, f] = users;
        let status = format!("Name:\tx\nUid:\t{r}\t{e}\t{s}\t{f}\nGid:\t0\t0\t0\t0\n");
        std::fs::write(proc.join(pid.to_string()).join("status"), status).unwrap();
    }

    /// Anybody can call a program `chronyd` or `ptp4l`. Its arguments are not
    /// even read: a pipe in their place stands for those that never come.
    #[test]
    fn a_program_of_another_user_is_not_taken_at_its_name() {
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        let bob = me + 1;
        let proc = fake_proc(
            "bob",
            &[
                (1, "systemd", &["/sbin/init"]),
                (10, "ptp4l", &["ptp4l"]),
                (11, "chronyd", &["chronyd"]),
                (12, "phc2sys", &["phc2sys"]),
            ],
        );
        let cmdline = proc.join("11/cmdline");
        std::fs::remove_file(&cmdline).unwrap();
        let name = std::ffi::CString::new(cmdline.to_str().unwrap()).unwrap();
        // SAFETY: a path that ends with a zero.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // All of it bob's, or started by him with root's rights, as `su` is.
        for users in [[bob; 4], [bob, 0, 0, 0]] {
            for pid in [10, 11, 12] {
                of_users(&proc, pid, users);
            }
            for entries in [PHC_STEERERS, SYSTEM_CLOCK_STEERERS] {
                assert_eq!(look_for_steerers_in(&proc, entries), (Vec::new(), None));
            }
        }
        // Root's, and this user's own, are.
        of_users(&proc, 10, [0; 4]);
        of_users(&proc, 12, [me; 4]);
        let (found, _) = look_for_steerers_in(&proc, PHC_STEERERS);
        let pids: Vec<u32> = found.iter().map(|found| found.pid).collect();
        assert_eq!(pids, [10, 12]);
        // `sudo` under another name asks for a password as root.
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(proc.join("10/exe"), "").unwrap();
        let setuid = std::fs::Permissions::from_mode(0o4755);
        std::fs::set_permissions(proc.join("10/exe"), setuid).unwrap();
        assert_eq!(look_for_steerers_in(&proc, &["ptp4l"]).0, []);
        // One that says nothing of its user has gone.
        std::fs::remove_file(proc.join("12/status")).unwrap();
        assert_eq!(look_for_steerers_in(&proc, PHC_STEERERS).0, []);
        let _ = std::fs::remove_dir_all(proc);
    }

    /// The note that the look may be incomplete: said when `/proc` does
    /// not show process 1 (mounted `hidepid`, or a container's view) or
    /// cannot be read at all, and not when it does; what is seen is
    /// still found either way.
    /// System review I3: what the kernel is told, bit by bit.
    #[test]
    fn the_kernel_sync_call_sets_unsync_the_errors_and_tai_and_nothing_else() {
        let before = libc::STA_UNSYNC | libc::STA_NANO | libc::STA_INS;
        let locked = KernelSync::Synchronised {
            est_error_us: 3,
            max_error_us: 24,
            tai_offset: Some(37),
        };
        let t = kernel_sync_call(before, 0, locked);
        assert_eq!(
            t.modes,
            libc::ADJ_STATUS | libc::ADJ_MAXERROR | libc::ADJ_ESTERROR | libc::ADJ_TAI
        );
        assert_eq!(t.status, libc::STA_NANO | libc::STA_INS);
        assert_eq!((t.esterror, t.maxerror, t.constant), (3, 24, 37));
        // The kernel already on that figure, or none vouched for: no
        // ADJ_TAI.
        for (tai, given) in [(37, Some(37)), (37, None), (0, None)] {
            let t = kernel_sync_call(
                before,
                tai,
                KernelSync::Synchronised {
                    est_error_us: 3,
                    max_error_us: 24,
                    tai_offset: given,
                },
            );
            assert_eq!(t.modes & libc::ADJ_TAI, 0);
            assert_eq!(t.constant, 0);
        }
        // Not synchronised: the bit set again, the errors the kernel's
        // own 16 s, TAI - UTC left alone.
        let t = kernel_sync_call(libc::STA_NANO, 37, KernelSync::Unsynchronised);
        assert_eq!(
            t.modes,
            libc::ADJ_STATUS | libc::ADJ_MAXERROR | libc::ADJ_ESTERROR
        );
        assert_eq!(t.status, libc::STA_NANO | libc::STA_UNSYNC);
        assert_eq!((t.esterror, t.maxerror), (16_000_000, 16_000_000));
        // An error past what the field means is held to it.
        let t = kernel_sync_call(
            0,
            37,
            KernelSync::Synchronised {
                est_error_us: i64::MAX,
                max_error_us: i64::MAX,
                tai_offset: None,
            },
        );
        assert_eq!((t.esterror, t.maxerror), (16_000_000, 16_000_000));
    }

    #[test]
    fn a_proc_that_hides_processes_is_said_to_be_incomplete() {
        let chronyd: (u32, &str, &[&str]) = (4242, "chronyd", &["chronyd", "-u", "chrony"]);
        let whole = fake_proc("whole", &[(1, "systemd", &["/sbin/init"]), chronyd]);
        let (found, note) = look_for_steerers_in(&whole, SYSTEM_CLOCK_STEERERS);
        assert_eq!(
            found,
            [Steerer {
                pid: 4242,
                name: "chronyd".into()
            }]
        );
        assert_eq!(note, None);

        let hidden = fake_proc("hidden", &[chronyd]);
        let (found, note) = look_for_steerers_in(&hidden, SYSTEM_CLOCK_STEERERS);
        assert_eq!(found.len(), 1);
        let note = note.expect("no process 1: a note");
        assert!(note.contains("does not show every process"), "{note}");
        assert!(note.contains("hidepid"), "{note}");

        let empty = fake_proc("empty", &[]);
        let (found, note) = look_for_steerers_in(&empty, SYSTEM_CLOCK_STEERERS);
        assert!(found.is_empty());
        assert!(note.is_some());

        let missing = empty.join("not-there");
        let (found, note) = look_for_steerers_in(&missing, SYSTEM_CLOCK_STEERERS);
        assert!(found.is_empty());
        let note = note.expect("unreadable: a note");
        assert!(note.starts_with("could not read /proc ("), "{note}");
        for dir in [whole, hidden, empty] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn events_of_the_other_edge_are_known_when_the_driver_says() {
        assert!(edge_wanted(0, PTP_RISING_EDGE));
        assert!(edge_wanted(PTP_RISING_EDGE, PTP_RISING_EDGE));
        assert!(!edge_wanted(PTP_FALLING_EDGE, PTP_RISING_EDGE));
        assert!(edge_wanted(
            PTP_FALLING_EDGE,
            PTP_RISING_EDGE | PTP_FALLING_EDGE
        ));
        assert!(edge_wanted(PTP_ENABLE_FEATURE, PTP_FALLING_EDGE));
    }

    #[test]
    fn the_event_is_laid_out_as_the_kernel_writes_it() {
        assert_eq!(std::mem::size_of::<RawExttsEvent>(), 32);
        assert_eq!(
            std::mem::size_of::<RawExttsEvent>(),
            std::mem::size_of::<libc::ptp_extts_event>()
        );
    }

    #[test]
    fn kernel_releases_are_read() {
        assert_eq!(parse_release("6.12.25-v8+"), Some((6, 12)));
        assert_eq!(parse_release("5.15.0-122-generic"), Some((5, 15)));
        assert_eq!(parse_release("junk"), None);
        assert!(events_per_reader((6, 7)));
        assert!(!events_per_reader((6, 6)));
        assert!(kernel_version().is_some());
    }

    #[test]
    fn the_mask_requests_are_numbered_as_the_header_says() {
        // _IO('=', 19) and _IOW('=', 20, unsigned int) on the common
        // (asm-generic) encoding.
        // The request type is 64 bits on glibc, 32 on musl.
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
        #[allow(clippy::unnecessary_cast)]
        {
            assert_eq!(PTP_MASK_CLEAR_ALL as u64, 0x3d13);
            assert_eq!(PTP_MASK_EN_SINGLE as u64, 0x4004_3d14);
        }
    }

    #[test]
    fn the_system_clock_can_be_read_without_privilege() {
        let c = SystemClock;
        assert!(c.frequency_ppb().unwrap().abs() <= SYSTEM_MAX_PPB * 1.1);
        assert!(c.kernel_tai().unwrap() >= 0);
    }

    #[test]
    fn this_process_is_not_its_own_steerer() {
        let me = std::fs::read_to_string("/proc/self/comm").unwrap();
        let me = me.trim_end();
        assert!(steerers(&[me]).iter().all(|s| s.pid != std::process::id()));
    }
}
