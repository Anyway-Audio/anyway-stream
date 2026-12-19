// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The control device, the attachment and the three owner modes.

use crate::abi::{self, AttachIn, CardInfo};
use crate::lagstat::{LagStats, Sample};
use crate::plan::{copy_from, Rng, Schedule};
use crate::rtlog::{self, Producer};
use crate::{FuzzArgs, LagArgs, LoopArgs};
use anyway_card_layout::{
    offsets, ClockTarget, OpenError, Region, HOST_CLOCK_QPC, REGION_BYTES, RING_FRAMES, SAMPLE_RATE,
};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, GENERIC_READ,
    GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, VirtualAlloc, VirtualFree, VirtualProtect,
    FILE_MAP_ALL_ACCESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_PROTECTION_FLAGS,
    PAGE_READONLY, PAGE_READWRITE,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, CreateEventW, GetCurrentThread, SetThreadPriority,
    WaitForSingleObject, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

const ERROR_SUCCESS: u32 = 0;
const ERROR_NOT_READY: u32 = 21;
const ERROR_BUSY: u32 = 170;
const ERROR_OPERATION_ABORTED: u32 = 995;
const ERROR_DEVICE_REMOVED: u32 = 1617;
/// Not a Win32 code: a thread that sent a request panicked (review M-5).
const SENDER_PANICKED: u32 = u32::MAX;

pub fn qpc() -> u64 {
    let mut v = 0i64;
    // SAFETY: a valid out pointer; cannot fail on Windows XP or later.
    let _ = unsafe { QueryPerformanceCounter(&mut v) };
    v as u64
}

fn qpc_frequency() -> u64 {
    let mut v = 0i64;
    // SAFETY: as above.
    let _ = unsafe { QueryPerformanceFrequency(&mut v) };
    v.max(1) as u64
}

/// winbase.h's `HasOverlappedIoCompleted` macro: `Internal !=
/// STATUS_PENDING` (0x103). Learn: call it only after the request returned
/// ERROR_IO_PENDING, which `Attachment::attach` checks. The I/O manager
/// writes `Internal` on completion, hence the volatile read.
fn has_overlapped_io_completed(ov: &OVERLAPPED) -> bool {
    const STATUS_PENDING: usize = 0x103;
    // SAFETY: a plain read of a field of a live OVERLAPPED.
    unsafe { std::ptr::addr_of!(ov.Internal).read_volatile() != STATUS_PENDING }
}

