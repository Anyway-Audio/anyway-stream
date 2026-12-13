// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Bench client for the installed Paradiso card: plays and records through
//! Core Audio the way any program would, and checks what comes back.
//!
//!     cargo run --release -p paradiso-card --example bench -- <mode> [options]
//!
//! Modes:
//!   play    output only: a pseudo-random signal at -80 dBFS. Reports the
//!           card's rate by Core Audio's timestamps and the gaps between
//!           callbacks.
//!   loop    plays the signal and records. With paradiso-card loop running,
//!           checks that every recorded frame is a frame played, bit for
//!           bit, and reports the round-trip delay.
//!   record  input only: the peak of each channel recorded.
//!   who     opens nothing: says whether the card is the default input or
//!           output, and lists the processes Core Audio says use the card.
//! Options:
//!   --seconds <n>  how long to run (default 30)
//!   --buffer <n>   IO buffer in frames (default: Core Audio's)
//!   --every <n>    seconds between report lines (default 1)
//!
//! Opens only the device whose UID is the Paradiso card's, and changes no
//! default device. Every sample it plays is within -80 dBFS (1e-4).
#![allow(clippy::missing_safety_doc)]

use paradiso_card::control::DEVICE_UID;
use paradiso_card::Card;
use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void, CString};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ---- the signal and the check -------------------------------------------------

/// Peak of the signal: -80 dBFS.
const LEVEL: f32 = 1e-4;
/// Longest round trip the check looks for, in frames.
const MAX_DELAY: u64 = 24_000;

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The sample played on channel ch at output frame (sample time) frame:
/// never 0, never above LEVEL.
fn signal(frame: u64, ch: u32) -> f32 {
    let k = (mix64(frame.wrapping_mul(512) ^ ch as u64) >> 40) as i32 - (1 << 23);
    let k = if k == 0 { 1 } else { k };
    k as f32 * (LEVEL / 8_388_608.0)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Unknown,
    /// Every channel is the signal played a fixed delay earlier.
    Exact,
    /// Every channel is exactly 0.0.
    Zero,
    /// Anything else: a repeat, a skip, a damaged sample.
    Wrong,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ev {
    Class(Class),
    Delay(u64),
    InJump(i64),
    OutJump(i64),
    InChannels(u32),
    OutChannels(u32),
}

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
struct Counts {
    exact: u64,
    zero: u64,
    wrong: u64,
}

/// Classifies recorded frames against the signal.
struct Checker {
    delay: Option<u64>,
    class: Class,
}

fn frame_is(f: &[f32], played: u64, outs: usize) -> bool {
    f.iter().enumerate().all(|(c, v)| {
        v.to_bits()
            == if c < outs {
                signal(played, c as u32).to_bits()
            } else {
                0
            }
    })
}

fn find_delay(f: &[f32], t: u64, outs: usize) -> Option<u64> {
    let want = f[0].to_bits();
    (0..=MAX_DELAY.min(t)).find(|&d| signal(t - d, 0).to_bits() == want && frame_is(f, t - d, outs))
}

impl Checker {
    fn new() -> Checker {
        Checker {
            delay: None,
            class: Class::Unknown,
        }
    }

    /// Checks interleaved frames recorded from input sample time first on.
    /// Searches for a new delay at most once a call (it costs up to
    /// MAX_DELAY hashes).
    fn check(
        &mut self,
        first: u64,
        samples: &[f32],
        ins: usize,
        outs: usize,
        n: &mut Counts,
        ev: &mut dyn FnMut(u64, Ev),
    ) {
        let mut searched = false;
        for (i, f) in samples.chunks_exact(ins).enumerate() {
            let t = first + i as u64;
            let class = if f.iter().all(|s| s.to_bits() == 0) {
                Class::Zero
            } else if self
                .delay
                .is_some_and(|d| t >= d && frame_is(f, t - d, outs))
            {
                Class::Exact
            } else if !searched {
                searched = true;
                match find_delay(f, t, outs) {
                    Some(d) => {
                        if self.delay != Some(d) {
                            self.delay = Some(d);
                            ev(t, Ev::Delay(d));
                        }
                        Class::Exact
                    }
                    None => Class::Wrong,
                }
            } else {
                Class::Wrong
            };
            match class {
                Class::Exact => n.exact += 1,
                Class::Zero => n.zero += 1,
                _ => n.wrong += 1,
            }
            if class != self.class {
                self.class = class;
                ev(t, Ev::Class(class));
            }
        }
    }
}

// ---- Core Audio ------------------------------------------------------------------

const fn fcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}
const GLOBAL: u32 = fcc(b"glob");
const INPUT: u32 = fcc(b"inpt");
const OUTPUT: u32 = fcc(b"outp");

