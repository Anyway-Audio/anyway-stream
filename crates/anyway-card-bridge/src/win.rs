// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The Anyway Card on Windows: its owner side ([`WinCard`]), its real-time
//! side ([`WinIo`]), and the conversion between the library's local clock
//! and the performance counter the card is timed in. Windows only.
//!
//! The card is the kernel driver of `windows-driver/`. Its control device,
//! `\\.\AnywayCard`, takes one ATTACH at a time: the request hands the
//! driver this process's memory for the region (`anyway-card-layout`: the
//! two rings, the clock target, the card's time), and stays pending for as
//! long as this process owns the card. That pending request is the claim:
//! the driver refuses a second one (`ERROR_BUSY`), and it ends when this
//! process closes the device or exits, or when the device goes away (a
//! channel change is a device restart). Its end is how the real-time side
//! learns that the card is stale; attaching again is a new ATTACH.
//!
//! The driver owns the card's clock (the same `CardClock` as the Mac's
//! plug-in, on the performance counter) and slews it toward the line this
//! side publishes, as on the Mac. The library's local clock on Windows is
//! unbiased interrupt time, not the performance counter: the two are read
//! side by side each pass and times are carried across by their
//! difference (see [`QpcClock`]).

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyway_card_layout::{
    CardTime, ClockTarget, OpenError, Region, HOST_CLOCK_QPC, LAYOUT_VERSION, MAX_CHANNELS,
    REGION_BYTES,
};
use anyway_stream::net::local_now_ns;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_BUSY, ERROR_FILE_NOT_FOUND,
    ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_PATH_NOT_FOUND, GENERIC_READ, GENERIC_WRITE,
    HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};

use crate::host::{CardError, CardHost, OwnError};
use crate::line::{CardHealth, CardIo, Reattach, Reattached, Stale};

/// The most channels the card has each way (the layout's limit).
const MOST_CHANNELS: usize = MAX_CHANNELS as usize;

/// The least input lead the bridge keeps on the Windows card, in frames
/// (5 ms): more than the driver asks for by default (144). The driver's
/// copy thread reads the input ring for the frames its tick has passed,
/// and the bridge's pass can come late on a busy machine (its thread is in
/// MMCSS, which is not a deadline); a frame written after the driver read
/// it is missed. Measured on the bench (`anyway card` status, each second
/// of two 660 s runs): the least the bridge's input writes stayed ahead of
/// the card's clock was 90 and 76 frames of these 240, so passes took up
/// to 164 frames of it; at the driver's 144 input would have been missed.
/// Receives are then read at least this plus 3 ms (a packet and 2 ms)
/// behind their timestamps: 8 ms, under the command's default link offset
/// of 10 ms.
pub const WIN_INPUT_LEAD: u32 = 240;

/// The least output lag the bridge keeps on the Windows card, in frames
/// (4 ms): a send is stamped this and the engine's margin (2 ms) before it
/// leaves. The driver writes the render stream's frames to the output ring
/// when its copy thread's tick passes them, and that thread is woken by a
/// timer that comes up to a millisecond late, so its writes trail the
/// card's present frame by a tick or two while the machine runs as it
/// should. A longer delay (a stall of the copy thread, or of the whole
/// machine) is covered by [`WIN_OUTPUT_REACH`], not by stamping every
/// packet later.
pub const WIN_OUTPUT_LAG: u32 = 192;

/// How far behind the card's present frame, in frames (10 ms), the bridge
/// still waits for output the driver has not written
/// ([`CardIo::output_wait`] is this less the lag): a read stops at the
/// driver's output head, and a send that needs the frames after it leaves
/// once they are written, late, rather than on time with silence. Beyond
/// it, unwritten frames are read as silence. The driver's head is not a
/// promise: a stall longer than this still silences a send.
pub const WIN_OUTPUT_REACH: u32 = 480;

/// How long the driver may take to show that it kept an ATTACH.
const ATTACH_WAIT: Duration = Duration::from_secs(1);

/// The control device's ABI, version 1: the mirror of
/// `windows-driver/src/ioctl.h` (as `tools/anyway-card-win`'s), checked
/// against that header by a test.
mod abi {
    pub const ABI: u32 = 1;
    pub const DEVICE_TYPE: u32 = 0x8A3D;

    /// CTL_CODE(type, function, method, access).
    pub const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
        (device_type << 16) | (access << 14) | (function << 2) | method
    }

    pub const METHOD_BUFFERED: u32 = 0;
    pub const METHOD_OUT_DIRECT: u32 = 2;
    pub const FILE_READ_ACCESS: u32 = 1;
    pub const FILE_WRITE_ACCESS: u32 = 2;

    pub const IOCTL_QUERY: u32 = ctl_code(DEVICE_TYPE, 0x800, METHOD_BUFFERED, FILE_READ_ACCESS);
    pub const IOCTL_ATTACH: u32 = ctl_code(
        DEVICE_TYPE,
        0x801,
        METHOD_OUT_DIRECT,
        FILE_READ_ACCESS | FILE_WRITE_ACCESS,
    );

    /// QUERY's status bit for a started device (checked with the header).
    pub const STATUS_STARTED: u32 = 0x1;
    pub const CARD_INFO_BYTES: usize = 152;
    pub const ATTACH_IN_BYTES: usize = 8;

    /// ANYWAY_CARD_INFO, every field of it (this side reads a few).
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[allow(dead_code)]
    pub struct CardInfo {
        pub abi: u32,
        pub layout_version: u32,
        pub region_bytes: u64,
        pub inputs: u32,
        pub outputs: u32,
        pub sample_rate: u32,
        pub formats: u32,
        pub render_state: u32,
        pub capture_state: u32,
        pub owner_pid: u32,
        pub status: u32,
        pub qpc_frequency: u64,
        pub input_lead: u32,
        pub output_lag: u32,
        pub instance: u64,
        pub late_ticks: u64,
        pub ticks: u64,
        pub max_tick_qpc: u64,
        pub input_missing: u64,
        pub attaches: u64,
        pub card_frame: u64,
        pub max_dpc_qpc: u64,
        pub skipped_frames: u64,
        pub dpc_calls: u64,
        pub dpc_slow: u64,
    }

    /// ANYWAY_ATTACH_IN.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct AttachIn {
        pub abi: u32,
        pub flags: u32,
    }

    const _: () = assert!(size_of::<CardInfo>() == CARD_INFO_BYTES);
    const _: () = assert!(size_of::<AttachIn>() == ATTACH_IN_BYTES);

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::collections::HashMap;

        const HEADER: &str = include_str!("../../../windows-driver/src/ioctl.h");

        /// Every `#define ANYWAY_<NAME> <number>` in the driver's ioctl.h.
        fn defines() -> HashMap<String, u64> {
            HEADER
                .lines()
                .filter_map(|l| {
                    let mut w = l.split_whitespace();
                    (w.next()? == "#define").then_some(())?;
                    let name = w.next()?;
                    let v = w.next()?;
                    let v = match v.strip_prefix("0x") {
                        Some(hex) => u64::from_str_radix(hex, 16).ok()?,
                        None => v.parse().ok()?,
                    };
                    Some((name.to_string(), v))
                })
                .collect()
        }

        #[test]
        fn the_drivers_header_agrees() {
            let d = defines();
            let want: &[(&str, u64)] = &[
                ("ANYWAY_ABI", ABI.into()),
                ("ANYWAY_DEVICE_TYPE", DEVICE_TYPE.into()),
                ("ANYWAY_IOCTL_QUERY", IOCTL_QUERY.into()),
                ("ANYWAY_IOCTL_ATTACH", IOCTL_ATTACH.into()),
                ("ANYWAY_STATUS_STARTED", STATUS_STARTED.into()),
                ("ANYWAY_CARD_INFO_BYTES", CARD_INFO_BYTES as u64),
                ("ANYWAY_ATTACH_IN_BYTES", ATTACH_IN_BYTES as u64),
            ];
            for (name, value) in want {
                assert_eq!(d.get(*name), Some(value), "{name}");
            }
        }

        #[test]
        fn the_card_info_fields_follow_the_headers_order() {
            let body = HEADER
                .split("typedef struct _ANYWAY_CARD_INFO {")
                .nth(1)
                .and_then(|s| s.split('}').next())
                .expect("ANYWAY_CARD_INFO in ioctl.h");
            let fields: Vec<(String, String)> = body
                .lines()
                .filter_map(|l| {
                    let l = l.split("//").next()?.trim();
                    let (ty, name) = l.strip_suffix(';')?.split_once(char::is_whitespace)?;
                    Some((ty.to_string(), name.trim().to_string()))
                })
                .collect();
            let rust = [
                "abi",
                "layout_version",
                "region_bytes",
                "inputs",
                "outputs",
                "sample_rate",
                "formats",
                "render_state",
                "capture_state",
                "owner_pid",
                "status",
                "qpc_frequency",
                "input_lead",
                "output_lag",
                "instance",
                "late_ticks",
                "ticks",
                "max_tick_qpc",
                "input_missing",
                "attaches",
                "card_frame",
                "max_dpc_qpc",
                "skipped_frames",
                "dpc_calls",
                "dpc_slow",
            ];
            assert_eq!(fields.len(), rust.len());
            let mut size = 0;
            for ((ty, c), r) in fields.iter().zip(rust) {
                assert_eq!(c.to_lowercase(), r.replace('_', ""), "{c}");
                size += match ty.as_str() {
                    "ULONG" => 4,
                    "ULONGLONG" => 8,
                    t => panic!("type {t}"),
                };
            }
            assert_eq!(size, CARD_INFO_BYTES);
        }

        #[test]
        fn the_codes_are_the_ones_the_header_writes_out() {
            assert_eq!(IOCTL_QUERY, 0x8A3D_6000);
            assert_eq!(IOCTL_ATTACH, 0x8A3D_E006);
        }
    }
}