/// The Win32 error code inside a windows-rs error.
fn win32(e: &windows::core::Error) -> u32 {
    let h = e.code().0 as u32;
    if h & 0xFFFF_0000 == 0x8007_0000 {
        h & 0xFFFF
    } else {
        h
    }
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a handle this program opened and closes once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: a kernel handle may be used from any thread.
unsafe impl Send for Owned {}

/// A handle to the control device, opened for overlapped I/O.
pub struct Card(Owned);

impl Card {
    pub fn open() -> Result<Card, String> {
        Card::open_with(GENERIC_READ.0 | GENERIC_WRITE.0)
    }

    /// Opens with the given access (the fuzz also opens read-only).
    pub fn open_with(access: u32) -> Result<Card, String> {
        // SAFETY: constant name; no security attributes or template.
        let h = unsafe {
            CreateFileW(
                w!(r"\\.\AnywayCard"),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .map_err(|e| {
            format!("open \\\\.\\AnywayCard: {e} (run elevated; is the driver installed?)")
        })?;
        Ok(Card(Owned(h)))
    }

    fn handle(&self) -> HANDLE {
        self.0 .0
    }

    /// Sends one I/O control and waits for it, at most `wait` if given (then
    /// it is cancelled). Returns the Win32 status and the bytes returned.
    ///
    /// # Safety
    /// The buffers must be valid for their lengths until this returns.
    unsafe fn ioctl_raw(
        &self,
        code: u32,
        input: *const u8,
        input_len: u32,
        output: *mut u8,
        output_len: u32,
        wait: Option<Duration>,
    ) -> (u32, u32) {
        let event = match CreateEventW(None, true, false, None) {
            Ok(e) => Owned(e),
            Err(e) => return (win32(&e), 0),
        };
        let mut ov = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        let r = DeviceIoControl(
            self.handle(),
            code,
            (!input.is_null()).then_some(input as *const c_void),
            input_len,
            (!output.is_null()).then_some(output as *mut c_void),
            output_len,
            None,
            Some(&mut ov),
        );
        if let Err(e) = r {
            if win32(&e) != ERROR_IO_PENDING.0 {
                return (win32(&e), 0);
            }
            if let Some(wait) = wait {
                if WaitForSingleObject(event.0, wait.as_millis() as u32).0 != 0 {
                    let _ = CancelIoEx(self.handle(), Some(&ov));
                }
            }
        }
        let mut bytes = 0u32;
        match GetOverlappedResult(self.handle(), &ov, &mut bytes, true) {
            Ok(()) => (ERROR_SUCCESS, bytes),
            Err(e) => (win32(&e), bytes),
        }
    }

    pub fn query(&self) -> Result<CardInfo, String> {
        let mut info = CardInfo::default();
        // SAFETY: info outlives the call.
        let (status, bytes) = unsafe {
            self.ioctl_raw(
                abi::IOCTL_QUERY,
                std::ptr::null(),
                0,
                (&mut info as *mut CardInfo).cast(),
                abi::CARD_INFO_BYTES as u32,
                None,
            )
        };
        if status != ERROR_SUCCESS || bytes as usize != abi::CARD_INFO_BYTES {
            return Err(format!("QUERY: Win32 error {status}, {bytes} bytes"));
        }
        if info.abi != abi::ABI {
            return Err(format!(
                "QUERY: driver ABI {} (this tool: {})",
                info.abi,
                abi::ABI
            ));
        }
        Ok(info)
    }

    pub fn detach(&self) -> u32 {
        // SAFETY: no buffers.
        unsafe {
            self.ioctl_raw(
                abi::IOCTL_DETACH,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                None,
            )
            .0
        }
    }
}

/// Page-aligned memory from VirtualAlloc.
struct Pages {
    ptr: *mut u8,
}

impl Pages {
    fn new(bytes: usize) -> Result<Pages, String> {
        // SAFETY: a fresh allocation.
        let ptr = unsafe { VirtualAlloc(None, bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        if ptr.is_null() {
            return Err(format!("VirtualAlloc of {bytes} bytes failed"));
        }
        Ok(Pages { ptr: ptr.cast() })
    }

    /// Address space reserved but not committed: no page behind it.
    fn reserved(bytes: usize) -> Result<Pages, String> {
        // SAFETY: a fresh reservation.
        let ptr = unsafe { VirtualAlloc(None, bytes, MEM_RESERVE, PAGE_READWRITE) };
        if ptr.is_null() {
            return Err(format!("VirtualAlloc (reserve) of {bytes} bytes failed"));
        }
        Ok(Pages { ptr: ptr.cast() })
    }

    /// Committed pages made read-only.
    fn read_only(bytes: usize) -> Result<Pages, String> {
        let p = Pages::new(bytes)?;
        let mut old = PAGE_PROTECTION_FLAGS(0);
        // SAFETY: the pages just allocated.
        unsafe { VirtualProtect(p.ptr.cast(), bytes, PAGE_READONLY, &mut old) }
            .map_err(|e| format!("VirtualProtect: {e}"))?;
        Ok(p)
    }

    /// Releases the pages now (also while the driver still holds them).
    fn free(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: allocated by VirtualAlloc; released once.
            let _ = unsafe { VirtualFree(self.ptr.cast(), 0, MEM_RELEASE) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        self.free();
    }
}

// SAFETY: plain memory.
unsafe impl Send for Pages {}

/// The pending ATTACH and the region it maps.
pub struct Attachment {
    // Field order is drop order: the request ends (Drop) before the pages
    // are released and the handle closed.
    ov: Box<OVERLAPPED>,
    event: Owned,
    pages: Pages,
    pub card: Card,
    pub region: Region,
    pub info: CardInfo,
    done: Option<u32>,
}

// SAFETY: the OVERLAPPED is only touched by the thread that owns this.
unsafe impl Send for Attachment {}

#[derive(Debug)]
pub enum AttachError {
    /// The Win32 status of the failed ATTACH.
    Refused(u32),
    Other(String),
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttachError::Refused(code) => write!(f, "ATTACH refused: Win32 error {code}"),
            AttachError::Other(s) => f.write_str(s),
        }
    }
}

impl Attachment {
    pub fn attach(card: Card) -> Result<Attachment, AttachError> {
        let info = card.query().map_err(AttachError::Other)?;
        let pages = Pages::new(REGION_BYTES).map_err(AttachError::Other)?;
        // SAFETY: no security attributes, unnamed.
        let event = Owned(
            unsafe { CreateEventW(None, true, false, None) }
                .map_err(|e| AttachError::Other(format!("CreateEvent: {e}")))?,
        );
        let mut ov = Box::new(OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        });
        let input = AttachIn {
            abi: abi::ABI,
            flags: 0,
        };
        // SAFETY: input is copied by the I/O manager (buffered input); the
        // output pages and the OVERLAPPED live in this Attachment until the
        // request has ended (Drop).
        let r = unsafe {
            DeviceIoControl(
                card.handle(),
                abi::IOCTL_ATTACH,
                Some((&input as *const AttachIn).cast()),
                abi::ATTACH_IN_BYTES as u32,
                Some(pages.ptr.cast()),
                REGION_BYTES as u32,
                None,
                Some(&mut *ov),
            )
        };
        match r {
            Ok(()) => return Err(AttachError::Other("ATTACH completed at once".into())),
            Err(e) if win32(&e) == ERROR_IO_PENDING.0 => {}
            Err(e) => return Err(AttachError::Refused(win32(&e))),
        }
        // SAFETY: REGION_BYTES of page-aligned memory, alive as long as the
        // Attachment; used only after the check below.
        let region = unsafe { Region::from_init(pages.ptr) };
        let mut attachment = Attachment {
            ov,
            event,
            pages,
            card,
            region,
            info,
            done: None,
        };
        // ioctl.h's success rule. ERROR_IO_PENDING alone does not mean the
        // driver kept the request: the framework can return it for a
        // request the driver has not run yet, which it may then refuse.
        // The driver stores the region's mark only once it has kept the
        // request, so wait for the mark, or for the request to end (a
        // refusal); then confirm with QUERY that this is the attach the
        // card names.
        let waited = Instant::now();
        loop {
            if let Some(code) = attachment.ended() {
                return Err(AttachError::Refused(code));
            }
            // SAFETY: as above.
            match unsafe { Region::open_with_clock(attachment.pages.ptr, HOST_CLOCK_QPC) } {
                Ok(_) => break,
                Err(OpenError::NotACard) => {}
                Err(e) => return Err(AttachError::Other(format!("the attached region: {e:?}"))),
            }
            if waited.elapsed() > Duration::from_secs(1) {
                return Err(AttachError::Other(
                    "ATTACH pending for 1 s without a region".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let now = attachment.card.query().map_err(AttachError::Other)?;
        if let Some(code) = attachment.ended() {
            return Err(AttachError::Refused(code));
        }
        if now.instance != attachment.region.instance() || now.owner_pid != std::process::id() {
            return Err(AttachError::Other(format!(
                "QUERY names another attach (instance {:#x}, pid {}; ours {:#x}, pid {})",
                now.instance,
                now.owner_pid,
                attachment.region.instance(),
                std::process::id()
            )));
        }
        attachment.info = now;
        Ok(attachment)
    }

    /// The ATTACH's Win32 status if it has completed (the attachment ended).
    /// Called every owner pass: the test is `HasOverlappedIoCompleted`,
    /// a read of the OVERLAPPED, and GetOverlappedResult runs only once
    /// the request has completed (so no error object is built per pass).
    pub fn ended(&mut self) -> Option<u32> {
        if self.done.is_none() && has_overlapped_io_completed(&self.ov) {
            let mut bytes = 0u32;
            // SAFETY: the OVERLAPPED of the request sent on this handle.
            match unsafe { GetOverlappedResult(self.card.handle(), &*self.ov, &mut bytes, false) } {
                Ok(()) => self.done = Some(ERROR_SUCCESS),
                Err(e) if win32(&e) == ERROR_IO_INCOMPLETE.0 => {}
                Err(e) => self.done = Some(win32(&e)),
            }
        }
        self.done
    }

    /// Cancels the ATTACH (if still pending) and waits for it to complete.
    pub fn end(&mut self) -> u32 {
        if self.ended().is_none() {
            // SAFETY: as above.
            unsafe {
                let _ = CancelIoEx(self.card.handle(), Some(&*self.ov));
                let mut bytes = 0u32;
                self.done = Some(
                    match GetOverlappedResult(self.card.handle(), &*self.ov, &mut bytes, true) {
                        Ok(()) => ERROR_SUCCESS,
                        Err(e) => win32(&e),
                    },
                );
            }
        }
        self.done.unwrap_or(ERROR_SUCCESS)
    }

    fn base(&self) -> *mut u8 {
        self.pages.ptr
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.end();
        let _ = &self.event;
    }
}

pub fn status() -> Result<i32, String> {
    let card = Card::open()?;
    let i = card.query()?;
    let freq = i.qpc_frequency.max(1) as f64;
    outln!("abi                 {}", i.abi);
    outln!("layout version      {}", i.layout_version);
    outln!("region bytes        {}", i.region_bytes);
    outln!(
        "started             {}",
        i.status & abi::STATUS_STARTED != 0
    );
    outln!("inputs / outputs    {} / {}", i.inputs, i.outputs);
    outln!("sample rate         {}", i.sample_rate);
    outln!(
        "formats             {:#x}{}",
        i.formats,
        if i.formats == abi::FORMATS_ALL {
            " (float32, PCM24-in-32, PCM16)"
        } else {
            ""
        }
    );
    outln!(
        "render / capture    {} / {}",
        abi::state_name(i.render_state),
        abi::state_name(i.capture_state)
    );
    outln!("owner pid           {}", i.owner_pid);
    outln!("instance            {:#x}", i.instance);
    outln!("input lead / lag    {} / {}", i.input_lead, i.output_lag);
    outln!("QPC frequency       {}", i.qpc_frequency);
    outln!("card frame          {}", i.card_frame);
    outln!("ticks / late        {} / {}", i.ticks, i.late_ticks);
    outln!(
        "longest tick        {:.1} us (copy thread)",
        i.max_tick_qpc as f64 * 1e6 / freq
    );
    outln!(
        "longest timer DPC   {:.1} us",
        i.max_dpc_qpc as f64 * 1e6 / freq
    );
    outln!("timer DPCs / >100us {} / {}", i.dpc_calls, i.dpc_slow);
    outln!("skipped frames      {}", i.skipped_frames);
    outln!("input missing       {}", i.input_missing);
    outln!("attaches            {}", i.attaches);
    Ok(0)
}

enum Stop {
    Done,
    Ended(u32),
}

/// Puts this thread in the MMCSS "Pro Audio" task and at time-critical
/// priority, as an audio engine's real-time thread would be.
fn real_time() {
    let mut index = 0u32;
    // SAFETY: a constant task name and a valid out pointer; the
    // registration lasts until the thread ends.
    unsafe {
        if AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index).is_err() {
            eprintln!("anyway-card-win: MMCSS Pro Audio unavailable");
        }
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

/// What the owner's real-time loop reports. It queues these (no I/O on
/// that thread); the logger thread prints them.
#[derive(Clone, Copy)]
enum Line {
    Attached {
        t: f64,
        after_ms: f64,
        instance: u64,
        inputs: u32,
        outputs: u32,
        lead: u32,
        lag: u32,
    },
    Detached {
        missing: u64,
        code: u32,
    },
    Ended {
        t: f64,
        code: u32,
    },
    Target {
        t: f64,
        qpc: u64,
        ppm: f64,
    },
    Zero {
        qpc: u64,
        frame: u64,
        tpf: f64,
        ppm: f64,
    },
    Status {
        t: f64,
        qpc: u64,
        head: u64,
        missing: u64,
        late: u64,
        longest_gap_ms: f64,
    },
    /// A pass (start to start) over [`PASS_GAP_LOG_MS`], with where the
    /// previous pass spent its time.
    PassGap {
        ms: f64,
        from: u64,
        to: u64,
        ended_ms: f64,
        copy_ms: f64,
        steer_ms: f64,
        sleep_ms: f64,
    },
}

/// A pass gap longer than this is logged with its breakdown.
const PASS_GAP_LOG_MS: u64 = 40;
/// Lines the loop can queue before the logger catches up.
const LOG_LINES: usize = 1024;

fn show(line: Line) {
    match line {
        Line::Attached {
            t,
            after_ms,
            instance,
            inputs,
            outputs,
            lead,
            lag,
        } => outln!(
            "attached            t={t:.3} s, {after_ms:.1} ms after start, pid {}, instance {instance:#x}, inputs {inputs}, outputs {outputs}, lead {lead} lag {lag}",
            std::process::id()
        ),
        Line::Detached { missing, code } => {
            outln!("detached            input_missing {missing}, ATTACH ended with {code}")
        }
        Line::Ended { t, code } => outln!(
            "attachment ended    t={t:.3} s, Win32 status {code}{}; attaching again",
            if code == ERROR_DEVICE_REMOVED {
                " (device removed)"
            } else {
                ""
            }
        ),
        Line::Target { t, qpc, ppm } => {
            outln!("target              t={t:.3} s qpc {qpc} ppm {ppm:+}")
        }
        Line::Zero {
            qpc,
            frame,
            tpf,
            ppm,
        } => outln!("zero                qpc {qpc} frame {frame} tpf {tpf:.9} ppm {ppm:+.4}"),
        Line::Status {
            t,
            qpc,
            head,
            missing,
            late,
            longest_gap_ms,
        } => outln!(
            "status              t={t:.1} s qpc {qpc} output_head {head} input_missing {missing} late_ticks {late} longest pass gap {longest_gap_ms:.2} ms"
        ),
        Line::PassGap {
            ms,
            from,
            to,
            ended_ms,
            copy_ms,
            steer_ms,
            sleep_ms,
        } => outln!(
            "pass gap            {ms:.2} ms from qpc {from} to {to}; previous pass: ended() {ended_ms:.2} ms, copy {copy_ms:.2} ms, steer {steer_ms:.2} ms, sleep {sleep_ms:.2} ms"
        ),
    }
}

/// `loop` and `steer`: own the card until the time is up, attaching again
/// whenever the card ends the attachment. The logger thread starts first,
/// at normal priority; then this thread goes real-time.
pub fn owner(args: &LoopArgs, schedule: Option<Schedule>) -> Result<i32, String> {
    let (mut log, logger) = rtlog::spawn(LOG_LINES, show);
    let result = owner_rt(args, schedule, &mut log);
    match logger.finish() {
        Ok(0) => {}
        Ok(dropped) => outln!("log lines dropped   {dropped} (queue full)"),
        Err(e) => eprintln!("anyway-card-win: log: {e}"),
    }
    result
}

fn owner_rt(
    args: &LoopArgs,
    schedule: Option<Schedule>,
    log: &mut Producer<Line>,
) -> Result<i32, String> {
    real_time();
    let start = Instant::now();
    let seconds = match &schedule {
        Some(s) => s.seconds(),
        None if args.seconds == 0 => f64::INFINITY,
        None => args.seconds as f64,
    };
    let freq = qpc_frequency();
    if args.delay == 0 || args.delay >= RING_FRAMES as u64 / 2 {
        return Err(format!("--delay must be 1..{}", RING_FRAMES / 2));
    }
    loop {
        let launched = Instant::now();
        let mut tries = 0;
        let mut attachment = loop {
            let card = match Card::open() {
                Ok(c) => Some(c),
                Err(e) if tries > 300 => return Err(e),
                Err(_) => None,
            };
            if let Some(card) = card {
                match Attachment::attach(card) {
                    Ok(a) => break a,
                    Err(AttachError::Refused(c)) if tries > 300 => {
                        return Err(format!("ATTACH refused: Win32 error {c}"))
                    }
                    Err(AttachError::Other(e)) => return Err(e),
                    Err(AttachError::Refused(_)) => {}
                }
            }
            tries += 1;
            std::thread::sleep(Duration::from_millis(100));
        };
        let (inputs, outputs) = attachment.region.channels().unwrap_or((0, 0));
        log.push(Line::Attached {
            t: start.elapsed().as_secs_f64(),
            after_ms: launched.elapsed().as_secs_f64() * 1e3,
            instance: attachment.region.instance(),
            inputs,
            outputs,
            lead: attachment.info.input_lead,
            lag: attachment.info.output_lag,
        });
        let run = Run {
            args,
            schedule: schedule.as_ref(),
            start,
            seconds,
            freq,
        };
        match run_attached(&mut attachment, &run, log) {
            Stop::Done => {
                let missing = attachment.region.input_missing();
                let code = attachment.end();
                log.push(Line::Detached { missing, code });
                return Ok(0);
            }
            Stop::Ended(code) => log.push(Line::Ended {
                t: start.elapsed().as_secs_f64(),
                code,
            }),
        };
    }
}

/// What `run_attached` runs to.
struct Run<'a> {
    args: &'a LoopArgs,
    schedule: Option<&'a Schedule>,
    start: Instant,
    seconds: f64,
    /// QPC ticks per second.
    freq: u64,
}

fn run_attached(a: &mut Attachment, run: &Run<'_>, log: &mut Producer<Line>) -> Stop {
    let Run {
        args,
        schedule,
        start,
        seconds,
        freq,
    } = *run;
    let ms = |ticks: u64| ticks as f64 * 1e3 / freq as f64;
    let region = a.region;
    let gen = region.generation();
    let Some((inputs, outputs)) = region.channels() else {
        return Stop::Ended(0);
    };
    let (inputs, outputs) = (inputs as usize, outputs as usize);
    const CHUNK: usize = 256;
    let mut out = vec![0f32; CHUNK * outputs];
    let mut inp = vec![0f32; CHUNK * inputs];
    let mut next: Option<u64> = None;
    let mut last_publish = Instant::now() - Duration::from_secs(1);
    let mut last_report = Instant::now();
    let mut last_zero = 0u64;
    let mut last_ppm = f64::NAN;
    let nominal_tpf = freq as f64 / f64::from(SAMPLE_RATE);
    let mut last_pass = qpc();
    let mut longest_gap = 0u64;
    // Where the previous pass spent its time, in QPC ticks.
    let (mut t_ended, mut t_copy, mut t_steer, mut t_sleep) = (0u64, 0u64, 0u64, 0u64);
    loop {
        let now = qpc();
        let gap = now - last_pass;
        if gap * 1000 > PASS_GAP_LOG_MS * freq {
            log.push(Line::PassGap {
                ms: ms(gap),
                from: last_pass,
                to: now,
                ended_ms: ms(t_ended),
                copy_ms: ms(t_copy),
                steer_ms: ms(t_steer),
                sleep_ms: ms(t_sleep),
            });
        }
        longest_gap = longest_gap.max(gap);
        last_pass = now;
        if let Some(code) = a.ended() {
            return Stop::Ended(code);
        }
        let elapsed = start.elapsed().as_secs_f64();
        if elapsed >= seconds {
            return Stop::Done;
        }
        let copy_start = qpc();
        t_ended = copy_start - now;

        // The loop: output frame f becomes input frame f + delay.
        let head = region.output_head();
        let mut f = copy_from(next, head, RING_FRAMES as u64);
        while f < head {
            let n = ((head - f) as usize).min(CHUNK);
            if region.take_output(gen, f, &mut out[..n * outputs]).is_err() {
                return Stop::Ended(0);
            }
            inp[..n * inputs].fill(0.0);
            for frame in 0..n {
                for c in 0..inputs.min(outputs) {
                    inp[frame * inputs + c] = out[frame * outputs + c];
                }
            }
            if region
                .put_input(gen, f + args.delay, &inp[..n * inputs])
                .is_err()
            {
                return Stop::Ended(0);
            }
            f += n as u64;
        }
        next = Some(head);
        let steer_start = qpc();
        t_copy = steer_start - copy_start;

        // Steering: the target re-anchored on the card's own time, so the
        // phase error is nil and the clock goes to the ratio alone.
        if let Some(s) = schedule {
            if last_publish.elapsed() >= Duration::from_millis(100) {
                let Some(ppm) = s.ppm_at(elapsed) else {
                    return Stop::Done;
                };
                if ppm != last_ppm {
                    log.push(Line::Target {
                        t: elapsed,
                        qpc: qpc(),
                        ppm,
                    });
                    last_ppm = ppm;
                }
                let now = qpc();
                let ct = region.card_time();
                if ct.ticks_per_frame > 0.0 {
                    region.publish_target(
                        ClockTarget {
                            host_ticks: now,
                            frame: ct.frame_at(now),
                            ratio: 1.0 + ppm * 1e-6,
                        },
                        now,
                    );
                }
                last_publish = Instant::now();
            }
            let ct = region.card_time();
            if ct.host_ticks != last_zero && ct.ticks_per_frame > 0.0 {
                last_zero = ct.host_ticks;
                log.push(Line::Zero {
                    qpc: ct.host_ticks,
                    frame: ct.frame,
                    tpf: ct.ticks_per_frame,
                    ppm: (nominal_tpf / ct.ticks_per_frame - 1.0) * 1e6,
                });
            }
        }

        if last_report.elapsed() >= Duration::from_secs(10) {
            last_report = Instant::now();
            log.push(Line::Status {
                t: elapsed,
                qpc: qpc(),
                head,
                missing: region.input_missing(),
                late: region.late_ticks(),
                longest_gap_ms: ms(longest_gap),
            });
            longest_gap = 0;
        }
        let sleep_start = qpc();
        t_steer = sleep_start - steer_start;
        std::thread::sleep(Duration::from_millis(1));
        t_sleep = qpc() - sleep_start;
    }
}

/// `lag`: own the card and sample, as fast as this thread runs, how far
/// the driver's output head trails the card's present frame (the frame on
/// the card's published line at the sample's QPC), and how far apart the
/// head's moves come. Nothing is written to the input ring and no target
/// is published: the card runs on its own clock. A program must play to
/// the render endpoint for the head to move.
pub fn lag(args: &LagArgs) -> Result<i32, String> {
    if args.real_time {
        real_time();
    }
    let freq = qpc_frequency();
    let mut tries = 0;
    let mut a = loop {
        match Attachment::attach(Card::open()?) {
            Ok(a) => break a,
            Err(AttachError::Refused(c)) if tries > 30 => {
                return Err(format!("ATTACH refused: Win32 error {c}"))
            }
            Err(AttachError::Refused(_)) => {}
            Err(AttachError::Other(e)) => return Err(e),
        }
        tries += 1;
        std::thread::sleep(Duration::from_millis(100));
    };
    let region = a.region;
    let ms = |ticks: u64| ticks as f64 * 1e3 / freq as f64;
    // Bins: 8 frames; 0.25 ms.
    let tick_bin = (freq / 4000).max(1);
    let mut all = LagStats::new(8, tick_bin);
    let mut part = LagStats::new(8, tick_bin);
    let late_at_start = region.late_ticks();
    let mut late_before = late_at_start;
    let start = Instant::now();
    let mut report = Instant::now();
    outln!(
        "lag                 pid {}, output lag {} (driver), sampling for {} s{}",
        std::process::id(),
        a.info.output_lag,
        args.seconds,
        if args.real_time { ", real time" } else { "" }
    );
    while start.elapsed().as_secs() < args.seconds {
        if let Some(code) = a.ended() {
            return Err(format!("the attachment ended (Win32 status {code})"));
        }
        let ct = match region.card_time_rt() {
            Some(ct) if ct.ticks_per_frame > 0.0 => ct,
            _ => continue,
        };
        // The head first, then the time: a head read before its sample's
        // QPC can only make the trail seem longer by the read's own time.
        let head = region.output_head();
        let now = qpc();
        let present = ct.frame_at(now);
        if !(present.is_finite() && present >= 0.0) {
            continue;
        }
        let s = Sample {
            qpc: now,
            present: present.floor() as u64,
            head,
        };
        all.add(s);
        part.add(s);
        if report.elapsed() >= Duration::from_secs(10) {
            report = Instant::now();
            let late = region.late_ticks();
            outln!(
                "10 s                t={:.0} s trail most {} p99.9 {} frames, head gap most {:.2} ms, >2 ms {}, sample gap most {:.2} ms, late ticks +{}",
                start.elapsed().as_secs_f64(),
                part.trail.most(),
                part.trail.quantile(0.999).unwrap_or(0),
                ms(part.head_gap.most()),
                part.head_gap.at_least(8 * tick_bin),
                ms(part.sample_gap.most()),
                late - late_before
            );
            late_before = late;
            part.clear();
        }
        std::hint::spin_loop();
    }
    let late = region.late_ticks() - late_at_start;
    let code = a.end();
    outln!("detached            ATTACH ended with {code}");
    outln!(
        "samples             {} ({} with the head ahead of the present)",
        all.trail.total(),
        all.ahead
    );
    let q = |h: &crate::lagstat::Histogram, x: f64| h.quantile(x).unwrap_or(0);
    outln!(
        "trail frames        p50 {} p99 {} p99.9 {} p99.99 {} most {}; >=144 {}, >=240 {}, >=336 {}, >=480 {}",
        q(&all.trail, 0.5),
        q(&all.trail, 0.99),
        q(&all.trail, 0.999),
        q(&all.trail, 0.9999),
        all.trail.most(),
        all.trail.at_least(144),
        all.trail.at_least(240),
        all.trail.at_least(336),
        all.trail.at_least(480)
    );
    outln!(
        "head gap ms         moves {} p50 {:.2} p99 {:.2} p99.9 {:.2} most {:.2}; >=2 ms {}, >=3 ms {}, >=5 ms {}",
        all.head_gap.total(),
        ms(q(&all.head_gap, 0.5)),
        ms(q(&all.head_gap, 0.99)),
        ms(q(&all.head_gap, 0.999)),
        ms(all.head_gap.most()),
        all.head_gap.at_least(8 * tick_bin),
        all.head_gap.at_least(12 * tick_bin),
        all.head_gap.at_least(20 * tick_bin)
    );
    outln!(
        "head step frames    p50 {} p99 {} most {}",
        q(&all.step, 0.5),
        q(&all.step, 0.99),
        all.step.most()
    );
    outln!(
        "sample gap ms       p99.99 {:.3} most {:.2}; >=1 ms {}",
        ms(q(&all.sample_gap, 0.9999)),
        ms(all.sample_gap.most()),
        all.sample_gap.at_least(4 * tick_bin)
    );
    outln!("late ticks          {late} (driver: more than 2 ms after the one before)");
    for (from, count) in all.head_gap.bins() {
        outln!("head gap bin        {:.2} ms {count}", ms(from));
    }
    for (from, count) in all.trail.bins() {
        outln!("trail bin           {from} {count}");
    }
    Ok(0)
}

/// Outcome counts, by case and Win32 status.
#[derive(Default)]
struct Tally {
    counts: BTreeMap<(&'static str, u32), u64>,
    /// Malformed requests that succeeded, or well-formed ones that failed
    /// in a way the ABI does not allow.
    wrong: Vec<String>,
}

impl Tally {
    fn add(&mut self, case: &'static str, status: u32) {
        *self.counts.entry((case, status)).or_default() += 1;
    }

    fn merge(&mut self, other: Tally) {
        for (k, v) in other.counts {
            *self.counts.entry(k).or_default() += v;
        }
        self.wrong.extend(other.wrong);
    }
}

pub fn fuzz(args: &FuzzArgs) -> Result<i32, String> {
    let seed = if args.seed != 0 { args.seed } else { qpc() };
    outln!("seed                {seed}");
    Card::open()?.query()?;
    let stop = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + Duration::from_secs(args.seconds);

    let s1 = stop.clone();
    let writer = std::thread::spawn(move || region_writer(seed, &s1));
    let mut ioctls = Vec::new();
    for t in 0..2u64 {
        let s = stop.clone();
        ioctls.push(std::thread::spawn(move || {
            ioctl_fuzzer(seed ^ (0x9E37_79B9 * (t + 1)), &s)
        }));
    }
    let start = Instant::now();
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(1));
        if start.elapsed().as_secs().is_multiple_of(60) {
            outln!("fuzz                t={} s", start.elapsed().as_secs());
        }
    }
    stop.store(true, Ordering::Relaxed);
    let mut tally = writer.join().map_err(|_| "region writer panicked")?;
    for t in ioctls {
        tally.merge(t.join().map_err(|_| "ioctl fuzzer panicked")?);
    }

    // The card must still work afterwards.
    let after = Card::open().and_then(|c| c.query());
    for ((case, status), n) in &tally.counts {
        outln!("{case:<28} status {status:<5} x {n}");
    }
    for w in tally.wrong.iter().take(20) {
        outln!("WRONG               {w}");
    }
    match after {
        Ok(i) => outln!(
            "after               started {}, owner pid {}, attaches {}, late ticks {}",
            i.status & abi::STATUS_STARTED != 0,
            i.owner_pid,
            i.attaches,
            i.late_ticks
        ),
        Err(e) => tally.wrong.push(format!("QUERY after the run: {e}")),
    }
    let pass = tally.wrong.is_empty();
    outln!("RESULT              {}", if pass { "PASS" } else { "FAIL" });
    Ok(if pass { 0 } else { 1 })
}

/// Attaches and writes random bytes all over the region, ending each
/// attachment a different way.
fn region_writer(seed: u64, stop: &AtomicBool) -> Tally {
    let mut rng = Rng::new(seed);
    let mut tally = Tally::default();
    while !stop.load(Ordering::Relaxed) {
        let card = match Card::open() {
            Ok(c) => c,
            Err(_) => {
                tally.add("writer open failed", 0);
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let mut a = match Attachment::attach(card) {
            Ok(a) => a,
            Err(AttachError::Refused(code)) => {
                tally.add("writer attach refused", code);
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(AttachError::Other(e)) => {
                tally.wrong.push(format!("writer attach: {e}"));
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        tally.add("writer attached", 0);
        let base = a.base();
        let words = REGION_BYTES / 8;
        let until = Instant::now() + Duration::from_millis(200 + rng.below(3000));
        while Instant::now() < until && !stop.load(Ordering::Relaxed) && a.ended().is_none() {
            for _ in 0..4096 {
                let word = match rng.below(8) {
                    // The header, where the kernel reads the target.
                    0..=3 => rng.below((offsets::OUTPUT_RING / 8) as u64) as usize,
                    _ => rng.below(words as u64) as usize,
                };
                let value = match rng.below(16) {
                    0 => f64::NAN.to_bits(),
                    1 => f64::INFINITY.to_bits(),
                    2 => (-f64::INFINITY).to_bits(),
                    3 => u64::MAX,
                    4 => 0,
                    5 => (1.0f64 + (rng.below(4001) as f64 - 2000.0) * 1e-6).to_bits(),
                    6 => qpc().wrapping_add(rng.next() % 1_000_000_000),
                    _ => rng.next(),
                };
                // SAFETY: inside the REGION_BYTES this attachment allocated.
                unsafe { (base as *mut u64).add(word).write_volatile(value) };
            }
            std::thread::yield_now();
        }
        let how = rng.below(4);
        match how {
            0 => {
                let code = a.end(); // CancelIoEx
                tally.add("writer end: cancel", code);
            }
            1 => {
                let d = a.card.detach();
                tally.add("writer end: DETACH", d);
                let code = a.end();
                tally.add("writer end: after DETACH", code);
            }
            2 => {
                // Release the pages while the driver still holds them.
                a.pages.free();
                let code = a.end();
                tally.add("writer end: pages freed", code);
            }
            _ => {
                // Ended by the handle's cleanup (closing it with the
                // request pending): drop runs end(), which then sees the
                // request already cancelled or cancels it.
                drop(a);
                tally.add("writer end: drop", 0);
            }
        }
    }
    tally
}

/// The I/O controls of the ABI with every length, buffer and field wrong
/// in turn, and the correct ones as checks.
fn ioctl_fuzzer(seed: u64, stop: &AtomicBool) -> Tally {
    let mut rng = Rng::new(seed);
    let mut tally = Tally::default();
    // Room for every buffer case: two regions plus a page.
    let big = match Pages::new(2 * REGION_BYTES + 4096) {
        Ok(p) => p,
        Err(e) => {
            tally.wrong.push(e);
            return tally;
        }
    };
    let mut card = None;
    while !stop.load(Ordering::Relaxed) {
        if card.is_none() || rng.below(64) == 0 {
            card = Card::open().ok();
        }
        let Some(c) = card.as_ref() else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let wait = Some(Duration::from_millis(20));
        match rng.below(14) {
            0 => {
                // QUERY: right only with no input and exactly the struct.
                let in_len = if rng.below(2) == 0 {
                    0
                } else {
                    rng.below(17) as u32
                };
                let out_len = match rng.below(3) {
                    0 => abi::CARD_INFO_BYTES as u32,
                    _ => rng.below(2 * abi::CARD_INFO_BYTES as u64 + 1) as u32,
                };
                // SAFETY: big holds far more than these lengths.
                let (s, _) = unsafe {
                    c.ioctl_raw(
                        abi::IOCTL_QUERY,
                        big.ptr,
                        in_len,
                        big.ptr.add(4096),
                        out_len,
                        wait,
                    )
                };
                let right = in_len == 0 && out_len == abi::CARD_INFO_BYTES as u32;
                tally.add(
                    if right {
                        "QUERY well-formed"
                    } else {
                        "QUERY malformed"
                    },
                    s,
                );
                if right != (s == ERROR_SUCCESS) {
                    tally
                        .wrong
                        .push(format!("QUERY in {in_len} out {out_len}: {s}"));
                }
            }
            1..=3 => {
                // ATTACH: input length, abi, flags, output length, alignment.
                let in_len = if rng.below(3) == 0 {
                    rng.below(17) as u32
                } else {
                    8
                };
                let abi_v = if rng.below(4) == 0 {
                    rng.next() as u32
                } else {
                    abi::ABI
                };
                let flags = if rng.below(4) == 0 {
                    rng.next() as u32
                } else {
                    0
                };
                let out_len = match rng.below(6) {
                    0 => REGION_BYTES as u32 - 1,
                    1 => REGION_BYTES as u32 + 1 + rng.below(4096) as u32,
                    2 => rng.below(2 * REGION_BYTES as u64) as u32,
                    3 => 0,
                    _ => REGION_BYTES as u32,
                };
                let offset = if rng.below(3) == 0 {
                    1 + rng.below(4095) as usize
                } else {
                    0
                };
                // The mark word starts at 0: a refused ATTACH must leave it so.
                // SAFETY: big's first page is ours and writable.
                unsafe { (big.ptr.add(offset + offsets::MARK) as *mut u64).write_unaligned(0) };
                let input = AttachIn { abi: abi_v, flags };
                let mut inbuf = [0u8; 16];
                // SAFETY: plain bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (&input as *const AttachIn).cast::<u8>(),
                        inbuf.as_mut_ptr(),
                        8,
                    )
                };
                for b in inbuf.iter_mut().skip(8) {
                    *b = rng.next() as u8;
                }
                // SAFETY: offset + out_len stays inside big.
                let (s, _) = unsafe {
                    c.ioctl_raw(
                        abi::IOCTL_ATTACH,
                        inbuf.as_ptr(),
                        in_len,
                        big.ptr.add(offset),
                        out_len,
                        wait,
                    )
                };
                let right = in_len == 8
                    && abi_v == abi::ABI
                    && flags == 0
                    && out_len == REGION_BYTES as u32
                    && offset == 0;
                let case = if right {
                    "ATTACH well-formed"
                } else {
                    "ATTACH malformed"
                };
                tally.add(case, s);
                // A well-formed ATTACH either got the card (pended, then
                // cancelled after the wait: 995) or found it taken (170).
                if right && !matches!(s, ERROR_BUSY | ERROR_OPERATION_ABORTED | ERROR_NOT_READY) {
                    tally.wrong.push(format!("well-formed ATTACH: {s}"));
                }
                // SAFETY: as above.
                let mark =
                    unsafe { (big.ptr.add(offset + offsets::MARK) as *const u64).read_unaligned() };
                if s != ERROR_OPERATION_ABORTED && s != ERROR_SUCCESS && mark != 0 {
                    tally
                        .wrong
                        .push(format!("refused ATTACH ({s}) left a region mark"));
                }
                if !right && s == ERROR_SUCCESS {
                    tally.wrong.push(format!("malformed ATTACH in {in_len} abi {abi_v} flags {flags} out {out_len} off {offset}: success"));
                }
                if !right && s == ERROR_OPERATION_ABORTED {
                    tally.wrong.push(format!("malformed ATTACH pended: in {in_len} abi {abi_v} flags {flags} out {out_len} off {offset}"));
                }
            }
            4 => {
                let in_len = rng.below(3) as u32 * rng.below(9) as u32;
                let out_len = rng.below(3) as u32 * rng.below(9) as u32;
                // SAFETY: small lengths inside big.
                let (s, _) = unsafe {
                    c.ioctl_raw(
                        abi::IOCTL_DETACH,
                        big.ptr,
                        in_len,
                        big.ptr.add(4096),
                        out_len,
                        wait,
                    )
                };
                tally.add("DETACH (not attached here)", s);
                if s == ERROR_SUCCESS {
                    tally.wrong.push(format!("DETACH with no attachment on this handle: success (in {in_len} out {out_len})"));
                }
            }
            5 => {
                // Our device type, any other function, method or access.
                let function = 0x800 + rng.below(16) as u32;
                let method = rng.below(4) as u32;
                let access = rng.below(4) as u32;
                let code = abi::ctl_code(abi::DEVICE_TYPE, function, method, access);
                if [abi::IOCTL_QUERY, abi::IOCTL_ATTACH, abi::IOCTL_DETACH].contains(&code) {
                    continue;
                }
                let len = rng.below(256) as u32;
                // SAFETY: as above.
                let (s, _) =
                    unsafe { c.ioctl_raw(code, big.ptr, len, big.ptr.add(4096), len, wait) };
                tally.add("unknown code", s);
                if s == ERROR_SUCCESS {
                    tally.wrong.push(format!("code {code:#x}: success"));
                }
            }
            6 => {
                let code = rng.next() as u32;
                if [abi::IOCTL_QUERY, abi::IOCTL_ATTACH, abi::IOCTL_DETACH].contains(&code) {
                    continue;
                }
                let len = rng.below(64) as u32;
                // SAFETY: as above.
                let (s, _) =
                    unsafe { c.ioctl_raw(code, big.ptr, len, big.ptr.add(4096), len, wait) };
                tally.add("random code", s);
                if s == ERROR_SUCCESS {
                    tally.wrong.push(format!("random code {code:#x}: success"));
                }
            }
            8 => {
                // Buffers the I/O manager must refuse to lock for writing:
                // read-only pages, and reserved address space. Never kept.
                let (case, pages) = if rng.below(2) == 0 {
                    ("ATTACH read-only buffer", Pages::read_only(REGION_BYTES))
                } else {
                    ("ATTACH uncommitted buffer", Pages::reserved(REGION_BYTES))
                };
                let Ok(pages) = pages else {
                    continue;
                };
                let input = AttachIn {
                    abi: abi::ABI,
                    flags: 0,
                };
                // SAFETY: the pages live until after the call returns.
                let (s, _) = unsafe {
                    c.ioctl_raw(
                        abi::IOCTL_ATTACH,
                        (&input as *const AttachIn).cast(),
                        abi::ATTACH_IN_BYTES as u32,
                        pages.ptr,
                        REGION_BYTES as u32,
                        wait,
                    )
                };
                tally.add(case, s);
                if s == ERROR_SUCCESS || s == ERROR_OPERATION_ABORTED {
                    tally.wrong.push(format!("{case}: {s}"));
                }
            }
            9 => {
                // A handle opened read-only: ATTACH and DETACH need write
                // access too (their codes say FILE_READ_ACCESS |
                // FILE_WRITE_ACCESS), so the I/O manager refuses them.
                let Ok(ro) = Card::open_with(GENERIC_READ.0) else {
                    continue;
                };
                let input = AttachIn {
                    abi: abi::ABI,
                    flags: 0,
                };
                let (code, len, out, out_len, case) = if rng.below(2) == 0 {
                    (
                        abi::IOCTL_ATTACH,
                        abi::ATTACH_IN_BYTES as u32,
                        big.ptr,
                        REGION_BYTES as u32,
                        "ATTACH on a read-only handle",
                    )
                } else {
                    (
                        abi::IOCTL_DETACH,
                        0,
                        std::ptr::null_mut(),
                        0,
                        "DETACH on a read-only handle",
                    )
                };
                // SAFETY: as above.
                let (s, _) = unsafe {
                    ro.ioctl_raw(
                        code,
                        (&input as *const AttachIn).cast(),
                        len,
                        out,
                        out_len,
                        wait,
                    )
                };
                tally.add(case, s);
                if s != ERROR_ACCESS_DENIED.0 {
                    tally.wrong.push(format!("{case}: {s}"));
                }
            }
            10 => {
                // The same buffer in two ATTACHes: the second, on another
                // handle, is refused and leaves the first's region whole.
                let Ok(c1) = Card::open() else {
                    continue;
                };
                if let Ok(mut a) = Attachment::attach(c1) {
                    let input = AttachIn {
                        abi: abi::ABI,
                        flags: 0,
                    };
                    let s = match Card::open() {
                        // SAFETY: a's pages stay mapped until a is dropped.
                        Ok(c2) => unsafe {
                            c2.ioctl_raw(
                                abi::IOCTL_ATTACH,
                                (&input as *const AttachIn).cast(),
                                abi::ATTACH_IN_BYTES as u32,
                                a.pages.ptr,
                                REGION_BYTES as u32,
                                wait,
                            )
                            .0
                        },
                        Err(_) => continue,
                    };
                    tally.add("ATTACH with an attached buffer", s);
                    if s != ERROR_BUSY {
                        tally
                            .wrong
                            .push(format!("ATTACH with an attached buffer: {s}"));
                    }
                    // SAFETY: as above.
                    let whole = unsafe { Region::open_with_clock(a.pages.ptr, HOST_CLOCK_QPC) };
                    if whole.is_err() || a.ended().is_some() {
                        tally.wrong.push(
                            "the first attach did not survive a second ATTACH of its buffer".into(),
                        );
                    }
                }
            }
            11 => {
                // ATTACH from a thread that then exits: Windows cancels the
                // thread's pending I/O, so the ATTACH ends (995) or was
                // refused at once; it must not stay attached.
                let Ok(c3) = Card::open() else {
                    continue;
                };
                let Ok(pages) = Pages::new(REGION_BYTES) else {
                    continue;
                };
                // SAFETY: no security attributes, unnamed.
                let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else {
                    continue;
                };
                let event = Owned(event);
                let ov = Box::new(OVERLAPPED {
                    hEvent: event.0,
                    ..Default::default()
                });
                let input = AttachIn {
                    abi: abi::ABI,
                    flags: 0,
                };
                let (h, buf, ovp) = (
                    c3.handle().0 as usize,
                    pages.ptr as usize,
                    &*ov as *const OVERLAPPED as usize,
                );
                let sent = std::thread::spawn(move || {
                    // SAFETY: the handle, pages and OVERLAPPED outlive the
                    // request: the caller waits for it before dropping them.
                    let r = unsafe {
                        DeviceIoControl(
                            HANDLE(h as *mut c_void),
                            abi::IOCTL_ATTACH,
                            Some((&input as *const AttachIn).cast()),
                            abi::ATTACH_IN_BYTES as u32,
                            Some(buf as *mut c_void),
                            REGION_BYTES as u32,
                            None,
                            Some(ovp as *mut OVERLAPPED),
                        )
                    };
                    match r {
                        Ok(()) => ERROR_SUCCESS,
                        Err(e) => win32(&e),
                    }
                })
                .join()
                .unwrap_or(SENDER_PANICKED);
                if sent == ERROR_IO_PENDING.0 {
                    // SAFETY: the OVERLAPPED of that request.
                    let done = unsafe { WaitForSingleObject(event.0, 2000) }.0 == 0;
                    let mut bytes = 0u32;
                    let s = match unsafe {
                        GetOverlappedResult(c3.handle(), &*ov, &mut bytes, !done)
                    } {
                        Ok(()) => ERROR_SUCCESS,
                        Err(e) => win32(&e),
                    };
                    if !done {
                        tally
                            .wrong
                            .push("ATTACH outlived the thread that sent it".into());
                        // SAFETY: as above.
                        let _ = unsafe { CancelIoEx(c3.handle(), Some(&*ov)) };
                        let _ = unsafe { GetOverlappedResult(c3.handle(), &*ov, &mut bytes, true) };
                    }
                    tally.add("ATTACH from an exiting thread", s);
                    if s == ERROR_SUCCESS {
                        tally
                            .wrong
                            .push("ATTACH from an exiting thread: success".into());
                    }
                } else {
                    tally.add("ATTACH from an exiting thread", sent);
                    if sent == SENDER_PANICKED {
                        tally
                            .wrong
                            .push("ATTACH from an exiting thread: sender panicked".into());
                    }
                    if sent == ERROR_SUCCESS {
                        tally
                            .wrong
                            .push("ATTACH completed at once with success".into());
                    }
                }
                drop(ov);
                drop(pages);
                drop(c3);
            }
            12 => {
                // A section view as the region: backed by the paging file
                // or by a file, unmapped while the ATTACH may hold it (the
                // I/O manager's lock keeps the pages; the driver must not
                // care), then cancelled. Never a success.
                let file_backed = rng.below(2) == 0;
                let case = if file_backed {
                    "ATTACH file-backed view"
                } else {
                    "ATTACH pagefile-backed view"
                };
                let Ok(c5) = Card::open() else {
                    continue;
                };
                let path = std::env::temp_dir()
                    .join(format!("anyway-card-fuzz-{}.bin", std::process::id()));
                let file = if file_backed {
                    match std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&path)
                    {
                        Ok(f) => Some(f),
                        Err(_) => continue,
                    }
                } else {
                    None
                };
                let source = match &file {
                    Some(f) => {
                        use std::os::windows::io::AsRawHandle;
                        HANDLE(f.as_raw_handle())
                    }
                    None => INVALID_HANDLE_VALUE,
                };
                // SAFETY: a valid file handle or INVALID_HANDLE_VALUE (paging
                // file); unnamed; the mapping is REGION_BYTES (it grows the file).
                let Ok(mapping) = (unsafe {
                    CreateFileMappingW(
                        source,
                        None,
                        PAGE_READWRITE,
                        0,
                        REGION_BYTES as u32,
                        windows::core::PCWSTR::null(),
                    )
                }) else {
                    continue;
                };
                let mapping = Owned(mapping);
                // SAFETY: the mapping just made, REGION_BYTES from offset 0.
                let view =
                    unsafe { MapViewOfFile(mapping.0, FILE_MAP_ALL_ACCESS, 0, 0, REGION_BYTES) };
                if view.Value.is_null() {
                    continue;
                }
                // SAFETY: no security attributes, unnamed.
                let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else {
                    // SAFETY: the view mapped above.
                    let _ = unsafe { UnmapViewOfFile(view) };
                    continue;
                };
                let event = Owned(event);
                let mut ov = Box::new(OVERLAPPED {
                    hEvent: event.0,
                    ..Default::default()
                });
                let input = AttachIn {
                    abi: abi::ABI,
                    flags: 0,
                };
                // SAFETY: input is copied (buffered); the OVERLAPPED lives
                // until the request has ended below; the view's pages are
                // locked by the I/O manager while the request is pending.
                let r = unsafe {
                    DeviceIoControl(
                        c5.handle(),
                        abi::IOCTL_ATTACH,
                        Some((&input as *const AttachIn).cast()),
                        abi::ATTACH_IN_BYTES as u32,
                        Some(view.Value),
                        REGION_BYTES as u32,
                        None,
                        Some(&mut *ov),
                    )
                };
                let sent = match r {
                    Ok(()) => ERROR_SUCCESS,
                    Err(e) => win32(&e),
                };
                // SAFETY: the view mapped above; unmapped once.
                let _ = unsafe { UnmapViewOfFile(view) };
                let mut bytes = 0u32;
                let s = if sent == ERROR_IO_PENDING.0 {
                    std::thread::sleep(Duration::from_millis(rng.below(20)));
                    // SAFETY: the request sent above on this handle.
                    let _ = unsafe { CancelIoEx(c5.handle(), Some(&*ov)) };
                    match unsafe { GetOverlappedResult(c5.handle(), &*ov, &mut bytes, true) } {
                        Ok(()) => ERROR_SUCCESS,
                        Err(e) => win32(&e),
                    }
                } else {
                    sent
                };
                tally.add(case, s);
                if s == ERROR_SUCCESS {
                    tally.wrong.push(format!("{case}: success"));
                }
                drop(ov);
                drop(c5);
                drop(mapping);
                drop(file);
                if file_backed {
                    let _ = std::fs::remove_file(&path);
                }
            }
            13 => {
                // ATTACH with its only handle closed meanwhile (review N-1,
                // C-1, I-1, I-2). The cleanup can run before the request
                // reaches the driver (while the I/O manager locks the
                // 16 MiB buffer), between the claim and the keep, or after
                // the keep. Whatever the order, the ATTACH must end once
                // the handle is gone, never stay pending with the card
                // claimed.
                //
                // This (long-lived) thread sends the ATTACH: a thread's
                // exit cancels its I/O, which would hide a stuck request
                // (I-1). A helper thread closes the handle. The handle is
                // this case's own, opened for it and closed only by the
                // helper, after this thread signals that it is about to
                // call DeviceIoControl and the system has marked the
                // OVERLAPPED pending (Learn, OVERLAPPED: "When the request
                // is issued, the system sets this member to
                // STATUS_PENDING"), plus at least 20 us, so that no other
                // thread can be given the same handle value before the
                // call has looked it up (I-2; a close that still came
                // first fails the call with ERROR_INVALID_HANDLE, counted
                // as neutral).
                let case = "ATTACH, handle closed meanwhile";
                let Ok(c6) = Card::open() else {
                    continue;
                };
                let Ok(pages) = Pages::new(REGION_BYTES) else {
                    continue;
                };
                // SAFETY: no security attributes, unnamed.
                let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else {
                    continue;
                };
                let event = Owned(event);
                let ov = Box::new(OVERLAPPED {
                    hEvent: event.0,
                    ..Default::default()
                });
                let input = AttachIn {
                    abi: abi::ABI,
                    flags: 0,
                };
                // The helper closes the handle: take it out of c6.
                let h = c6.handle().0 as usize;
                std::mem::forget(c6);
                let internal = &ov.Internal as *const usize as usize;
                let delay_us = 20 + rng.below(3000);
                let go = Arc::new(std::sync::Barrier::new(2));
                let go2 = go.clone();
                let closer = std::thread::spawn(move || {
                    go2.wait();
                    let internal = internal as *const usize;
                    let spin_until = Instant::now() + Duration::from_millis(100);
                    // SAFETY: the OVERLAPPED outlives this thread (joined
                    // below before it can be dropped).
                    while unsafe { internal.read_volatile() } != 0x103
                        && Instant::now() < spin_until
                    {
                        std::hint::spin_loop();
                    }
                    let t0 = Instant::now();
                    while t0.elapsed() < Duration::from_micros(delay_us) {
                        std::hint::spin_loop();
                    }
                    // SAFETY: the handle opened above for this case only,
                    // closed once, here.
                    let _ = unsafe { CloseHandle(HANDLE(h as *mut c_void)) };
                });
                go.wait();
                // SAFETY: the pages and OVERLAPPED outlive the request: it
                // is waited for below before they are dropped (or they are
                // leaked if it never ends).
                let sent = match unsafe {
                    DeviceIoControl(
                        HANDLE(h as *mut c_void),
                        abi::IOCTL_ATTACH,
                        Some((&input as *const AttachIn).cast()),
                        abi::ATTACH_IN_BYTES as u32,
                        Some(pages.ptr.cast()),
                        REGION_BYTES as u32,
                        None,
                        Some(&*ov as *const OVERLAPPED as *mut OVERLAPPED),
                    )
                } {
                    Ok(()) => ERROR_SUCCESS,
                    Err(e) => win32(&e),
                };
                if closer.join().is_err() {
                    tally.wrong.push(format!("{case}: closing thread panicked"));
                }
                if sent == ERROR_IO_PENDING.0 {
                    // SAFETY: the event of that request.
                    let done = unsafe { WaitForSingleObject(event.0, 2000) }.0 == 0;
                    if !done {
                        tally.wrong.push(format!(
                            "{case}: ATTACH outlived its closed handle by 2 s \
                             (card left claimed; close after {delay_us} us)"
                        ));
                        // Nothing can end it now but this thread's exit:
                        // keep its buffers for the rest of the run.
                        std::mem::forget(pages);
                        std::mem::forget(ov);
                        std::mem::forget(event);
                        continue;
                    }
                    // SAFETY: as above; the request is complete.
                    let status = unsafe { (internal as *const usize).read_volatile() } as u32;
                    tally.add("ATTACH, handle closed: NTSTATUS", status);
                    if status == 0 {
                        tally.wrong.push(format!("{case}: completed with success"));
                    }
                } else {
                    // At once: refused (busy, not ready, cancelled for a
                    // closed file) or invalid handle (closed first).
                    tally.add(case, sent);
                    if sent == ERROR_SUCCESS {
                        tally.wrong.push(format!("{case}: success at once"));
                    }
                }
                drop(ov);
                drop(pages);
                drop(event);
            }
            _ => {
                // A second owner while one may be attached: well-formed,
                // through a fresh handle, closed with the request pending.
                if let Ok(c2) = Card::open() {
                    match Attachment::attach(c2) {
                        Ok(a) => {
                            tally.add("second ATTACH got the card", 0);
                            std::thread::sleep(Duration::from_millis(rng.below(50)));
                            drop(a);
                        }
                        Err(AttachError::Refused(code)) => {
                            tally.add("second ATTACH refused", code);
                            if code != ERROR_BUSY {
                                tally.wrong.push(format!("second ATTACH: {code}"));
                            }
                        }
                        Err(AttachError::Other(e)) => {
                            tally.wrong.push(format!("second ATTACH: {e}"))
                        }
                    }
                }
            }
        }
    }
    tally
}