#[repr(C)]
#[derive(Clone, Copy)]
struct Addr {
    sel: u32,
    scope: u32,
    elem: u32,
}
#[repr(C)]
struct TimeStamp {
    sample: f64,
    host: u64,
    rate: f64,
    word: u64,
    smpte: [u8; 24],
    flags: u32,
    reserved: u32,
}
#[repr(C)]
struct Buf {
    channels: u32,
    bytes: u32,
    data: *mut c_void,
}
#[repr(C)]
struct BufList {
    n: u32,
    bufs: [Buf; 1],
}
type IoProc = unsafe extern "C" fn(
    u32,
    *const TimeStamp,
    *const BufList,
    *const TimeStamp,
    *mut BufList,
    *const TimeStamp,
    *mut c_void,
) -> i32;
type Listener = unsafe extern "C" fn(u32, u32, *const Addr, *mut c_void) -> i32;

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyDataSize(
        obj: u32,
        a: *const Addr,
        qs: u32,
        q: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        obj: u32,
        a: *const Addr,
        qs: u32,
        q: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        obj: u32,
        a: *const Addr,
        qs: u32,
        q: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
    fn AudioObjectAddPropertyListener(
        obj: u32,
        a: *const Addr,
        l: Listener,
        client: *mut c_void,
    ) -> i32;
    fn AudioObjectRemovePropertyListener(
        obj: u32,
        a: *const Addr,
        l: Listener,
        client: *mut c_void,
    ) -> i32;
    fn AudioDeviceCreateIOProcID(
        dev: u32,
        p: IoProc,
        client: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn AudioDeviceDestroyIOProcID(dev: u32, id: *mut c_void) -> i32;
    fn AudioDeviceStart(dev: u32, id: *mut c_void) -> i32;
    fn AudioDeviceStop(dev: u32, id: *mut c_void) -> i32;
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, enc: u32)
        -> *const c_void;
    fn CFStringGetCString(s: *const c_void, buf: *mut c_char, size: isize, enc: u32) -> u8;
    fn CFRelease(p: *const c_void);
}
#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}
extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
}

fn ticks_per_second() -> f64 {
    let mut tb = Timebase { numer: 0, denom: 0 };
    unsafe { mach_timebase_info(&mut tb) };
    1e9 * tb.denom as f64 / tb.numer as f64
}

fn four(v: u32) -> String {
    String::from_utf8_lossy(&v.to_be_bytes()).into_owned()
}

unsafe fn get<T: Copy>(obj: u32, sel: u32, scope: u32, init: T) -> Result<T, i32> {
    let a = Addr {
        sel,
        scope,
        elem: 0,
    };
    let mut v = init;
    let mut size = std::mem::size_of::<T>() as u32;
    match AudioObjectGetPropertyData(
        obj,
        &a,
        0,
        std::ptr::null(),
        &mut size,
        &mut v as *mut T as *mut c_void,
    ) {
        0 => Ok(v),
        st => Err(st),
    }
}

unsafe fn set<T>(obj: u32, sel: u32, scope: u32, v: &T) -> i32 {
    let a = Addr {
        sel,
        scope,
        elem: 0,
    };
    AudioObjectSetPropertyData(
        obj,
        &a,
        0,
        std::ptr::null(),
        std::mem::size_of::<T>() as u32,
        v as *const T as *const c_void,
    )
}

unsafe fn get_string(obj: u32, sel: u32) -> String {
    let Ok(p) = get::<*const c_void>(obj, sel, GLOBAL, std::ptr::null()) else {
        return String::new();
    };
    if p.is_null() {
        return String::new();
    }
    let mut buf = vec![0 as c_char; 1024];
    let ok = CFStringGetCString(p, buf.as_mut_ptr(), buf.len() as isize, 0x0800_0100);
    CFRelease(p);
    if ok == 0 {
        return String::new();
    }
    std::ffi::CStr::from_ptr(buf.as_ptr())
        .to_string_lossy()
        .into_owned()
}

/// The Paradiso card's device id, found by its UID and nothing else.
unsafe fn paradiso_device() -> Option<u32> {
    let c = CString::new(DEVICE_UID).unwrap();
    let uid = CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), 0x0800_0100);
    let a = Addr {
        sel: fcc(b"uidd"),
        scope: GLOBAL,
        elem: 0,
    };
    let mut dev = 0u32;
    let mut size = 4u32;
    let st = AudioObjectGetPropertyData(
        1,
        &a,
        std::mem::size_of::<*const c_void>() as u32,
        &uid as *const _ as *const c_void,
        &mut size,
        &mut dev as *mut u32 as *mut c_void,
    );
    CFRelease(uid);
    (st == 0 && dev != 0).then_some(dev)
}