/// The calling thread's last Win32 error.
fn last_error() -> u32 {
    // SAFETY: reads a thread-local value.
    unsafe { GetLastError() }
}

/// The performance counter now (`QueryPerformanceCounter`, which cannot
/// fail on Windows XP and later).
fn qpc_now() -> u64 {
    let mut ticks = 0i64;
    // SAFETY: writes one i64 through a pointer to a local.
    unsafe { QueryPerformanceCounter(&mut ticks) };
    ticks.max(0) as u64
}

/// The performance counter's ticks per second, fixed at boot.
fn qpc_frequency() -> u64 {
    let mut frequency = 0i64;
    // SAFETY: as in `qpc_now`.
    unsafe { QueryPerformanceFrequency(&mut frequency) };
    frequency.max(1) as u64
}

/// The local clock, the performance counter, the local clock again.
fn read_pair() -> (i64, u64, i64) {
    let before = local_now_ns();
    let ticks = qpc_now();
    let after = local_now_ns();
    (before, ticks, after)
}

/// A pair whose two local readings are further apart than this is not
/// taken: the counter was read somewhere in the bracket, so its midpoint
/// may be off by half of it (the thread was interrupted in the middle).
/// On the bench the widest of 30 s of pairs read 1 ms apart was 1.8 us,
/// and a first pair read with no limit put the difference 2.7 us off.
const PAIR_BRACKET_NS: i64 = 2_000;

/// A move of the difference larger than this is a jump, taken at once and
/// counted: the machine slept, and unbiased interrupt time left the sleep
/// out (a sleep is seconds; the readings' own scatter is under 1 us).
const OFFSET_JUMP_NS: i64 = 100_000;

/// Smaller moves are followed slowly: each narrow pair moves the held
/// difference by 1/2^this of its distance from it. A pair comes once a
/// pass (1 ms), so the held difference follows a drift with a time
/// constant of about 4 s, and the pairs' scatter (600 ns over 30 s on the
/// bench) moves it by a few nanoseconds: under 0.01 ppm, against the
/// card's 1 ppm settling rule.
const FILTER_SHIFT: u32 = 12;

/// Fraction bits of the held difference, so that the filter's small moves
/// add up.
const FRACTION_BITS: u32 = 16;

/// Pairs read when the clock is made, the narrowest taken: the first
/// difference is where the filter starts.
const FIRST_PAIRS: usize = 32;

/// The library's local clock (unbiased interrupt time) against the
/// performance counter the card's times are in: `local - counter`, in
/// nanoseconds, read side by side each pass ([`QpcClock::refresh`]).
///
/// The difference follows slow drift through a filter
/// ([`FILTER_SHIFT`]), so that neither the pairs' scatter nor a drift
/// makes a step in the card's line, and takes a jump
/// ([`OFFSET_JUMP_NS`]) at once. (Whether the two clocks drift apart at
/// all while the machine is awake is not documented; the bench test
/// `the_local_clock_and_the_counter_keep_their_difference` measures it,
/// and [`win_card_stats`] says what a run saw.)
pub(crate) struct QpcClock {
    per_second: u64,
    /// The held difference, in nanoseconds << [`FRACTION_BITS`].
    held: Cell<i128>,
    /// Jumps taken.
    jumps: Cell<u64>,
    /// The local clock, the counter, the local clock again.
    read: fn() -> (i64, u64, i64),
    /// The counter alone.
    now: fn() -> u64,
    /// This machine's clocks: what they do is told in [`win_card_stats`].
    system: bool,
}

impl QpcClock {
    /// This machine's clocks.
    fn system() -> QpcClock {
        let mut clock = QpcClock::new(qpc_frequency(), read_pair, qpc_now);
        clock.system = true;
        stats::started(clock.offset_ns());
        clock
    }

    /// Clocks read by `read` (local before, counter, local after) and
    /// `now` (the counter), the counter at `per_second`; their difference
    /// read now.
    pub(crate) fn new(
        per_second: u64,
        read: fn() -> (i64, u64, i64),
        now: fn() -> u64,
    ) -> QpcClock {
        let clock = QpcClock {
            per_second: per_second.max(1),
            held: Cell::new(0),
            jumps: Cell::new(0),
            read,
            now,
            system: false,
        };
        // The narrowest of the first pairs (any, if none is in order).
        let first = (0..FIRST_PAIRS)
            .map(|_| (clock.read)())
            .filter(|&(before, _, after)| after >= before)
            .min_by_key(|&(before, _, after)| after - before)
            .unwrap_or_else(|| (clock.read)());
        clock.hold(clock.offset_of(first.0, first.1, first.2));
        clock
    }

    /// Holds `offset_ns` as the difference.
    fn hold(&self, offset_ns: i64) {
        self.held.set(i128::from(offset_ns) << FRACTION_BITS);
    }

    /// The held difference, to the nearest nanosecond.
    pub(crate) fn offset_ns(&self) -> i64 {
        ((self.held.get() + (1 << (FRACTION_BITS - 1))) >> FRACTION_BITS) as i64
    }

    /// Counter ticks in nanoseconds.
    fn ticks_to_ns(&self, ticks: u64) -> i64 {
        let ns = ticks as i128 * 1_000_000_000 / self.per_second as i128;
        ns.min(i64::MAX as i128) as i64
    }

    /// `local - counter` for one pair: the middle of the bracket.
    fn offset_of(&self, before: i64, ticks: u64, after: i64) -> i64 {
        before + (after - before) / 2 - self.ticks_to_ns(ticks)
    }

    /// Reads the pair again, once a pass on the real-time thread: two
    /// reads of the local clock (QueryUnbiasedInterruptTimePrecise) and
    /// one of the counter (QueryPerformanceCounter). Microsoft's pages say
    /// these read the timer hardware, not that they never block; they take
    /// no lock of this program's and allocate nothing. A pair within
    /// [`PAIR_BRACKET_NS`] moves the held difference toward it
    /// ([`FILTER_SHIFT`]), or to it at once when it jumped by more than
    /// [`OFFSET_JUMP_NS`].
    pub(crate) fn refresh(&self) {
        let (before, ticks, after) = (self.read)();
        if after < before || after - before > PAIR_BRACKET_NS {
            return;
        }
        let offset = self.offset_of(before, ticks, after);
        if (offset - self.offset_ns()).abs() > OFFSET_JUMP_NS {
            self.hold(offset);
            self.jumps.set(self.jumps.get() + 1);
            if self.system {
                stats::jumped();
            }
        } else {
            let target = i128::from(offset) << FRACTION_BITS;
            let held = self.held.get();
            self.held.set(held + ((target - held) >> FILTER_SHIFT));
        }
        if self.system {
            stats::held(self.offset_ns());
        }
    }

    /// The counter's tick at local time `local_ns`, to the nearest.
    pub(crate) fn ticks_at(&self, local_ns: i64) -> u64 {
        let ns = (local_ns - self.offset_ns()).max(0) as i128;
        let ticks = (ns * self.per_second as i128 + 500_000_000) / 1_000_000_000;
        ticks.min(u64::MAX as i128) as u64
    }
}

/// What the Windows card's clock and output ring did in this process so
/// far, for a host to tell after a run ([`win_card_stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinCardStats {
    /// Jumps of the difference between the local clock and the counter
    /// taken at once (a sleep, say), not followed by the filter.
    pub clock_jumps: u64,
    /// The held difference (local clock minus counter, in nanoseconds)
    /// when the first card clock was made.
    pub offset_first_ns: i64,
    /// The held difference last.
    pub offset_last_ns: i64,
    /// The least the held difference was.
    pub offset_least_ns: i64,
    /// The most the held difference was.
    pub offset_most_ns: i64,
    /// The fewest frames the driver had written past the end of an output
    /// read that it filled (None: no read was filled). A read that waited
    /// for the driver's writes ([`WIN_OUTPUT_REACH`]) stops at its output
    /// head, so this is 0 once any read has waited: then it no longer
    /// shows the driver's margin over the lag.
    pub least_output_margin: Option<u64>,
}