/// Channels in the device's stream configuration for scope.
unsafe fn stream_channels(dev: u32, scope: u32) -> Option<u32> {
    let a = Addr {
        sel: fcc(b"slay"),
        scope,
        elem: 0,
    };
    let mut size = 0u32;
    if AudioObjectGetPropertyDataSize(dev, &a, 0, std::ptr::null(), &mut size) != 0 {
        return None;
    }
    let mut buf = vec![0u64; (size as usize).div_ceil(8).max(1)];
    if AudioObjectGetPropertyData(
        dev,
        &a,
        0,
        std::ptr::null(),
        &mut size,
        buf.as_mut_ptr() as *mut c_void,
    ) != 0
    {
        return None;
    }
    let list = buf.as_ptr() as *const BufList;
    let bufs = std::slice::from_raw_parts((*list).bufs.as_ptr(), (*list).n as usize);
    Some(bufs.iter().map(|b| b.channels).sum())
}

// ---- what the IO thread shares with the main thread ---------------------------

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Play,
    Loop,
    Record,
    Who,
}

const EVENTS: usize = 4096;

struct IoState {
    checker: Checker,
    last_call: u64,
    next_in: Option<u64>,
    next_out: Option<u64>,
    ins: u32,
    outs: u32,
}

struct Shared {
    mode: Mode,
    io: UnsafeCell<IoState>,
    callbacks: AtomicU64,
    max_gap: AtomicU64,
    /// Callback start minus its now timestamp's host time, in ticks, as i64
    /// bits: the earliest and the latest since the last report line.
    wake_min: AtomicU64,
    wake_max: AtomicU64,
    exact: AtomicU64,
    zero: AtomicU64,
    wrong: AtomicU64,
    /// Seqlock over (sample time bits, host) of the newest callback's stamp.
    stamp_seq: AtomicU64,
    stamp_sample: AtomicU64,
    stamp_host: AtomicU64,
    /// Output time minus now, and now minus input time, in frames (f64 bits).
    ahead: AtomicU64,
    behind: AtomicU64,
    ins: AtomicU32,
    outs: AtomicU32,
    peaks: [AtomicU32; 256],
    /// The checker's round trip in frames, u64::MAX before it found one.
    delay: AtomicU64,
    ev_write: AtomicU64,
    ev: [[AtomicU64; 4]; EVENTS],
    changes: Mutex<Vec<(u64, String)>>,
    dev: u32,
}
// SAFETY: io is touched only by the IO thread (Core Audio calls one IOProc
// at a time); everything else is atomic or locked.
unsafe impl Sync for Shared {}

impl Shared {
    fn push(&self, sample: u64, host: u64, e: Ev) {
        let (kind, value) = match e {
            Ev::Class(c) => (1, c as u64),
            Ev::Delay(d) => (2, d),
            Ev::InJump(j) => (3, j as u64),
            Ev::OutJump(j) => (4, j as u64),
            Ev::InChannels(n) => (5, n as u64),
            Ev::OutChannels(n) => (6, n as u64),
        };
        let i = self.ev_write.load(Relaxed);
        let slot = &self.ev[i as usize % EVENTS];
        slot[0].store(kind, Relaxed);
        slot[1].store(value, Relaxed);
        slot[2].store(sample, Relaxed);
        slot[3].store(host, Relaxed);
        self.ev_write.store(i + 1, Release);
    }

    fn stamp(&self) -> (f64, u64) {
        loop {
            let s0 = self.stamp_seq.load(Acquire);
            let s = f64::from_bits(self.stamp_sample.load(Relaxed));
            let h = self.stamp_host.load(Relaxed);
            if s0.is_multiple_of(2) && self.stamp_seq.load(Acquire) == s0 {
                return (s, h);
            }
        }
    }
}

unsafe extern "C" fn io_proc(
    _dev: u32,
    now: *const TimeStamp,
    input: *const BufList,
    in_time: *const TimeStamp,
    output: *mut BufList,
    out_time: *const TimeStamp,
    client: *mut c_void,
) -> i32 {
    let sh = &*(client as *const Shared);
    let io = &mut *sh.io.get();
    let t = mach_absolute_time();
    if io.last_call != 0 {
        sh.max_gap.fetch_max(t - io.last_call, Relaxed);
    }
    io.last_call = t;
    sh.callbacks.fetch_add(1, Relaxed);
    if !now.is_null() {
        let w = t as i64 - (*now).host as i64;
        sh.wake_min.fetch_min(w as u64 ^ (1 << 63), Relaxed);
        sh.wake_max.fetch_max(w as u64 ^ (1 << 63), Relaxed);
    }
    let mut stamp: Option<&TimeStamp> = None;

    if sh.mode != Mode::Record && !output.is_null() && (*output).n > 0 && !out_time.is_null() {
        let b = &(*output).bufs[0];
        let ch = b.channels.max(1);
        let frames = b.bytes as usize / 4 / ch as usize;
        let s0 = (*out_time).sample as u64;
        if ch != io.outs {
            io.outs = ch;
            sh.outs.store(ch, Relaxed);
            sh.push(s0, t, Ev::OutChannels(ch));
        }
        if let Some(next) = io.next_out {
            if next != s0 {
                sh.push(s0, t, Ev::OutJump(s0 as i64 - next as i64));
            }
        }
        io.next_out = Some(s0 + frames as u64);
        let out = std::slice::from_raw_parts_mut(b.data as *mut f32, frames * ch as usize);
        for (i, f) in out.chunks_exact_mut(ch as usize).enumerate() {
            for (c, s) in f.iter_mut().enumerate() {
                *s = signal(s0 + i as u64, c as u32);
            }
        }
        sh.ahead
            .store(((*out_time).sample - (*now).sample).to_bits(), Relaxed);
        stamp = Some(&*out_time);
    }

    if sh.mode != Mode::Play && !input.is_null() && (*input).n > 0 && !in_time.is_null() {
        let b = &(*input).bufs[0];
        let ch = b.channels.max(1);
        let frames = b.bytes as usize / 4 / ch as usize;
        let s0 = (*in_time).sample as u64;
        if ch != io.ins {
            io.ins = ch;
            sh.ins.store(ch, Relaxed);
            sh.push(s0, t, Ev::InChannels(ch));
        }
        if let Some(next) = io.next_in {
            if next != s0 {
                sh.push(s0, t, Ev::InJump(s0 as i64 - next as i64));
            }
        }
        io.next_in = Some(s0 + frames as u64);
        let rec = std::slice::from_raw_parts(b.data as *const f32, frames * ch as usize);
        sh.behind
            .store(((*now).sample - (*in_time).sample).to_bits(), Relaxed);
        if sh.mode == Mode::Record {
            for f in rec.chunks_exact(ch as usize) {
                for (c, s) in f.iter().enumerate().take(256) {
                    sh.peaks[c].fetch_max(s.abs().to_bits(), Relaxed);
                }
            }
            stamp = Some(&*in_time);
        } else {
            let mut n = Counts::default();
            let host = (*in_time).host;
            let outs = io.outs as usize;
            io.checker
                .check(s0, rec, ch as usize, outs, &mut n, &mut |s, e| {
                    sh.push(s, host, e)
                });
            sh.exact.fetch_add(n.exact, Relaxed);
            sh.zero.fetch_add(n.zero, Relaxed);
            sh.wrong.fetch_add(n.wrong, Relaxed);
            sh.delay.store(io.checker.delay.unwrap_or(u64::MAX), Relaxed);
        }
    }

    if let Some(ts) = stamp {
        let seq = sh.stamp_seq.load(Relaxed);
        sh.stamp_seq.store(seq + 1, Relaxed);
        std::sync::atomic::fence(Release);
        sh.stamp_sample.store(ts.sample.to_bits(), Relaxed);
        sh.stamp_host.store(ts.host, Relaxed);
        sh.stamp_seq.store(seq + 2, Release);
    }
    0
}

unsafe extern "C" fn on_change(obj: u32, n: u32, addrs: *const Addr, client: *mut c_void) -> i32 {
    let sh = &*(client as *const Shared);
    let t = mach_absolute_time();
    let addrs = std::slice::from_raw_parts(addrs, n as usize);
    let mut lines = Vec::new();
    for a in addrs {
        let what = format!(
            "object {obj} announced '{}' scope '{}' element {}",
            four(a.sel),
            four(a.scope),
            a.elem
        );
        let now = format!(
            "; device now has {} in, {} out by its stream configuration",
            stream_channels(sh.dev, INPUT).map_or("?".into(), |v| v.to_string()),
            stream_channels(sh.dev, OUTPUT).map_or("?".into(), |v| v.to_string())
        );
        lines.push((t, what + &now));
    }
    sh.changes.lock().unwrap().extend(lines);
    0
}

/// Properties to hear about on the device.
const WATCHED: [(&[u8; 4], &[u8; 4]); 10] = [
    (b"slay", b"inpt"),
    (b"slay", b"outp"),
    (b"stm#", b"glob"),
    (b"stm#", b"inpt"),
    (b"stm#", b"outp"),
    (b"nsrt", b"glob"),
    (b"diff", b"glob"),
    (b"fsiz", b"glob"),
    (b"livn", b"glob"),
    (b"pdCh", b"glob"),
];

// ---- main ------------------------------------------------------------------------

struct Args {
    mode: Mode,
    seconds: f64,
    buffer: Option<u32>,
    every: f64,
}