/// What the Windows card's clock and output ring did in this process so
/// far: atomics the real-time side stores, read from any thread.
pub fn win_card_stats() -> WinCardStats {
    stats::now()
}

/// The process's [`WinCardStats`]: one card per process, so plain statics.
mod stats {
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};

    static STARTED: AtomicBool = AtomicBool::new(false);
    static JUMPS: AtomicU64 = AtomicU64::new(0);
    static FIRST: AtomicI64 = AtomicI64::new(0);
    static LAST: AtomicI64 = AtomicI64::new(0);
    static LEAST: AtomicI64 = AtomicI64::new(i64::MAX);
    static MOST: AtomicI64 = AtomicI64::new(i64::MIN);
    static MARGIN: AtomicU64 = AtomicU64::new(u64::MAX);

    /// A card clock was made with difference `offset_ns`.
    pub(super) fn started(offset_ns: i64) {
        if !STARTED.swap(true, Relaxed) {
            FIRST.store(offset_ns, Relaxed);
        }
        held(offset_ns);
    }

    /// The difference held now (real-time thread: stores only).
    pub(super) fn held(offset_ns: i64) {
        LAST.store(offset_ns, Relaxed);
        LEAST.fetch_min(offset_ns, Relaxed);
        MOST.fetch_max(offset_ns, Relaxed);
    }

    pub(super) fn jumped() {
        JUMPS.fetch_add(1, Relaxed);
    }

    /// An output read filled with `margin` frames written past its end.
    pub(super) fn output_margin(margin: u64) {
        MARGIN.fetch_min(margin, Relaxed);
    }

    pub(super) fn now() -> super::WinCardStats {
        let started = STARTED.load(Relaxed);
        let or_zero = |v: i64| if started { v } else { 0 };
        super::WinCardStats {
            clock_jumps: JUMPS.load(Relaxed),
            offset_first_ns: FIRST.load(Relaxed),
            offset_last_ns: LAST.load(Relaxed),
            offset_least_ns: or_zero(LEAST.load(Relaxed)),
            offset_most_ns: or_zero(MOST.load(Relaxed)),
            least_output_margin: match MARGIN.load(Relaxed) {
                u64::MAX => None,
                margin => Some(margin),
            },
        }
    }
}

/// A kernel handle this program opened, closed when dropped.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle this program opened and closes once.
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: a kernel handle may be used from any thread.
unsafe impl Send for Handle {}

/// A fresh manual-reset event, not signalled.
fn event() -> Result<Handle, u32> {
    // SAFETY: no security attributes, unnamed.
    let event = unsafe { CreateEventW(null(), 1, 0, null()) };
    match event.is_null() {
        true => Err(last_error()),
        false => Ok(Handle(event)),
    }
}

/// The card's control device, opened for overlapped I/O.
struct Device(Handle);

impl Device {
    /// `\\.\AnywayCard`, read and write: the Win32 error if it cannot be
    /// opened (2 when the driver is not installed or not running, 5 for a
    /// process that is not elevated).
    fn open() -> Result<Device, u32> {
        let path: Vec<u16> = r"\\.\AnywayCard".encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-ended path; no security attributes or template.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        match handle == INVALID_HANDLE_VALUE {
            true => Err(last_error()),
            false => Ok(Device(Handle(handle))),
        }
    }

    fn handle(&self) -> HANDLE {
        self.0 .0
    }

    /// QUERY: the card as the driver sees it.
    fn query(&self) -> Result<abi::CardInfo, String> {
        let mut info = abi::CardInfo::default();
        let event = event().map_err(|code| format!("CreateEvent: Win32 error {code}"))?;
        // SAFETY: an OVERLAPPED of all zeros is a valid one.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event.0;
        let mut bytes = 0u32;
        // SAFETY: `info` and `ov` outlive the request: it is waited for
        // below before either goes.
        let status = unsafe {
            let sent = DeviceIoControl(
                self.handle(),
                abi::IOCTL_QUERY,
                null(),
                0,
                (&mut info as *mut abi::CardInfo).cast::<c_void>(),
                abi::CARD_INFO_BYTES as u32,
                null_mut(),
                &mut ov,
            );
            match sent != 0 || last_error() == ERROR_IO_PENDING {
                true => match GetOverlappedResult(self.handle(), &ov, &mut bytes, 1) {
                    0 => last_error(),
                    _ => 0,
                },
                false => last_error(),
            }
        };
        if status != 0 || bytes as usize != abi::CARD_INFO_BYTES {
            return Err(format!(
                "the Anyway Card did not answer QUERY (Win32 error {status}, {bytes} bytes)"
            ));
        }
        if info.abi != abi::ABI {
            return Err(format!(
                "the Anyway Card's driver speaks ABI {}, this program {}: install the driver \
                 built from the same source",
                info.abi,
                abi::ABI
            ));
        }
        Ok(info)
    }
}

/// Page-aligned memory for the region, from `VirtualAlloc`.
struct Pages(*mut u8);