fn args() -> Result<Args, String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mode = match a.first().map(String::as_str) {
        Some("play") => Mode::Play,
        Some("loop") => Mode::Loop,
        Some("record") => Mode::Record,
        Some("who") => Mode::Who,
        _ => return Err("mode must be play, loop, record or who".into()),
    };
    let mut out = Args {
        mode,
        seconds: 30.0,
        buffer: None,
        every: 1.0,
    };
    let mut it = a[1..].iter();
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        let num = |v: &str| {
            v.parse::<f64>()
                .ok()
                .filter(|x| x.is_finite() && *x > 0.0)
                .ok_or(format!("{flag}: bad value {v}"))
        };
        match flag.as_str() {
            "--seconds" => out.seconds = num(v)?,
            "--every" => out.every = num(v)?,
            "--buffer" => out.buffer = Some(num(v)? as u32),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(out)
}

fn main() {
    let args = match args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!(
                "{e}\nusage: bench play|loop|record|who [--seconds n] [--buffer frames] [--every n]"
            );
            std::process::exit(2);
        }
    };
    unsafe { run(args) }
}

unsafe fn run(args: Args) {
    let tps = ticks_per_second();
    let Some(dev) = paradiso_device() else {
        eprintln!("Core Audio lists no device with UID {DEVICE_UID}: not opening anything.");
        std::process::exit(1);
    };
    println!(
        "device {dev}: '{}' by '{}', UID {DEVICE_UID}",
        get_string(dev, fcc(b"lnam")),
        get_string(dev, fcc(b"lmak"))
    );
    if let Some(f) = args.buffer {
        let st = set(dev, fcc(b"fsiz"), GLOBAL, &f);
        if st != 0 {
            println!(
                "could not set the buffer to {f} frames: {}",
                four(st as u32)
            );
        }
    }
    let u = |r: Result<u32, i32>| r.map_or("?".to_string(), |v| v.to_string());
    println!(
        "buffer {} frames; rate {} Hz; safety offset in {} out {}; latency in {} out {}; channels {} in, {} out",
        u(get(dev, fcc(b"fsiz"), GLOBAL, 0u32)),
        get(dev, fcc(b"nsrt"), GLOBAL, 0f64).map_or("?".into(), |v| v.to_string()),
        u(get(dev, fcc(b"saft"), INPUT, 0u32)),
        u(get(dev, fcc(b"saft"), OUTPUT, 0u32)),
        u(get(dev, fcc(b"ltnc"), INPUT, 0u32)),
        u(get(dev, fcc(b"ltnc"), OUTPUT, 0u32)),
        stream_channels(dev, INPUT).map_or("?".into(), |v| v.to_string()),
        stream_channels(dev, OUTPUT).map_or("?".into(), |v| v.to_string()),
    );

    if args.mode == Mode::Who {
        who(dev);
        return;
    }
    let sh: &'static Shared = Box::leak(Box::new(Shared {
        mode: args.mode,
        io: UnsafeCell::new(IoState {
            checker: Checker::new(),
            last_call: 0,
            next_in: None,
            next_out: None,
            ins: 0,
            outs: 0,
        }),
        callbacks: AtomicU64::new(0),
        max_gap: AtomicU64::new(0),
        wake_min: AtomicU64::new(u64::MAX),
        wake_max: AtomicU64::new(0),
        exact: AtomicU64::new(0),
        zero: AtomicU64::new(0),
        wrong: AtomicU64::new(0),
        stamp_seq: AtomicU64::new(0),
        stamp_sample: AtomicU64::new(0),
        stamp_host: AtomicU64::new(0),
        ahead: AtomicU64::new(0),
        behind: AtomicU64::new(0),
        ins: AtomicU32::new(0),
        outs: AtomicU32::new(0),
        peaks: [const { AtomicU32::new(0) }; 256],
        delay: AtomicU64::new(u64::MAX),
        ev_write: AtomicU64::new(0),
        ev: [const { [const { AtomicU64::new(0) }; 4] }; EVENTS],
        changes: Mutex::new(Vec::new()),
        dev,
    }));
    let client = sh as *const Shared as *mut c_void;
    for (sel, scope) in WATCHED {
        let a = Addr {
            sel: fcc(sel),
            scope: fcc(scope),
            elem: 0,
        };
        let st = AudioObjectAddPropertyListener(dev, &a, on_change, client);
        if st != 0 {
            println!(
                "(cannot listen for '{}' '{}': {})",
                four(a.sel),
                four(a.scope),
                four(st as u32)
            );
        }
    }

    let mut id: *mut c_void = std::ptr::null_mut();
    assert_eq!(
        AudioDeviceCreateIOProcID(dev, io_proc, client, &mut id),
        0,
        "AudioDeviceCreateIOProcID"
    );
    #[repr(C)]
    struct Usage {
        id: *mut c_void,
        n: u32,
        on: [u32; 1],
    }
    let off = match args.mode {
        Mode::Play => Some(INPUT),
        Mode::Record => Some(OUTPUT),
        Mode::Loop | Mode::Who => None,
    };
    if let Some(scope) = off {
        let st = set(dev, fcc(b"suse"), scope, &Usage { id, n: 1, on: [0] });
        if st != 0 {
            println!(
                "(could not switch '{}' off: {})",
                four(scope),
                four(st as u32)
            );
        }
    }
    let watcher = Card::watch().ok();
    let start_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let start_host = mach_absolute_time();
    let epoch = |host: u64| start_epoch + (host as f64 - start_host as f64) / tps;
    assert_eq!(AudioDeviceStart(dev, id), 0, "AudioDeviceStart");
    let started = Instant::now();
    println!("started at epoch {start_epoch:.3}");

    let mut read = 0u64;
    let mut last_users: Option<Instant> = None;
    let mut last = (sh.stamp(), 0u64, Counts::default(), 0u64);
    let mut first = None;
    let mut missing_at_1s: Option<u64> = None;
    let mut next_line = args.every;
    let mut total_max_gap = 0u64;
    // The owner's input head minus the card's frame now, lowest seen (every 5 ms).
    let mut lead_min = f64::INFINITY;
    // The plug-in's output head minus the card's frame now, lowest and highest seen.
    let (mut out_min, mut out_max) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut total_lead_min = f64::INFINITY;
    let (mut total_wake_min, mut total_wake_max) = (i64::MAX, i64::MIN);
    loop {
        std::thread::sleep(Duration::from_millis(5));
        let el = started.elapsed().as_secs_f64();
        if let Some(c) = watcher.as_ref() {
            let s = c.status();
            if s.owner.is_some() && s.input_head > 0 {
                // An owner that writes no input (clock) leaves the head far behind.
                let lead = s.input_head as f64 - c.frame_now();
                if lead > -48_000.0 {
                    lead_min = lead_min.min(lead);
                }
            }
            if s.output_head > 0 {
                let ahead = s.output_head as f64 - c.frame_now();
                out_min = out_min.min(ahead);
                out_max = out_max.max(ahead);
            }
        }
        for (host, text) in sh.changes.lock().unwrap().drain(..) {
            println!(
                "[{:.3}] t={:.3} {text}",
                epoch(host),
                (host as f64 - start_host as f64) / tps
            );
        }
        let w = sh.ev_write.load(Acquire);
        if w - read > EVENTS as u64 {
            println!("({} events lost)", w - read - EVENTS as u64);
            read = w - EVENTS as u64;
        }
        while read < w {
            let s = &sh.ev[read as usize % EVENTS];
            let (kind, value, sample, host) = (
                s[0].load(Relaxed),
                s[1].load(Relaxed),
                s[2].load(Relaxed),
                s[3].load(Relaxed),
            );
            let what = match kind {
                1 => format!(
                    "recording is now {:?}",
                    [Class::Unknown, Class::Exact, Class::Zero, Class::Wrong][value as usize]
                ),
                2 => format!("round trip locked at {value} frames"),
                3 => format!("input sample time jumped by {} frames", value as i64),
                4 => format!("output sample time jumped by {} frames", value as i64),
                5 => format!("input buffer has {value} channels"),
                _ => format!("output buffer has {value} channels"),
            };
            println!(
                "[{:.3}] t={:.3} frame {sample}: {what}",
                epoch(host),
                (host as f64 - start_host as f64) / tps
            );
            if kind == 1
                && value == Class::Wrong as u64
                && last_users.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(2))
            {
                // Most often another program playing to the card mixes in.
                last_users = Some(Instant::now());
                users(dev);
            }
            read += 1;
        }
        if first.is_none() {
            let s = sh.stamp();
            if s.1 != 0 {
                first = Some(s);
            }
        }
        let status = watcher.as_ref().map(|c| c.status());
        if missing_at_1s.is_none() && el >= 1.0 {
            missing_at_1s = Some(status.map_or(0, |s| s.input_missing));
        }
        if el >= next_line || el >= args.seconds {
            next_line += args.every;
            let stamp = sh.stamp();
            let calls = sh.callbacks.load(Relaxed);
            let gap = sh.max_gap.swap(0, Relaxed);
            let wmin = (sh.wake_min.swap(u64::MAX, Relaxed) ^ (1 << 63)) as i64;
            let wmax = (sh.wake_max.swap(0, Relaxed) ^ (1 << 63)) as i64;
            let wake = if calls > last.1 {
                total_wake_min = total_wake_min.min(wmin);
                total_wake_max = total_wake_max.max(wmax);
                format!(
                    "{:+.2}..{:+.2}ms",
                    wmin as f64 / tps * 1e3,
                    wmax as f64 / tps * 1e3
                )
            } else {
                "-".into()
            };
            let lead = if lead_min.is_finite() {
                format!("{lead_min:.0}")
            } else {
                "-".into()
            };
            total_lead_min = total_lead_min.min(lead_min);
            lead_min = f64::INFINITY;
            total_max_gap = total_max_gap.max(gap);
            let n = Counts {
                exact: sh.exact.load(Relaxed),
                zero: sh.zero.load(Relaxed),
                wrong: sh.wrong.load(Relaxed),
            };
            let ppm = |a: (f64, u64), b: (f64, u64)| {
                if b.1 > a.1 && a.1 != 0 {
                    ((b.0 - a.0) / ((b.1 - a.1) as f64 / tps) / 48_000.0 - 1.0) * 1e6
                } else {
                    f64::NAN
                }
            };
            let mut line = format!(
                "t={el:.1} calls={} maxgap={:.2}ms wake={wake} ppm={:+.1} stamp={:.0}@{}",
                calls - last.1,
                gap as f64 / tps * 1e3,
                ppm(last.0, stamp),
                stamp.0,
                stamp.1
            );
            match args.mode {
                Mode::Who => {}
                Mode::Loop => {
                    line += &format!(
                        " ch={}/{} exact={} zero={} wrong={} delay={} ahead={:.0} behind={:.0}",
                        sh.ins.load(Relaxed),
                        sh.outs.load(Relaxed),
                        n.exact - last.2.exact,
                        n.zero - last.2.zero,
                        n.wrong - last.2.wrong,
                        delay_text(sh.delay.load(Relaxed), "-"),
                        f64::from_bits(sh.ahead.load(Relaxed)),
                        f64::from_bits(sh.behind.load(Relaxed)),
                    )
                }
                Mode::Play => {
                    line += &format!(
                        " ch=out {} ahead={:.0}",
                        sh.outs.load(Relaxed),
                        f64::from_bits(sh.ahead.load(Relaxed))
                    )
                }
                Mode::Record => {
                    let ch = sh.ins.load(Relaxed) as usize;
                    let peaks: Vec<f32> = (0..ch.min(256))
                        .map(|c| f32::from_bits(sh.peaks[c].swap(0, Relaxed)))
                        .collect();
                    let db = |p: f32| 20.0 * (p as f64).log10();
                    let loud: Vec<String> = peaks
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| **p > 0.0)
                        .map(|(c, p)| format!("{}:{:.2}", c + 1, db(*p)))
                        .collect();
                    line += &format!(" ch=in {ch} nonzero channels (dBFS) [{}]", loud.join(" "));
                }
            }
            if let Some(s) = status {
                line += &format!(
                    " | card {}x{} gen {} owner {} missing {} ownerlead>={lead} outhead={out_min:.0}..{out_max:.0}",
                    s.inputs,
                    s.outputs,
                    s.generation,
                    s.owner.map_or("none".into(), |p| p.to_string()),
                    s.input_missing
                );
            }
            println!("{line}");
            (out_min, out_max) = (f64::INFINITY, f64::NEG_INFINITY);
            last = (stamp, calls, n, 0);
        }
        if el >= args.seconds {
            break;
        }
    }
    AudioDeviceStop(dev, id);
    AudioDeviceDestroyIOProcID(dev, id);
    for (sel, scope) in WATCHED {
        let a = Addr {
            sel: fcc(sel),
            scope: fcc(scope),
            elem: 0,
        };
        AudioObjectRemovePropertyListener(dev, &a, on_change, client);
    }
    let stamp = sh.stamp();
    let n = Counts {
        exact: sh.exact.load(Relaxed),
        zero: sh.zero.load(Relaxed),
        wrong: sh.wrong.load(Relaxed),
    };
    let whole = first.map_or(f64::NAN, |a: (f64, u64)| {
        ((stamp.0 - a.0) / ((stamp.1 - a.1) as f64 / tps) / 48_000.0 - 1.0) * 1e6
    });
    let missing = watcher.as_ref().map(|c| c.status().input_missing);
    println!(
        "summary: {:.1} s, {} callbacks, longest gap {:.2} ms, rate over the run {whole:+.2} ppm, frames exact {} zero {} wrong {}, round trip {}, events {}, callbacks started {:+.2} to {:+.2} ms from their now stamp, owner input lead at least {total_lead_min:.0} frames, card input frames missing at 1 s {} and at the end {}",
        started.elapsed().as_secs_f64(),
        sh.callbacks.load(Relaxed),
        total_max_gap as f64 / tps * 1e3,
        n.exact,
        n.zero,
        n.wrong,
        delay_text(sh.delay.load(Relaxed), "none"),
        sh.ev_write.load(Relaxed),
        total_wake_min as f64 / tps * 1e3,
        total_wake_max as f64 / tps * 1e3,
        missing_at_1s.map_or("?".into(), |v| v.to_string()),
        missing.map_or("?".into(), |v| v.to_string()),
    );
}