impl Pages {
    fn new() -> Result<Pages, String> {
        // SAFETY: a fresh allocation.
        let ptr = unsafe {
            VirtualAlloc(
                null(),
                REGION_BYTES,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        match ptr.is_null() {
            true => Err(format!(
                "VirtualAlloc of {REGION_BYTES} bytes failed (Win32 error {})",
                last_error()
            )),
            false => Ok(Pages(ptr.cast())),
        }
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: allocated by VirtualAlloc, released once.
        unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
    }
}

// SAFETY: plain memory.
unsafe impl Send for Pages {}

/// `HasOverlappedIoCompleted` (winbase.h's macro): `Internal` is no longer
/// `STATUS_PENDING`. The I/O manager writes it on completion, behind this
/// program's back, so it is read through a raw pointer (never a reference
/// to the OVERLAPPED while the request is pending) and volatile. One load:
/// for the real-time thread.
///
/// # Safety
/// `ov` points to a live OVERLAPPED.
unsafe fn completed(ov: *const OVERLAPPED) -> bool {
    const STATUS_PENDING: usize = 0x103;
    // SAFETY: the caller's; a field read through the raw pointer.
    unsafe { std::ptr::addr_of!((*ov).Internal).read_volatile() != STATUS_PENDING }
}

/// Why an ATTACH did not give the card.
#[derive(Debug, PartialEq, Eq)]
enum AttachError {
    /// The driver refused it: the Win32 status (`ERROR_BUSY`: another
    /// program has the card, or the last attachment is still ending).
    Refused(u32),
    /// Anything else, in words.
    Other(String),
}

/// What the holder thread says of the ATTACH it sent: pending (0), the
/// driver's refusal (the Win32 error), or this (completed at once, which
/// the driver never does).
const SENT_COMPLETED: u32 = u32::MAX;

/// Values the holder thread is given: a handle and two pointers, which
/// stay valid until the thread is let go (the Attachment holds them).
struct ForHolder {
    device: HANDLE,
    ov: *mut OVERLAPPED,
    pages: *mut u8,
}

// SAFETY: the handle and the memory are the Attachment's, which outlives
// the thread (it joins it); the thread only passes them to DeviceIoControl.
unsafe impl Send for ForHolder {}

/// The thread that sent the ATTACH, kept until the request has ended:
/// Windows cancels a thread's pending I/O when the thread exits (ioctl.h:
/// ATTACH is sent "from a thread that lives as long as the attachment").
/// Dropping `release` lets it end.
struct Holder {
    release: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Holder {
    /// Spawns the thread, which sends ATTACH and says what came of it.
    fn send_attach(to: ForHolder) -> Result<(Holder, u32), String> {
        let (sent_tx, sent_rx) = mpsc::sync_channel::<u32>(1);
        let (release, held) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("anyway-card-attach".into())
            .spawn(move || {
                let to = to;
                let input = abi::AttachIn {
                    abi: abi::ABI,
                    flags: 0,
                };
                // SAFETY: the input is copied by the I/O manager
                // (buffered); the handle, the pages and the OVERLAPPED are
                // the Attachment's, alive until the request has ended and
                // this thread was joined.
                let sent = unsafe {
                    DeviceIoControl(
                        to.device,
                        abi::IOCTL_ATTACH,
                        (&input as *const abi::AttachIn).cast::<c_void>(),
                        abi::ATTACH_IN_BYTES as u32,
                        to.pages.cast::<c_void>(),
                        REGION_BYTES as u32,
                        null_mut(),
                        to.ov,
                    )
                };
                let said = match sent {
                    0 => match last_error() {
                        ERROR_IO_PENDING => 0,
                        code => code,
                    },
                    _ => SENT_COMPLETED,
                };
                let _ = sent_tx.send(said);
                if said == 0 {
                    // Lives while the request does: until let go.
                    let _ = held.recv();
                }
            })
            .map_err(|e| format!("could not start the card's attach thread: {e}"))?;
        let holder = Holder {
            release: Some(release),
            thread: Some(thread),
        };
        match sent_rx.recv() {
            Ok(said) => Ok((holder, said)),
            Err(_) => Err("the card's attach thread ended without a word".into()),
        }
    }

    /// Lets the thread end and waits for it. Only once the request ended.
    fn let_go(&mut self) {
        self.release.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The pending ATTACH, the thread that sent it, the memory it handed the
/// driver, and the region in that memory: this process's claim on the
/// card while it lasts. Made and dropped on any thread.
struct Attachment {
    /// From `Box::into_raw`: written by the I/O manager while the request
    /// is pending, so never borrowed then; freed in Drop once it ended.
    ov: *mut OVERLAPPED,
    holder: Option<Holder>,
    // Drop ends the request and lets the holder go first (`Drop`), then
    // the fields go in this order: the memory is released only once the
    // driver let it go.
    _event: Handle,
    pages: Pages,
    device: Device,
    region: Region,
    /// The request's Win32 status once it was seen to end.
    done: Option<u32>,
}

impl Attachment {
    /// Sends ATTACH on `device`, from a thread of the attachment's own
    /// (so the caller's thread may end while the card is owned), and waits
    /// (up to [`ATTACH_WAIT`]) for the driver to show it kept it: the
    /// region's mark, then QUERY naming this attach and this process (the
    /// success rule of `ioctl.h`: a pending request alone does not mean
    /// the driver kept it).
    fn attach(device: Device) -> Result<Attachment, AttachError> {
        let pages = Pages::new().map_err(AttachError::Other)?;
        let event = event()
            .map_err(|code| AttachError::Other(format!("CreateEvent: Win32 error {code}")))?;
        // SAFETY: an OVERLAPPED of all zeros is a valid one.
        let mut ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        ov.hEvent = event.0;
        // SAFETY: REGION_BYTES of page-aligned memory, alive as long as the
        // Attachment; read only once the mark is seen below.
        let region = unsafe { Region::from_init(pages.0) };
        let mut attachment = Attachment {
            ov: Box::into_raw(ov),
            holder: None,
            _event: event,
            pages,
            device,
            region,
            // Nothing sent yet: nothing to end.
            done: Some(0),
        };
        let (holder, said) = Holder::send_attach(ForHolder {
            device: attachment.device.handle(),
            ov: attachment.ov,
            pages: attachment.pages.0,
        })
        .map_err(AttachError::Other)?;
        attachment.holder = Some(holder);
        match said {
            0 => attachment.done = None,
            SENT_COMPLETED => {
                return Err(AttachError::Other(
                    "the Anyway Card completed ATTACH at once, which its driver never does".into(),
                ))
            }
            code => return Err(AttachError::Refused(code)),
        }
        let waited = Instant::now();
        loop {
            if let Some(code) = attachment.finished() {
                return Err(AttachError::Refused(code));
            }
            // SAFETY: as above.
            match unsafe { Region::open_with_clock(attachment.pages.0, HOST_CLOCK_QPC) } {
                Ok(_) => break,
                Err(OpenError::NotACard) => {}
                Err(error) => {
                    return Err(AttachError::Other(format!(
                        "the Anyway Card's region is not one this program reads: {error:?}"
                    )))
                }
            }
            if waited.elapsed() > ATTACH_WAIT {
                return Err(AttachError::Other(
                    "the Anyway Card kept ATTACH pending for 1 s without a region".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let now = attachment.device.query().map_err(AttachError::Other)?;
        if let Some(code) = attachment.finished() {
            return Err(AttachError::Refused(code));
        }
        if now.instance != attachment.region.instance() || now.owner_pid != std::process::id() {
            return Err(AttachError::Other(format!(
                "the Anyway Card names another attach (instance {:#x}, process {}; this one \
                 {:#x}, process {})",
                now.instance,
                now.owner_pid,
                attachment.region.instance(),
                std::process::id()
            )));
        }
        Ok(attachment)
    }

    /// Whether the request has ended (the attachment with it): one load,
    /// for the real-time thread.
    fn ended(&self) -> bool {
        // SAFETY: the OVERLAPPED lives until Drop.
        self.done.is_some() || unsafe { completed(self.ov) }
    }

    /// The request's Win32 status if it has ended. Off the real-time
    /// thread (`GetOverlappedResult` once it has).
    fn finished(&mut self) -> Option<u32> {
        // SAFETY: the OVERLAPPED lives until Drop.
        if self.done.is_none() && unsafe { completed(self.ov) } {
            let mut bytes = 0u32;
            // SAFETY: the OVERLAPPED of the request sent on this handle,
            // which has ended: the I/O manager no longer writes it.
            match unsafe { GetOverlappedResult(self.device.handle(), self.ov, &mut bytes, 0) } {
                0 if last_error() == ERROR_IO_INCOMPLETE => {}
                0 => self.done = Some(last_error()),
                _ => self.done = Some(0),
            }
        }
        self.done
    }

    /// Cancels the request (if still pending), waits for it to end, then
    /// lets its thread go. CancelIoEx cancels the process's I/O on the
    /// handle with this OVERLAPPED, whichever thread sent it.
    fn end(&mut self) {
        if self.finished().is_none() {
            let mut bytes = 0u32;
            // SAFETY: the request sent on this handle; waited for until done.
            let status = unsafe {
                CancelIoEx(self.device.handle(), self.ov);
                match GetOverlappedResult(self.device.handle(), self.ov, &mut bytes, 1) {
                    0 => last_error(),
                    _ => 0,
                }
            };
            self.done = Some(status);
        }
        if let Some(holder) = self.holder.as_mut() {
            holder.let_go();
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.end();
        // SAFETY: from Box::into_raw in `attach`; the request has ended and
        // its thread was joined, so nothing else uses it.
        drop(unsafe { Box::from_raw(self.ov) });
    }
}

// SAFETY: the OVERLAPPED and the region are used by one thread at a time,
// the one that owns the Attachment (and the holder only to send the
// request); the driver writes only the memory and the OVERLAPPED's status,
// which are read with atomics and volatile loads.
unsafe impl Send for Attachment {}

/// Why the card could not be attached.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// The control device could not be opened: the Win32 error (2 when the
    /// driver is not installed or the device not started, 5 for a process
    /// that is not elevated).
    Open(u32),
    /// The device is there, but its driver is not one this program
    /// attaches to, or it is not started: in words.
    Device(String),
    /// The ATTACH did not give the card; `owner`, from a QUERY, when the
    /// driver said BUSY (0 for none named).
    Attach {
        error: AttachError,
        owner: Option<u32>,
    },
}

impl Refusal {
    /// BUSY with no owner named: the driver has not finished ending the
    /// last attachment yet (ioctl.h: retry before taking BUSY to mean that
    /// another owner holds the card).
    fn ending(&self) -> bool {
        matches!(
            self,
            Refusal::Attach {
                error: AttachError::Refused(ERROR_BUSY),
                owner: None | Some(0),
            }
        )
    }
}

/// How long `own()` tries again while the card is BUSY with no owner.
const ENDING_WAIT: Duration = Duration::from_secs(2);
/// Between those tries.
const ENDING_PAUSE: Duration = Duration::from_millis(50);

/// `attempt` until it is not [`Refusal::ending`], or `within` has gone by
/// (then its last answer), `pause` between tries.
fn past_ending<T>(
    mut attempt: impl FnMut() -> Result<T, Refusal>,
    within: Duration,
    pause: Duration,
) -> Result<T, Refusal> {
    let start = Instant::now();
    loop {
        match attempt() {
            Err(refusal) if refusal.ending() && start.elapsed() < within => {
                std::thread::sleep(pause)
            }
            answer => return answer,
        }
    }
}

/// What `own()` gives for a refusal.
fn own_error(refusal: Refusal) -> OwnError {
    match refusal {
        Refusal::Open(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => OwnError::Missing,
        Refusal::Open(ERROR_ACCESS_DENIED) => OwnError::Other(
            "the Anyway Card's control device is for administrators: run this from an elevated \
             prompt"
                .into(),
        ),
        Refusal::Open(code) => OwnError::Other(format!(
            "the Anyway Card's control device could not be opened (Win32 error {code})"
        )),
        Refusal::Device(words) => OwnError::Other(words),
        Refusal::Attach {
            error: AttachError::Refused(ERROR_BUSY),
            owner,
        } => OwnError::owned(owner.filter(|pid| *pid != 0)),
        Refusal::Attach {
            error: AttachError::Refused(code),
            ..
        } => OwnError::Other(format!(
            "the Anyway Card refused this program's ATTACH (Win32 error {code})"
        )),
        Refusal::Attach {
            error: AttachError::Other(words),
            ..
        } => OwnError::Other(words),
    }
}

/// What a reattach gives for a refusal: another program, named, has the
/// card ([`Reattached::Busy`]), or it is not there for now (the device
/// restarting after a channel change, the last attachment still ending:
/// [`Reattached::Unavailable`], tried again).
fn reattach_refused(refusal: Refusal) -> Reattached {
    match refusal {
        Refusal::Attach {
            error: AttachError::Refused(ERROR_BUSY),
            owner: Some(pid),
        } if pid != 0 => Reattached::Busy(Some(pid)),
        _ => Reattached::Unavailable,
    }
}

/// The owner of the card as QUERY names it (0: none), through a handle of
/// its own.
fn owner_now() -> Option<u32> {
    Device::open().ok()?.query().ok().map(|info| info.owner_pid)
}

/// What QUERY says that rules out attaching: a device not started, or a
/// region this program does not read.
fn unattachable(info: &abi::CardInfo) -> Option<String> {
    if info.status & abi::STATUS_STARTED == 0 {
        return Some(
            "the Anyway Card's device is not started (Device Manager: Sound, video and game \
             controllers)"
                .into(),
        );
    }
    if info.layout_version != LAYOUT_VERSION || info.region_bytes != REGION_BYTES as u64 {
        return Some(format!(
            "the Anyway Card's driver shares region layout {} of {} bytes; this program reads \
             layout {LAYOUT_VERSION} of {REGION_BYTES}: install the driver built from the same \
             source",
            info.layout_version, info.region_bytes
        ));
    }
    None
}

/// Opens the control device, checks what QUERY says of it, and attaches.
/// Gives the card's rate (QUERY's) with the attachment.
fn attach_card() -> Result<(Attachment, u32), Refusal> {
    let device = Device::open().map_err(Refusal::Open)?;
    let info = device.query().map_err(Refusal::Device)?;
    if let Some(words) = unattachable(&info) {
        return Err(Refusal::Device(words));
    }
    let attachment = Attachment::attach(device).map_err(|error| {
        let owner = match error {
            AttachError::Refused(ERROR_BUSY) => owner_now(),
            _ => None,
        };
        Refusal::Attach { error, owner }
    })?;
    Ok((attachment, info.sample_rate))
}

/// The Anyway Card for Windows, owned by this process: the [`CardHost`]
/// of [`WinBridge`](crate::WinBridge).
///
/// It holds the attachment (the claim) until [`CardHost::io`] hands it to
/// the real-time side. The ATTACH that is the claim is sent from a thread
/// the attachment owns and keeps until the claim ends, so `own()` may be
/// called from any thread, a short-lived one included: Windows cancels a
/// thread's pending I/O when the thread exits, and the thread that exits
/// is never the claim's.
///
/// The card's size is the driver's (its `Parameters` registry key, read
/// when the device starts): this host does not change it, and refuses a
/// resize (the design had the host write the key and restart the device;
/// see `windows-driver/README.md`). Channel names are accepted and kept
/// nowhere: the driver takes no channel names (its control device has no
/// request for them), so its endpoints show none.
pub struct WinCard {
    attached: Option<Attachment>,
    /// The card's (inputs, outputs) when it was handed over.
    handed: (usize, usize),
    /// The card's rate, as QUERY gave it.
    rate: u32,
}

impl WinCard {
    /// The card's counts in `attachment`'s region.
    fn counts(attachment: &Attachment) -> (usize, usize) {
        attachment
            .region
            .channels()
            .map_or((0, 0), |(i, o)| (i as usize, o as usize))
    }
}

impl CardHost for WinCard {
    type Io = WinIo;

    /// [`OwnError::Missing`] when the control device is not there (the
    /// driver not installed, or the device disabled). A BUSY with no owner
    /// named (the last attachment still ending) is tried again for up to
    /// [`ENDING_WAIT`] before it is told as the card being owned.
    fn own() -> Result<WinCard, OwnError> {
        let (attachment, rate) =
            past_ending(attach_card, ENDING_WAIT, ENDING_PAUSE).map_err(own_error)?;
        Ok(WinCard {
            attached: Some(attachment),
            handed: (0, 0),
            rate,
        })
    }

    /// The rate QUERY gave.
    fn rate(&self) -> u32 {
        self.rate
    }

    /// After [`CardHost::io`]: the channels it had then.
    fn channels(&self) -> (usize, usize) {
        self.attached.as_ref().map_or(self.handed, WinCard::counts)
    }

    fn most_channels(&self) -> usize {
        MOST_CHANNELS
    }

    /// Takes only the size the card has: the driver's channels are set in
    /// its registry key and take a device restart.
    fn set_channels(&mut self, inputs: usize, outputs: usize) -> Result<(), CardError> {
        let now = self.channels();
        match (inputs, outputs) == now {
            true => Ok(()),
            false => Err(CardError::refused(resize_refused(now, (inputs, outputs)))),
        }
    }

    /// Accepted and kept nowhere: the driver takes no channel names.
    fn set_names(&mut self, _: &[(u32, String)], _: &[(u32, String)]) -> Result<(), CardError> {
        Ok(())
    }

    fn clear_names(&mut self) -> Result<(), CardError> {
        Ok(())
    }

    fn io(&mut self) -> Result<WinIo, CardError> {
        let attachment = self
            .attached
            .take()
            .ok_or_else(|| CardError::other("the card was handed over already"))?;
        self.handed = WinCard::counts(&attachment);
        WinIo::new(attachment)
            .ok_or_else(|| CardError::other("the Anyway Card's region changed while it was owned"))
    }
}

/// What a resize the host cannot make is refused with: the size `now`,
/// the size asked for, and how the card is sized instead.
fn resize_refused(now: (usize, usize), asked: (usize, usize)) -> String {
    format!(
        "the Anyway Card for Windows has {} in, {} out; it is sized by its driver's registry \
         key (HKLM\\SYSTEM\\CurrentControlSet\\Services\\AnywayCard\\Parameters, Inputs and \
         Outputs) and a restart of the device, not by this program, so {} in, {} out cannot \
         be had here",
        now.0, now.1, asked.0, asked.1
    )
}

/// The card's region as the real-time side reads and writes it, timed on
/// the performance counter through a [`QpcClock`]. Everything but `new`
/// runs on the real-time thread: loads, stores and clock reads only.
pub(crate) struct RegionIo {
    region: Region,
    gen: u32,
    channels: (usize, usize),
    clock: QpcClock,
    /// The card's latest time read, for a read that gave up (the driver
    /// was writing it on each try).
    last: Cell<CardTime>,
    epoch: Cell<u32>,
    lead: Cell<u32>,
    lag: Cell<u32>,
    /// The driver's count of missed input frames when this side took the
    /// region (0: the driver counts per attach).
    missing_at_start: u64,
}

impl RegionIo {
    /// Off the real-time thread: the region as it is now, or None while it
    /// is being changed.
    pub(crate) fn new(region: Region, clock: QpcClock) -> Option<RegionIo> {
        let gen = region.generation();
        let (inputs, outputs) = region.channels()?;
        let io = RegionIo {
            region,
            gen,
            channels: (inputs as usize, outputs as usize),
            clock,
            last: Cell::new(region.card_time()),
            epoch: Cell::new(0),
            lead: Cell::new(WIN_INPUT_LEAD),
            lag: Cell::new(WIN_OUTPUT_LAG),
            missing_at_start: region.input_missing(),
        };
        io.take_timing(true);
        Some(io)
    }

    /// The driver's lead and lag, raised to this side's least
    /// ([`WIN_INPUT_LEAD`], [`WIN_OUTPUT_LAG`]), when its epoch moved (or
    /// `always`).
    fn take_timing(&self, always: bool) {
        let Some(timing) = self.region.timing() else {
            return;
        };
        if always || timing.epoch != self.epoch.get() {
            self.lead.set(timing.input_lead.max(WIN_INPUT_LEAD));
            self.lag.set(timing.output_lag.max(WIN_OUTPUT_LAG));
            self.epoch.set(timing.epoch);
        }
    }

    fn time(&self) -> CardTime {
        if let Some(time) = self.region.card_time_rt() {
            self.last.set(time);
        }
        self.last.get()
    }
}

impl CardIo for RegionIo {
    fn channels(&self) -> (usize, usize) {
        self.channels
    }

    fn input_lead(&self) -> u32 {
        self.lead.get()
    }

    fn output_lag(&self) -> u32 {
        self.lag.get()
    }

    fn output_wait(&self) -> u32 {
        WIN_OUTPUT_REACH.saturating_sub(self.lag.get())
    }

    /// The driver's output head.
    fn output_written(&self) -> Option<u64> {
        Some(self.region.output_head())
    }

    fn timing_epoch(&self) -> u32 {
        self.take_timing(false);
        self.epoch.get()
    }

    /// Reads the two clocks side by side.
    fn tick(&self, _: u64) {
        self.clock.refresh();
    }

    fn frame_at(&self, local_ns: i64) -> f64 {
        let time = self.time();
        match time.ticks_per_frame.is_finite() && time.ticks_per_frame > 0.0 {
            true => time.frame_at(self.clock.ticks_at(local_ns)),
            // No time published yet: the card stands at its frame.
            false => time.frame as f64,
        }
    }

    fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
        self.region.publish_target(
            ClockTarget {
                host_ticks: self.clock.ticks_at(local_ns),
                frame,
                ratio,
            },
            (self.clock.now)(),
        );
    }

    fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
        self.region
            .put_input(self.gen, frame, samples)
            .map_err(|_| Stale)
    }

    /// Also notes, for a read the ring filled, how many frames the driver
    /// had written past its end ([`WinCardStats::least_output_margin`]).
    fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
        let held = self
            .region
            .take_output(self.gen, frame, out)
            .map_err(|_| Stale)?;
        let frames = out.len() / self.channels.1.max(1);
        if frames > 0 && held == frames {
            let end = frame + frames as u64;
            stats::output_margin(self.region.output_head().saturating_sub(end));
        }
        Ok(held)
    }

    /// The input frames the driver missed since this side took the
    /// region. The card's clock runs while the device is started, with or
    /// without a program playing: never idle.
    fn health(&self) -> CardHealth {
        let missing = self.region.input_missing();
        CardHealth::new(missing.saturating_sub(self.missing_at_start), false)
    }
}

/// The Anyway Card on the real-time thread: the attachment and its region.
/// A region whose ATTACH ended is stale ([`Stale`]): the driver let it go
/// (this process closed the device, the device restarted for a channel
/// change, or was removed), and attaching again is a new ATTACH
/// ([`Reattach`]).
pub struct WinIo {
    // The region's side goes before the attachment that holds its memory.
    io: RegionIo,
    attachment: Attachment,
}

impl WinIo {
    /// Off the real-time thread.
    fn new(attachment: Attachment) -> Option<WinIo> {
        let io = RegionIo::new(attachment.region, QpcClock::system())?;
        Some(WinIo { io, attachment })
    }

    fn live(&self) -> Result<(), Stale> {
        match self.attachment.ended() {
            true => Err(Stale),
            false => Ok(()),
        }
    }
}

impl Reattach for WinIo {
    /// Ends the old ATTACH (it has ended already, unless the region changed
    /// under it), then attaches again.
    fn reattach(&mut self) -> Reattached {
        self.attachment.end();
        let attachment = match attach_card() {
            Ok((attachment, _)) => attachment,
            Err(refusal) => return reattach_refused(refusal),
        };
        match RegionIo::new(attachment.region, QpcClock::system()) {
            Some(io) => {
                let (inputs, outputs) = io.channels;
                // The old region's side goes before its memory does.
                self.io = io;
                self.attachment = attachment;
                Reattached::Counts(inputs, outputs)
            }
            None => Reattached::Unavailable,
        }
    }
}

impl CardIo for WinIo {
    fn channels(&self) -> (usize, usize) {
        self.io.channels()
    }

    fn input_lead(&self) -> u32 {
        self.io.input_lead()
    }

    fn output_lag(&self) -> u32 {
        self.io.output_lag()
    }

    fn output_wait(&self) -> u32 {
        self.io.output_wait()
    }

    fn output_written(&self) -> Option<u64> {
        self.io.output_written()
    }

    fn timing_epoch(&self) -> u32 {
        self.io.timing_epoch()
    }

    fn tick(&self, now_local_ns: u64) {
        self.io.tick(now_local_ns);
    }

    fn frame_at(&self, local_ns: i64) -> f64 {
        self.io.frame_at(local_ns)
    }

    fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
        self.io.publish_line(local_ns, frame, ratio);
    }

    fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
        self.live()?;
        self.io.write_input(frame, samples)
    }

    fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
        self.live()?;
        self.io.read_output(frame, out)
    }

    fn health(&self) -> CardHealth {
        self.io.health()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_card_layout::{Init, KernelView, FLAG_KERNEL_CLAIM};

    /// Counter ticks a second in these tests (a performance counter at
    /// 10 MHz, as Windows gives on this bench and under Hyper-V).
    const TPS: u64 = 10_000_000;

    thread_local! {
        static LOCAL: Cell<i64> = const { Cell::new(0) };
        static COUNTER: Cell<u64> = const { Cell::new(0) };
        static BRACKET: Cell<i64> = const { Cell::new(0) };
    }

    /// The test's two clocks, read as a pair: local, counter, local plus
    /// the bracket.
    fn read() -> (i64, u64, i64) {
        let local = LOCAL.get();
        (local, COUNTER.get(), local + BRACKET.get())
    }

    fn counter() -> u64 {
        COUNTER.get()
    }

    /// Sets the test's clocks: local time `local`, the counter at `ticks`.
    fn at(local: i64, ticks: u64) {
        LOCAL.set(local);
        COUNTER.set(ticks);
    }

    fn clock() -> QpcClock {
        QpcClock::new(TPS, read, counter)
    }

    #[test]
    fn local_time_becomes_counter_ticks_across_the_clocks_difference() {
        BRACKET.set(0);
        // Local 5 s while the counter says 0.1 s.
        at(5_000_000_000, 1_000_000);
        let clock = clock();
        assert_eq!(clock.ticks_at(5_000_000_000), 1_000_000);
        assert_eq!(clock.ticks_at(6_000_000_000), 11_000_000);
        // To the nearest tick of 100 ns.
        assert_eq!(clock.ticks_at(5_000_000_049), 1_000_000);
        assert_eq!(clock.ticks_at(5_000_000_050), 1_000_001);
        // Before the counter's start: its start.
        assert_eq!(clock.ticks_at(0), 0);
        // The middle of a bracket is where the counter was read.
        BRACKET.set(400);
        at(5_000_000_000, 1_000_000);
        assert_eq!(super::tests::clock().ticks_at(5_000_000_200), 1_000_000);
    }

    #[test]
    fn the_readings_rounding_leaves_the_difference_and_a_step_moves_it() {
        BRACKET.set(200);
        at(5_000_000_000, 1_000_000);
        let clock = clock();
        let before = clock.ticks_at(7_000_000_000);
        // A pass later, the pair is 300 ns off the first: rounding of two
        // 100 ns counts, not a move of the clocks. Kept.
        at(5_001_000_300, 1_010_000);
        clock.refresh();
        assert_eq!(clock.ticks_at(7_000_000_000), before);
        // The machine slept 2 s: unbiased interrupt time left it out, the
        // counter did not. Taken at once.
        at(5_002_000_000, 1_020_000 + 2 * TPS);
        clock.refresh();
        assert_eq!(clock.ticks_at(7_000_000_000), before + 2 * TPS);
        // A pair read across a preemption (a bracket of 50 us) says
        // nothing exact: not taken.
        BRACKET.set(50_000);
        at(5_003_000_000, 1_030_000);
        clock.refresh();
        assert_eq!(clock.ticks_at(7_000_000_000), before + 2 * TPS);
    }

    thread_local! {
        /// Pairs `scripted` gives, in order (then the last one again).
        static PAIRS: std::cell::RefCell<Vec<(i64, u64, i64)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn scripted() -> (i64, u64, i64) {
        PAIRS.with_borrow_mut(|pairs| match pairs.len() {
            0 => (0, 0, 0),
            1 => pairs[0],
            _ => pairs.remove(0),
        })
    }

    /// A pair at true difference 0 (local = counter in ns), its midpoint
    /// `off` ns away from it, the bracket `bracket` ns wide.
    fn pair(local: i64, off: i64, bracket: i64) -> (i64, u64, i64) {
        let before = local + off - bracket / 2;
        (before, (local / 100) as u64, before + bracket)
    }

    #[test]
    fn the_first_difference_is_the_narrowest_pair_of_several() {
        // Measured on the bench: a first pair 2.7 us off the difference
        // every later pair gave, a step that unsettles the card's rate
        // for its first seconds.
        let mut pairs = vec![pair(1_000_000_000, 2_700, 9_000)];
        pairs.extend((1..FIRST_PAIRS as i64).map(|k| pair(1_000_000_000 + k * 1_000, 0, 400)));
        PAIRS.set(pairs);
        let clock = QpcClock::new(TPS, scripted, counter);
        assert_eq!(clock.offset_ns(), 0);
    }

    #[test]
    fn a_wide_pair_moves_nothing_and_a_narrow_one_moves_the_difference_a_little() {
        PAIRS.set(vec![pair(1_000_000_000, 0, 200)]);
        let clock = QpcClock::new(TPS, scripted, counter);
        assert_eq!(clock.offset_ns(), 0);
        // Under the old 20 us bracket, 3 us off: not taken.
        PAIRS.set(vec![pair(1_001_000_000, 3_000, 8_000)]);
        clock.refresh();
        assert_eq!(clock.offset_ns(), 0);
        // Narrow and 4 us off: 1/4096 of the way, 1 ns; no jump.
        PAIRS.set(vec![pair(1_002_000_000, 4_096, PAIR_BRACKET_NS)]);
        clock.refresh();
        assert_eq!(clock.offset_ns(), 1);
        assert_eq!(clock.jumps.get(), 0);
    }

    #[test]
    fn a_slow_drift_is_followed_without_a_step_and_a_jump_is_taken_at_once() {
        PAIRS.set(vec![pair(1_000_000_000, 0, 200)]);
        let clock = QpcClock::new(TPS, scripted, counter);
        // The clocks drift 1 us a second (1 ppm, far more than measured),
        // a pair a millisecond: the held difference never moves by more
        // than a nanosecond a pass, and keeps within a few us of the pairs.
        let mut previous = clock.offset_ns();
        let mut biggest_move = 0;
        for ms in 1..=20_000i64 {
            PAIRS.set(vec![pair(1_000_000_000 + ms * 1_000_000, ms, 200)]);
            clock.refresh();
            biggest_move = biggest_move.max((clock.offset_ns() - previous).abs());
            previous = clock.offset_ns();
        }
        assert!(biggest_move <= 1, "{biggest_move} ns in a pass");
        // 20 us of drift, followed about 4 s (4 us) behind.
        let behind = 20_000 - clock.offset_ns();
        assert!((3_000..=5_000).contains(&behind), "{behind} ns behind");
        assert_eq!(clock.jumps.get(), 0);
        // A sleep of 2 s: taken at once, and counted.
        PAIRS.set(vec![pair(1_030_000_000, 2_000_000_000, 200)]);
        clock.refresh();
        assert_eq!(clock.offset_ns(), 2_000_000_000);
        assert_eq!(clock.jumps.get(), 1);
    }

    #[test]
    fn a_busy_card_with_no_owner_is_tried_again_and_one_with_an_owner_is_not() {
        let busy = |owner| Refusal::Attach {
            error: AttachError::Refused(ERROR_BUSY),
            owner,
        };
        // Ending (owner 0, or none named): tried until it gives the card.
        let mut tries = 0;
        let got = past_ending(
            || {
                tries += 1;
                match tries {
                    1 => Err(busy(Some(0))),
                    2 => Err(busy(None)),
                    _ => Ok("card"),
                }
            },
            Duration::from_secs(5),
            Duration::from_millis(1),
        );
        assert_eq!((got, tries), (Ok("card"), 3));
        // Owned by a named process: said at once.
        let mut tries = 0;
        let got: Result<(), _> = past_ending(
            || {
                tries += 1;
                Err(busy(Some(4242)))
            },
            Duration::from_secs(5),
            Duration::from_millis(1),
        );
        assert_eq!((got, tries), (Err(busy(Some(4242))), 1));
        // Ending for longer than the wait: its last answer, after the wait.
        let start = Instant::now();
        let got: Result<(), _> = past_ending(
            || Err(busy(Some(0))),
            Duration::from_millis(30),
            Duration::from_millis(5),
        );
        assert_eq!(got, Err(busy(Some(0))));
        assert!(start.elapsed() >= Duration::from_millis(30));
        // Another refusal: said at once.
        let mut tries = 0;
        let got: Result<(), _> = past_ending(
            || {
                tries += 1;
                Err(Refusal::Open(ERROR_FILE_NOT_FOUND))
            },
            Duration::from_secs(5),
            Duration::from_millis(1),
        );
        assert_eq!((got, tries), (Err(Refusal::Open(ERROR_FILE_NOT_FOUND)), 1));
    }

    #[test]
    fn query_rules_out_a_stopped_device_and_another_layout() {
        let card = abi::CardInfo {
            abi: abi::ABI,
            layout_version: LAYOUT_VERSION,
            region_bytes: REGION_BYTES as u64,
            status: abi::STATUS_STARTED,
            sample_rate: 48_000,
            ..abi::CardInfo::default()
        };
        assert_eq!(unattachable(&card), None);
        let stopped = abi::CardInfo { status: 0, ..card };
        assert!(unattachable(&stopped).unwrap().contains("not started"));
        let other = abi::CardInfo {
            layout_version: LAYOUT_VERSION + 1,
            ..card
        };
        assert!(unattachable(&other).unwrap().contains("layout"));
        let bigger = abi::CardInfo {
            region_bytes: REGION_BYTES as u64 * 2,
            ..card
        };
        assert!(unattachable(&bigger).unwrap().contains("bytes"));
        let OwnError::Other(words) = own_error(Refusal::Device("the words".into())) else {
            panic!("said in words");
        };
        assert_eq!(words, "the words");
    }

    /// A region in fresh pages as the driver sets one up at ATTACH, with
    /// the driver's side of it.
    fn attached(inputs: u32, outputs: u32) -> (Pages, KernelView, Region) {
        let pages = Pages::new().unwrap();
        let init = Init {
            inputs,
            outputs,
            instance: 7,
            host_clock: HOST_CLOCK_QPC,
            input_lead: 144,
            ticks_per_second: TPS,
            output_lag: 144,
            flags: FLAG_KERNEL_CLAIM,
            owner: u64::from(std::process::id()),
        };
        // SAFETY: REGION_BYTES of fresh pages, kept with the view.
        let kernel = unsafe { KernelView::init(pages.0, REGION_BYTES, &init) }.unwrap();
        // SAFETY: as above.
        let region = unsafe { Region::open_with_clock(pages.0, HOST_CLOCK_QPC) }.unwrap();
        (pages, kernel, region)
    }

    /// The card's time as the driver publishes it: frame 48,000 at counter
    /// tick 1,000,000, at exactly 48 kHz.
    fn card_time() -> CardTime {
        CardTime {
            host_ticks: 1_000_000,
            frame: 48_000,
            ticks_per_frame: TPS as f64 / 48_000.0,
        }
    }

    #[test]
    fn the_card_is_read_on_the_drivers_time_at_local_time() {
        BRACKET.set(0);
        // The counter's tick 1,000,000 is local 5.1 s.
        at(5_100_000_000, 1_000_000);
        let (_pages, mut kernel, region) = attached(2, 4);
        let io = RegionIo::new(region, clock()).unwrap();
        assert_eq!(io.channels(), (2, 4));
        // No time published yet: the card stands at its frame (0).
        assert_eq!(io.frame_at(5_100_000_000), 0.0);
        kernel.publish_card_time(card_time());
        assert_eq!(io.frame_at(5_100_000_000), 48_000.0);
        assert_eq!(io.frame_at(5_101_000_000), 48_048.0);
        assert_eq!(io.frame_at(5_099_000_000), 47_952.0);
    }

    #[test]
    fn the_line_reaches_the_driver_in_counter_ticks_with_a_fresh_heartbeat() {
        BRACKET.set(0);
        at(5_100_000_000, 1_000_000);
        let (_pages, kernel, region) = attached(2, 2);
        let io = RegionIo::new(region, clock()).unwrap();
        io.publish_line(5_200_000_000, 52_800.5, 1.0001);
        let target = kernel
            .target_at(1_000_000, TPS as f64)
            .expect("a fresh target");
        assert_eq!(target.host_ticks, 2_000_000);
        assert_eq!(target.frame, 52_800.5);
        assert_eq!(target.ratio, 1.0001);
        // The heartbeat is the counter when published: 0.5 s on, the
        // driver takes the target as stale.
        assert!(kernel
            .target_at(1_000_000 + TPS / 2 + 1, TPS as f64)
            .is_none());
    }

    #[test]
    fn inputs_and_outputs_go_through_the_drivers_rings() {
        BRACKET.set(0);
        at(5_100_000_000, 1_000_000);
        let (_pages, mut kernel, region) = attached(2, 4);
        let io = RegionIo::new(region, clock()).unwrap();
        let input: Vec<f32> = (0..2 * 48).map(|i| i as f32 / 1024.0).collect();
        io.write_input(10_000, &input).unwrap();
        let mut heard = vec![9.0; 2 * 48];
        assert_eq!(kernel.take_input_at(10_000, &mut heard), 0);
        assert_eq!(heard, input);

        let played: Vec<f32> = (0..4 * 48).map(|i| -(i as f32) / 2048.0).collect();
        kernel.put_output_at(20_000, &played);
        let mut out = vec![9.0; 4 * 96];
        assert_eq!(io.read_output(20_000, &mut out), Ok(48));
        assert_eq!(&out[..4 * 48], &played[..]);
        assert!(out[4 * 48..].iter().all(|s| *s == 0.0));

        // Frames the driver asked for that were not written count as
        // missed, from when this side took the region.
        assert_eq!(io.health().input_missing, 0);
        assert_eq!(kernel.take_input_at(30_000, &mut heard), 48);
        assert_eq!(io.health().input_missing, 48);
        assert!(!io.health().idle);
    }

    #[test]
    fn the_drivers_lead_and_lag_are_kept_no_shorter_than_this_sides_least() {
        BRACKET.set(0);
        at(5_100_000_000, 1_000_000);
        let (_pages, mut kernel, region) = attached(2, 2);
        let io = RegionIo::new(region, clock()).unwrap();
        // The driver's 144 and 144, raised.
        assert_eq!(
            (io.input_lead(), io.output_lag()),
            (WIN_INPUT_LEAD, WIN_OUTPUT_LAG)
        );
        let epoch = io.timing_epoch();
        // Longer ones are taken as the driver gives them, under a new epoch.
        kernel.publish_timing(600, 1_000);
        let moved = io.timing_epoch();
        assert_ne!(moved, epoch);
        assert_eq!((io.input_lead(), io.output_lag()), (600, 1_000));
        assert_eq!(io.timing_epoch(), moved);
        kernel.publish_timing(100, 100);
        assert_ne!(io.timing_epoch(), moved);
        assert_eq!(
            (io.input_lead(), io.output_lag()),
            (WIN_INPUT_LEAD, WIN_OUTPUT_LAG)
        );
    }

    #[test]
    fn the_least_lead_reads_receives_under_the_commands_default_link_offset() {
        // The bridge's least delay: the lead, a packet and 2 ms.
        let least = crate::rt::least_delay(WIN_INPUT_LEAD, crate::CardFormat::DEFAULT);
        assert_eq!(least, 384);
        assert!(least < 480, "8 ms, under 10 ms");
    }

    #[test]
    fn a_refusal_is_said_as_the_bridge_says_it() {
        assert_eq!(
            own_error(Refusal::Open(ERROR_FILE_NOT_FOUND)),
            OwnError::Missing
        );
        assert_eq!(
            own_error(Refusal::Open(ERROR_PATH_NOT_FOUND)),
            OwnError::Missing
        );
        let OwnError::Other(words) = own_error(Refusal::Open(ERROR_ACCESS_DENIED)) else {
            panic!("access denied is said in words");
        };
        assert!(words.contains("elevated"), "{words}");
        let busy = |owner| Refusal::Attach {
            error: AttachError::Refused(ERROR_BUSY),
            owner,
        };
        assert_eq!(own_error(busy(Some(4242))), OwnError::owned(Some(4242)));
        assert_eq!(own_error(busy(Some(0))), OwnError::owned(None));
        assert_eq!(own_error(busy(None)), OwnError::owned(None));
        let OwnError::Other(words) = own_error(Refusal::Attach {
            error: AttachError::Refused(21),
            owner: None,
        }) else {
            panic!("another refusal is said in words");
        };
        assert!(words.contains("Win32 error 21"), "{words}");

        // Attaching again: busy with an owner named is busy; busy with
        // none (the last attachment still ending) and anything else is
        // tried again.
        assert_eq!(
            reattach_refused(busy(Some(4242))),
            Reattached::Busy(Some(4242))
        );
        assert_eq!(reattach_refused(busy(Some(0))), Reattached::Unavailable);
        assert_eq!(reattach_refused(busy(None)), Reattached::Unavailable);
        assert_eq!(
            reattach_refused(Refusal::Open(ERROR_FILE_NOT_FOUND)),
            Reattached::Unavailable
        );
        assert_eq!(
            reattach_refused(Refusal::Attach {
                error: AttachError::Refused(1617),
                owner: None
            }),
            Reattached::Unavailable
        );
    }

    #[test]
    fn the_card_is_sized_by_its_driver_not_by_the_host() {
        let mut card = WinCard {
            attached: None,
            handed: (2, 2),
            rate: 48_000,
        };
        assert_eq!(card.set_channels(2, 2), Ok(()));
        let Err(CardError::Refused(words)) = card.set_channels(8, 2) else {
            panic!("a resize is refused");
        };
        assert!(words.contains("2 in, 2 out"), "{words}");
        assert!(words.contains("8 in, 2 out"), "{words}");
        assert!(words.contains("AnywayCard\\Parameters"), "{words}");
        assert_eq!(card.set_names(&[(1, "Left".into())], &[]), Ok(()));
        assert_eq!(card.clear_names(), Ok(()));
        assert_eq!(card.most_channels(), 256);
        assert_eq!(card.rate(), 48_000);
    }

    // The tests below need the card installed, started and not owned, and
    // an elevated process: `cargo test -p anyway-card-bridge --lib win --
    // --ignored --test-threads 1` on the bench.

    #[test]
    #[ignore = "needs the installed Anyway Card and an elevated process"]
    fn the_installed_card_is_owned_once_runs_and_is_released() {
        let mut card = WinCard::own().expect("the card");
        let (inputs, outputs) = card.channels();
        assert!(inputs >= 2 && outputs >= 2, "{inputs} {outputs}");
        // A second owner, even this process through another handle, is
        // refused while the first holds the card.
        assert_eq!(
            WinCard::own().err(),
            Some(OwnError::owned(Some(std::process::id())))
        );
        let mut io = card.io().unwrap();
        assert_eq!(card.channels(), (inputs, outputs));
        // The card's clock runs at 48 kHz on local time.
        let t0 = local_now_ns();
        io.tick(t0 as u64);
        let f0 = io.frame_at(t0);
        std::thread::sleep(Duration::from_millis(200));
        let t1 = local_now_ns();
        io.tick(t1 as u64);
        let f1 = io.frame_at(t1);
        let rate = (f1 - f0) / ((t1 - t0) as f64 * 1e-9);
        assert!((rate - 48_000.0).abs() < 48.0, "{rate} frames a second");
        // Ended under it, the card is stale; attached again, it is back.
        io.attachment.end();
        let mut out = vec![0.0; outputs * 48];
        assert_eq!(io.read_output(f1 as u64, &mut out), Err(Stale));
        assert_eq!(
            io.write_input(f1 as u64, &vec![0.0; inputs * 48]),
            Err(Stale)
        );
        assert_eq!(io.reattach(), Reattached::Counts(inputs, outputs));
        assert!(io.read_output(f1 as u64, &mut out).is_ok());
        drop(io);
        drop(card);
        // Released: the next owner gets it, even at once (a BUSY while the
        // last attachment ends is tried again).
        drop(WinCard::own().expect("the card again"));
    }

    #[test]
    #[ignore = "needs the installed Anyway Card and an elevated process"]
    fn the_claim_outlives_the_thread_that_owned_the_card() {
        // Owned on a thread that then ends: the ATTACH is the attachment's
        // own thread's, so the claim holds.
        let card = std::thread::spawn(|| WinCard::own().expect("the card"))
            .join()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let mut card = card;
        let io = card.io().unwrap();
        assert!(!io.attachment.ended(), "the claim ended with the thread");
        assert_eq!(owner_now(), Some(std::process::id()));
        drop(io);
        drop(card);
        assert_eq!(owner_now(), Some(0));
    }

    #[test]
    #[ignore = "a measurement of this machine's clocks (5 s, or CLOCK_PAIR_SECS)"]
    fn the_local_clock_and_the_counter_keep_their_difference() {
        let seconds = std::env::var("CLOCK_PAIR_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5);
        let clock = QpcClock::system();
        let per_second = clock.per_second;
        let first = clock.offset_ns();
        let (mut least, mut most, mut widest, mut wide) = (i64::MAX, i64::MIN, 0, 0u64);
        let (mut held_least, mut held_most) = (first, first);
        let start = Instant::now();
        let mut last = first;
        while start.elapsed() < Duration::from_secs(seconds) {
            let (before, ticks, after) = read_pair();
            widest = widest.max(after - before);
            if after - before <= PAIR_BRACKET_NS {
                last = clock.offset_of(before, ticks, after);
                least = least.min(last);
                most = most.max(last);
            } else {
                wide += 1;
            }
            clock.refresh();
            held_least = held_least.min(clock.offset_ns());
            held_most = held_most.max(clock.offset_ns());
            std::thread::sleep(Duration::from_millis(1));
        }
        eprintln!(
            "counter {per_second} Hz; local - counter over {seconds} s: first {first} ns, \
             pairs' spread {} ns, last pair - first {} ns; held difference {} to {} ns \
             ({} ns), ending {} ns; {} jumps; widest bracket {widest} ns, {wide} pairs over \
             {PAIR_BRACKET_NS} ns",
            most - least,
            last - first,
            held_least,
            held_most,
            held_most - held_least,
            clock.offset_ns(),
            clock.jumps.get()
        );
        assert_eq!(clock.jumps.get(), 0);
    }
}