/// The round trip as published by the IO thread, or `none`.
fn delay_text(d: u64, none: &str) -> String {
    if d == u64::MAX {
        none.to_string()
    } else {
        d.to_string()
    }
}

/// Ids in an object-list property of obj.
unsafe fn ids(obj: u32, sel: u32, scope: u32) -> Vec<u32> {
    let a = Addr {
        sel,
        scope,
        elem: 0,
    };
    let mut size = 0u32;
    if AudioObjectGetPropertyDataSize(obj, &a, 0, std::ptr::null(), &mut size) != 0 {
        return Vec::new();
    }
    let mut v = vec![0u32; size as usize / 4];
    if AudioObjectGetPropertyData(
        obj,
        &a,
        0,
        std::ptr::null(),
        &mut size,
        v.as_mut_ptr() as *mut c_void,
    ) != 0
    {
        return Vec::new();
    }
    v.truncate(size as usize / 4);
    v
}

/// Whether the card is a default device, and which processes use it.
unsafe fn who(dev: u32) {
    for (sel, what) in [
        (b"dOut", "default output"),
        (b"dIn ", "default input"),
        (b"sOut", "default system (alert) output"),
    ] {
        let d = get(1, fcc(sel), GLOBAL, 0u32);
        println!(
            "{what}: {}",
            match d {
                Ok(d) if d == dev => "the Paradiso card".to_string(),
                Ok(_) => "another device".to_string(),
                Err(st) => format!("unknown ({})", four(st as u32)),
            }
        );
    }
    users(dev);
}

/// Lists the processes Core Audio says use the card.
unsafe fn users(dev: u32) {
    let procs = ids(1, fcc(b"prs#"), GLOBAL);
    println!(
        "{} Core Audio process objects; those using the card:",
        procs.len()
    );
    for p in procs {
        let out = ids(p, fcc(b"pdv#"), OUTPUT).contains(&dev);
        let inp = ids(p, fcc(b"pdv#"), INPUT).contains(&dev);
        if !(out || inp) {
            continue;
        }
        let pid = get(p, fcc(b"ppid"), GLOBAL, 0i32).unwrap_or(-1);
        let running_out = get(p, fcc(b"piro"), GLOBAL, 0u32).unwrap_or(0);
        let running_in = get(p, fcc(b"piri"), GLOBAL, 0u32).unwrap_or(0);
        println!(
            "  pid {pid} {}: output {} (running {}), input {} (running {})",
            get_string(p, fcc(b"pbid")),
            out,
            running_out != 0,
            inp,
            running_in != 0
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn played(from: u64, frames: usize, chans: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| (0..chans).map(move |c| signal(from + i as u64, c as u32)))
            .collect()
    }

    #[test]
    fn signal_stays_below_minus_80_dbfs_and_is_never_zero() {
        for f in 0..100_000u64 {
            for c in 0..4 {
                let s = signal(f, c);
                assert!(s != 0.0 && s.abs() <= LEVEL, "{s}");
            }
        }
    }

    #[test]
    fn finds_the_delay_and_counts_exact_frames() {
        let mut ch = Checker::new();
        let mut n = Counts::default();
        let mut evs = Vec::new();
        let rec = played(1_000, 64, 2);
        ch.check(1_192, &rec, 2, 2, &mut n, &mut |t, e| evs.push((t, e)));
        assert_eq!(
            n,
            Counts {
                exact: 64,
                zero: 0,
                wrong: 0
            }
        );
        assert_eq!(
            evs,
            vec![(1_192, Ev::Delay(192)), (1_192, Ev::Class(Class::Exact))]
        );
    }

    #[test]
    fn a_repeat_is_wrong_or_a_new_delay_and_zeros_are_zero() {
        let mut ch = Checker::new();
        let mut n = Counts::default();
        let mut evs = Vec::new();
        ch.check(1_192, &played(1_000, 64, 2), 2, 2, &mut n, &mut |t, e| {
            evs.push((t, e))
        });
        ch.check(1_256, &vec![0.0; 32 * 2], 2, 2, &mut n, &mut |t, e| {
            evs.push((t, e))
        });
        // The same 64 played frames again: they come back at a new delay.
        ch.check(1_288, &played(1_000, 64, 2), 2, 2, &mut n, &mut |t, e| {
            evs.push((t, e))
        });
        assert_eq!(n.exact, 128);
        assert_eq!(n.zero, 32);
        assert!(evs.contains(&(1_288, Ev::Delay(288))), "{evs:?}");
        // Something never played is wrong.
        let mut junk = played(1_000, 4, 2);
        junk[3] = 0.5;
        ch.check(2_000, &junk, 2, 2, &mut n, &mut |_, _| {});
        assert!(n.wrong >= 1);
    }

    #[test]
    fn channels_beyond_the_outputs_must_be_zero() {
        let mut ch = Checker::new();
        let mut n = Counts::default();
        let mut rec = Vec::new();
        for i in 0..16u64 {
            rec.extend([signal(500 + i, 0), signal(500 + i, 1), 0.0, 0.0]);
        }
        ch.check(700, &rec, 4, 2, &mut n, &mut |_, _| {});
        assert_eq!(n.exact, 16);
    }
}
