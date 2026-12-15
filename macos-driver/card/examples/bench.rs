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
//!           bit, and reports the round-trip delay. With `paradiso card`
//!           looping streams, use --steps24 and --play/--expect.
//!   record  input only: the peak of each channel recorded.
//!   who     opens nothing: says whether the card is the default input or
//!           output, and lists the processes Core Audio says use the card.
//! Options:
//!   --seconds <n>  how long to run (default 30)
//!   --buffer <n>   IO buffer in frames (default: Core Audio's)
//!   --every <n>    seconds between report lines (default 1)
//!   --steps24      play whole 24-bit steps (k / 2^23, 1 <= |k| <= 838), so
//!                  the signal comes back bit for bit through an L24 stream
//!   --play <a-b>   play only these output channels (repeatable); the rest
//!                  play 0.0. Default: every output channel
//!   --expect <a-b>[:<c-d>]
//!                  outputs a-b must come back on inputs c-d (default: a-b),
//!                  each route at its own round trip (repeatable). Every
//!                  input no route names must be exactly 0.0. Default: the
//!                  --play ranges on the same inputs; with neither flag,
//!                  every output on the input of its number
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
/// Largest step of the 24-bit signal: 838 / 2^23 is just under LEVEL.
const MAX_STEP: u32 = 838;
/// Most routes (`--expect`) one run checks.
const MAX_ROUTES: usize = 16;
/// Frames a new round trip must hold for, where the buffer has them, before
/// it is taken: one frame of a few channels of the 24-bit signal is too
/// easily met by chance somewhere in MAX_DELAY frames.
const VERIFY: usize = 16;
/// The owner's input lead is sampled from two reads (the head, then the
/// card's frame now); a sample whose reads took longer than this many
/// frames (0.5 ms) is left out.
const LEAD_SAMPLE_MAX_FRAMES: f64 = 24.0;

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Signal {
    /// Any f32 within LEVEL: exact through the card, not through L24.
    Wide,
    /// Whole 24-bit steps, k / 2^23 with 1 <= |k| <= MAX_STEP: exact through
    /// L24 and f32 both ways.
    Steps24,
}

/// The sample played on output channel ch (from 0) at output frame (sample
/// time) frame: never 0, never above LEVEL.
fn signal(sig: Signal, frame: u64, ch: u32) -> f32 {
    let h = mix64(frame.wrapping_mul(512) ^ ch as u64);
    match sig {
        Signal::Wide => {
            let k = (h >> 40) as i32 - (1 << 23);
            let k = if k == 0 { 1 } else { k };
            k as f32 * (LEVEL / 8_388_608.0)
        }
        Signal::Steps24 => {
            let k = ((h >> 40) % MAX_STEP as u64) as i32 + 1;
            let k = if h & 1 == 0 { k } else { -k };
            k as f32 / 8_388_608.0
        }
    }
}

/// Output channels `out..out + len` expected back on inputs `inp..inp + len`
/// (from 0), all at one round trip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Route {
    out: usize,
    inp: usize,
    len: usize,
}

impl Route {
    /// This route cut to a card of ins inputs and outs outputs.
    fn fit(self, ins: usize, outs: usize) -> Route {
        Route {
            len: self
                .len
                .min(ins.saturating_sub(self.inp))
                .min(outs.saturating_sub(self.out)),
            ..self
        }
    }

    fn carries(&self, input: usize) -> bool {
        (self.inp..self.inp + self.len).contains(&input)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Unknown,
    /// Every route is the signal played a fixed delay earlier (its own) and
    /// every other input is exactly 0.0.
    Exact,
    /// Every channel is exactly 0.0.
    Zero,
    /// Anything else: a repeat, a skip, a damaged sample, a route silent
    /// while another plays, a stray sample.
    Wrong,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ev {
    Class(Class),
    /// Route (from 0) and its round trip.
    Delay(usize, u64),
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
    /// Frames with a non-zero sample on an input no route names (also
    /// counted wrong): bleed from one range into another.
    stray: u64,
}

/// Classifies recorded frames against the signal.
struct Checker {
    signal: Signal,
    /// None: every output channel the card has comes back on the input of
    /// the same number (the default, for paradiso-card loop).
    routes: Option<([Route; MAX_ROUTES], usize)>,
    delays: [Option<u64>; MAX_ROUTES],
    pending: [Option<Pending>; MAX_ROUTES],
    /// Frames that fit every route but on a round trip still being
    /// checked: counted (exact or wrong) once it is taken or broken.
    held: u64,
    held_from: u64,
    class: Class,
}

/// Whether frame f carries route r's channels as played at frame played.
fn route_is(sig: Signal, f: &[f32], r: Route, played: u64) -> bool {
    (0..r.len).all(|k| f[r.inp + k].to_bits() == signal(sig, played, (r.out + k) as u32).to_bits())
}

/// The round trip at which route r's channels in the frames from rest's
/// first (input frame t) on are the signal, and how many frames it was
/// checked over: VERIFY, or fewer where the buffer ends sooner.
fn find_delay(sig: Signal, rest: &[f32], ins: usize, r: Route, t: u64) -> Option<(u64, u64)> {
    let want = rest[r.inp].to_bits();
    let frames = (rest.len() / ins).min(VERIFY);
    (0..=MAX_DELAY.min(t))
        .find(|&d| {
            signal(sig, t - d, r.out as u32).to_bits() == want
                && (0..frames)
                    .all(|j| route_is(sig, &rest[j * ins..(j + 1) * ins], r, t + j as u64 - d))
        })
        .map(|d| (d, frames as u64))
}

/// A round trip found on fewer than VERIFY frames because the buffer ended:
/// checked on, frame by frame, into the next buffers before it is taken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pending {
    delay: u64,
    /// The frame it was found at.
    from: u64,
    /// The first frame not yet checked against it.
    next: u64,
    /// Frames checked against it: frames seen, not the span since `from`,
    /// which a gap between buffers would make longer.
    checked: u64,
}

/// How one frame fits one route.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    Good,
    /// On a round trip still being checked.
    Pending,
    Bad,
}

impl Checker {
    /// Every output back on the input of the same number.
    fn all(signal: Signal) -> Checker {
        Checker {
            signal,
            routes: None,
            delays: [None; MAX_ROUTES],
            pending: [None; MAX_ROUTES],
            held: 0,
            held_from: 0,
            class: Class::Unknown,
        }
    }

    /// Only these routes; every other input must be zero.
    fn routes(signal: Signal, routes: &[Route]) -> Checker {
        assert!(routes.len() <= MAX_ROUTES);
        let mut r = [Route {
            out: 0,
            inp: 0,
            len: 0,
        }; MAX_ROUTES];
        r[..routes.len()].copy_from_slice(routes);
        Checker {
            routes: Some((r, routes.len())),
            ..Checker::all(signal)
        }
    }

    /// The routes as they fit a card of ins inputs and outs outputs.
    fn fitted(&self, ins: usize, outs: usize) -> ([Route; MAX_ROUTES], usize) {
        match self.routes {
            Some((r, n)) => {
                let mut f = r;
                for x in f.iter_mut().take(n) {
                    *x = x.fit(ins, outs);
                }
                (f, n)
            }
            None => {
                let mut f = [Route {
                    out: 0,
                    inp: 0,
                    len: 0,
                }; MAX_ROUTES];
                f[0].len = ins.min(outs);
                (f, 1)
            }
        }
    }

    /// Checks interleaved frames recorded from input sample time first on.
    /// Searches for a new delay at most once a call for each route (it costs
    /// up to MAX_DELAY hashes). A delay is taken only once VERIFY frames
    /// have held it, across calls if the buffer ends sooner; the frames
    /// meanwhile are counted when it is taken (exact) or broken (wrong).
    fn check(
        &mut self,
        first: u64,
        samples: &[f32],
        ins: usize,
        outs: usize,
        n: &mut Counts,
        ev: &mut dyn FnMut(u64, Ev),
    ) {
        let sig = self.signal;
        let (routes, count) = self.fitted(ins, outs);
        let routes = &routes[..count];
        let mut searched = 0u32;
        for (i, f) in samples.chunks_exact(ins).enumerate() {
            let t = first + i as u64;
            if f.iter().all(|s| s.to_bits() == 0) {
                self.break_pending(n, ev);
                self.count(t, Class::Zero, n, ev);
                continue;
            }
            let stray = f
                .iter()
                .enumerate()
                .any(|(c, s)| s.to_bits() != 0 && !routes.iter().any(|r| r.carries(c)));
            if stray {
                n.stray += 1;
            }
            let mut fits = [Fit::Good; MAX_ROUTES];
            // Round trips taken on this frame: (found at, route, delay).
            let mut taken = [(0u64, 0usize, 0u64); MAX_ROUTES];
            let mut takes = 0;
            for (g, &r) in routes.iter().enumerate() {
                if r.len == 0 {
                    continue;
                }
                if self.delays[g].is_some_and(|d| t >= d && route_is(sig, f, r, t - d)) {
                    continue;
                }
                fits[g] = Fit::Bad;
                if let Some(mut p) = self.pending[g] {
                    if t < p.next {
                        fits[g] = Fit::Pending;
                    } else if t >= p.delay && route_is(sig, f, r, t - p.delay) {
                        p.next = t + 1;
                        p.checked += 1;
                        self.pending[g] = Some(p);
                        fits[g] = Fit::Pending;
                    } else {
                        // Broken: the frames held for it are wrong.
                        self.pending[g] = None;
                        self.release(Class::Wrong, n, ev);
                    }
                }
                if fits[g] == Fit::Bad && searched & (1 << g) == 0 {
                    searched |= 1 << g;
                    if let Some((d, frames)) = find_delay(sig, &samples[i * ins..], ins, r, t) {
                        self.pending[g] = Some(Pending {
                            delay: d,
                            from: t,
                            next: t + frames,
                            checked: frames,
                        });
                        fits[g] = Fit::Pending;
                    }
                }
                if let Some(p) = self.pending[g].filter(|p| p.checked >= VERIFY as u64) {
                    self.pending[g] = None;
                    if self.delays[g] != Some(p.delay) {
                        self.delays[g] = Some(p.delay);
                        taken[takes] = (p.from, g, p.delay);
                        takes += 1;
                    }
                    fits[g] = Fit::Good;
                }
            }
            let fits = &fits[..count];
            let none = !routes.iter().any(|r| r.len > 0);
            if stray || none || fits.contains(&Fit::Bad) {
                self.break_pending(n, ev);
                for &(at, g, d) in &taken[..takes] {
                    ev(at, Ev::Delay(g, d));
                }
                self.count(t, Class::Wrong, n, ev);
            } else if fits.contains(&Fit::Pending) {
                for &(at, g, d) in &taken[..takes] {
                    ev(at, Ev::Delay(g, d));
                }
                if self.held == 0 {
                    self.held_from = t;
                }
                self.held += 1;
            } else {
                // Every route good: the frames held were exact.
                for &(at, g, d) in &taken[..takes] {
                    ev(at, Ev::Delay(g, d));
                }
                self.release(Class::Exact, n, ev);
                self.count(t, Class::Exact, n, ev);
            }
        }
    }

    /// Counts frames, noting a change of class at `t`.
    fn count_many(
        &mut self,
        t: u64,
        frames: u64,
        class: Class,
        n: &mut Counts,
        ev: &mut dyn FnMut(u64, Ev),
    ) {
        match class {
            Class::Exact => n.exact += frames,
            Class::Zero => n.zero += frames,
            _ => n.wrong += frames,
        }
        if frames > 0 && class != self.class {
            self.class = class;
            ev(t, Ev::Class(class));
        }
    }

    fn count(&mut self, t: u64, class: Class, n: &mut Counts, ev: &mut dyn FnMut(u64, Ev)) {
        self.count_many(t, 1, class, n, ev);
    }

    /// Counts the frames held, as `class`.
    fn release(&mut self, class: Class, n: &mut Counts, ev: &mut dyn FnMut(u64, Ev)) {
        let (from, held) = (self.held_from, self.held);
        self.held = 0;
        self.count_many(from, held, class, n, ev);
    }

    /// A frame that fits no round trip being checked: they are dropped,
    /// and the frames held for them are wrong.
    fn break_pending(&mut self, n: &mut Counts, ev: &mut dyn FnMut(u64, Ev)) {
        self.pending = [None; MAX_ROUTES];
        self.release(Class::Wrong, n, ev);
    }

    /// At the end of a run: frames still held for a round trip being
    /// checked never got their VERIFY frames, so they count as wrong.
    fn finish(&mut self, n: &mut Counts, ev: &mut dyn FnMut(u64, Ev)) {
        self.break_pending(n, ev);
    }
}

/// A range of channels as typed, counted from 1: "3" or "3-4". Gives the
/// first (from 0) and the count.
fn parse_range(s: &str) -> Result<(usize, usize), String> {
    let bad = || format!("bad channel range {s:?}: give 3 or 3-4, counted from 1");
    let (a, b) = s.split_once('-').unwrap_or((s, s));
    let a: usize = a.trim().parse().map_err(|_| bad())?;
    let b: usize = b.trim().parse().map_err(|_| bad())?;
    if a == 0 || b < a || b > 256 {
        return Err(bad());
    }
    Ok((a - 1, b - a + 1))
}

/// An `--expect` value: "3-4" (outputs 3-4 on inputs 3-4) or "3-4:5-6"
/// (outputs 3-4 on inputs 5-6).
fn parse_route(s: &str) -> Result<Route, String> {
    let (o, i) = s.split_once(':').unwrap_or((s, s));
    let (out, len) = parse_range(o)?;
    let (inp, ilen) = parse_range(i)?;
    if len != ilen {
        return Err(format!(
            "--expect {s}: outputs and inputs must be the same number of channels"
        ));
    }
    Ok(Route { out, inp, len })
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
    stray: AtomicU64,
    /// The checker's round trip of each route in frames, u64::MAX before
    /// it found one.
    delays: [AtomicU64; MAX_ROUTES],
    /// Routes the checker has (1 for the default).
    routes: usize,
    signal: Signal,
    /// Output channels played (bit c for channel c from 0); the rest are 0.0.
    played: [u64; 4],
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
            Ev::Delay(g, d) => (2, d | (g as u64) << 48),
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
                *s = if c < 256 && sh.played[c / 64] & (1 << (c % 64)) != 0 {
                    signal(sh.signal, s0 + i as u64, c as u32)
                } else {
                    0.0
                };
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
            sh.stray.fetch_add(n.stray, Relaxed);
            for (slot, d) in sh.delays.iter().zip(io.checker.delays) {
                slot.store(d.unwrap_or(u64::MAX), Relaxed);
            }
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
    signal: Signal,
    /// Output channels played (from 0, first and count); None: all.
    play: Option<Vec<(usize, usize)>>,
    /// Routes checked; empty: every output on the input of its number.
    routes: Vec<Route>,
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
        signal: Signal::Wide,
        play: None,
        routes: Vec::new(),
    };
    let mut it = a[1..].iter();
    while let Some(flag) = it.next() {
        if flag == "--steps24" {
            out.signal = Signal::Steps24;
            continue;
        }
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
            "--play" => out.play.get_or_insert_with(Vec::new).push(parse_range(v)?),
            "--expect" => out.routes.push(parse_route(v)?),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    settle_routes(&mut out)?;
    Ok(out)
}

/// With --play and no --expect, the played channels are expected back on
/// the inputs of the same numbers. Every expected output must be played.
fn settle_routes(a: &mut Args) -> Result<(), String> {
    if let Some(play) = &a.play {
        if a.routes.is_empty() {
            a.routes = play
                .iter()
                .map(|&(out, len)| Route { out, inp: out, len })
                .collect();
        }
        for r in &a.routes {
            if !(r.out..r.out + r.len).all(|c| play.iter().any(|&(f, n)| (f..f + n).contains(&c))) {
                return Err(format!(
                    "--expect: outputs {} are not all played (--play)",
                    range_text(r.out, r.len)
                ));
            }
        }
    }
    if a.routes.len() > MAX_ROUTES {
        return Err(format!("at most {MAX_ROUTES} --expect routes"));
    }
    for (i, r) in a.routes.iter().enumerate() {
        if let Some(o) = a.routes[..i]
            .iter()
            .find(|o| (r.inp..r.inp + r.len).any(|c| o.carries(c)))
        {
            return Err(format!(
                "--expect: inputs {} and {} overlap",
                range_text(o.inp, o.len),
                range_text(r.inp, r.len)
            ));
        }
    }
    Ok(())
}

/// The played-channel mask for Shared::played.
fn played_mask(play: &Option<Vec<(usize, usize)>>) -> [u64; 4] {
    match play {
        None => [u64::MAX; 4],
        Some(p) => {
            let mut m = [0u64; 4];
            for &(f, n) in p {
                for c in f..(f + n).min(256) {
                    m[c / 64] |= 1 << (c % 64);
                }
            }
            m
        }
    }
}

/// Channels from 0 shown as typed, from 1: "3" or "3-4".
fn range_text(first: usize, len: usize) -> String {
    if len == 1 {
        format!("{}", first + 1)
    } else {
        format!("{}-{}", first + 1, first + len)
    }
}

fn main() {
    let args = match args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!(
                "{e}\nusage: bench play|loop|record|who [--seconds n] [--buffer frames] [--every n] [--steps24] [--play 1-2 ...] [--expect 1-2[:5-6] ...]"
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
            checker: if args.routes.is_empty() {
                Checker::all(args.signal)
            } else {
                Checker::routes(args.signal, &args.routes)
            },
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
        stray: AtomicU64::new(0),
        delays: [const { AtomicU64::new(u64::MAX) }; MAX_ROUTES],
        routes: args.routes.len().max(1),
        signal: args.signal,
        played: played_mask(&args.play),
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
                // The head and the card's frame now are two reads: when this
                // thread was held between them the head is old by then, and
                // the difference reads low by as long as it was held (seen
                // once as -78 frames in a run whose owner never fell under
                // +75 and whose card missed no frame). Such a sample is
                // left out: frame now is read again and the two must be
                // within 0.5 ms of each other.
                let before = c.frame_now();
                let s_head = c.status().input_head as f64;
                let after = c.frame_now();
                let lead = s_head - after;
                if lead > -48_000.0 && after - before <= LEAD_SAMPLE_MAX_FRAMES {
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
                2 => {
                    let (g, d) = ((value >> 48) as usize, value & ((1 << 48) - 1));
                    match args.routes.get(g) {
                        Some(r) => format!(
                            "round trip locked at {d} frames for outputs {} on inputs {}",
                            range_text(r.out, r.len),
                            range_text(r.inp, r.len)
                        ),
                        None => format!("round trip locked at {d} frames"),
                    }
                }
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
                stray: sh.stray.load(Relaxed),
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
                        " ch={}/{} exact={} zero={} wrong={} stray={} delay={} ahead={:.0} behind={:.0}",
                        sh.ins.load(Relaxed),
                        sh.outs.load(Relaxed),
                        n.exact - last.2.exact,
                        n.zero - last.2.zero,
                        n.wrong - last.2.wrong,
                        n.stray - last.2.stray,
                        delays_text(sh, "-"),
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
    // The IO proc is gone, so the checker is this thread's: frames it still
    // holds for a round trip being checked go into the tally.
    {
        let io = &mut *sh.io.get();
        let mut n = Counts::default();
        io.checker.finish(&mut n, &mut |_, _| {});
        if n.wrong > 0 {
            println!(
                "at the end: {} frames held for a round trip being checked never got their {VERIFY} matching frames: counted wrong",
                n.wrong
            );
        }
        sh.exact.fetch_add(n.exact, Relaxed);
        sh.zero.fetch_add(n.zero, Relaxed);
        sh.wrong.fetch_add(n.wrong, Relaxed);
        sh.stray.fetch_add(n.stray, Relaxed);
    }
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
        stray: sh.stray.load(Relaxed),
    };
    let whole = first.map_or(f64::NAN, |a: (f64, u64)| {
        ((stamp.0 - a.0) / ((stamp.1 - a.1) as f64 / tps) / 48_000.0 - 1.0) * 1e6
    });
    let missing = watcher.as_ref().map(|c| c.status().input_missing);
    println!(
        "summary: {:.1} s, {} callbacks, longest gap {:.2} ms, rate over the run {whole:+.2} ppm, frames exact {} zero {} wrong {} (stray {}), round trip {}, events {}, callbacks started {:+.2} to {:+.2} ms from their now stamp, owner input lead at least {total_lead_min:.0} frames, card input frames missing at 1 s {} and at the end {}",
        started.elapsed().as_secs_f64(),
        sh.callbacks.load(Relaxed),
        total_max_gap as f64 / tps * 1e3,
        n.exact,
        n.zero,
        n.wrong,
        n.stray,
        delays_text(sh, "none"),
        sh.ev_write.load(Relaxed),
        total_wake_min as f64 / tps * 1e3,
        total_wake_max as f64 / tps * 1e3,
        missing_at_1s.map_or("?".into(), |v| v.to_string()),
        missing.map_or("?".into(), |v| v.to_string()),
    );
}

/// The round trip of each route as published by the IO thread (`none`
/// for one not found), joined by '/'.
fn delays_text(sh: &Shared, none: &str) -> String {
    sh.delays[..sh.routes]
        .iter()
        .map(|d| match d.load(Relaxed) {
            u64::MAX => none.to_string(),
            d => d.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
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

    const W: Signal = Signal::Wide;
    const S: Signal = Signal::Steps24;

    fn played(sig: Signal, from: u64, frames: usize, chans: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| (0..chans).map(move |c| signal(sig, from + i as u64, c as u32)))
            .collect()
    }

    fn run(
        ch: &mut Checker,
        first: u64,
        rec: &[f32],
        ins: usize,
        outs: usize,
    ) -> (Counts, Vec<(u64, Ev)>) {
        let mut n = Counts::default();
        let mut evs = Vec::new();
        ch.check(first, rec, ins, outs, &mut n, &mut |t, e| evs.push((t, e)));
        (n, evs)
    }

    #[test]
    fn signal_stays_below_minus_80_dbfs_and_is_never_zero() {
        for sig in [W, S] {
            for f in 0..100_000u64 {
                for c in 0..4 {
                    let s = signal(sig, f, c);
                    assert!(s != 0.0 && s.abs() <= LEVEL, "{s}");
                }
            }
        }
    }

    #[test]
    fn steps24_is_whole_24_bit_steps_and_survives_rounding_to_24_bits() {
        let mut seen = std::collections::HashSet::new();
        for f in 0..200_000u64 {
            let s = signal(S, f, (f % 8) as u32);
            let k = s * 8_388_608.0;
            assert_eq!(k, k.round(), "{s}");
            assert!((1.0..=MAX_STEP as f32).contains(&k.abs()), "{k}");
            // What an L24 encoder and decoder do to it.
            assert_eq!(
                (k.round() as i32 as f32 / 8_388_608.0).to_bits(),
                s.to_bits()
            );
            seen.insert(k as i32);
        }
        // Every step, both signs.
        assert_eq!(seen.len(), 2 * MAX_STEP as usize);
    }

    #[test]
    fn finds_the_delay_and_counts_exact_frames() {
        let mut ch = Checker::all(W);
        let (n, evs) = run(&mut ch, 1_192, &played(W, 1_000, 64, 2), 2, 2);
        assert_eq!(
            n,
            Counts {
                exact: 64,
                zero: 0,
                wrong: 0,
                stray: 0
            }
        );
        assert_eq!(
            evs,
            vec![(1_192, Ev::Delay(0, 192)), (1_192, Ev::Class(Class::Exact))]
        );
    }

    #[test]
    fn a_repeat_is_wrong_or_a_new_delay_and_zeros_are_zero() {
        let mut ch = Checker::all(W);
        let mut n = Counts::default();
        let mut evs = Vec::new();
        ch.check(
            1_192,
            &played(W, 1_000, 64, 2),
            2,
            2,
            &mut n,
            &mut |t, e| evs.push((t, e)),
        );
        ch.check(1_256, &vec![0.0; 32 * 2], 2, 2, &mut n, &mut |t, e| {
            evs.push((t, e))
        });
        // The same 64 played frames again: they come back at a new delay.
        ch.check(
            1_288,
            &played(W, 1_000, 64, 2),
            2,
            2,
            &mut n,
            &mut |t, e| evs.push((t, e)),
        );
        assert_eq!(n.exact, 128);
        assert_eq!(n.zero, 32);
        assert!(evs.contains(&(1_288, Ev::Delay(0, 288))), "{evs:?}");
        // Something never played is wrong.
        let mut junk = played(W, 1_000, 4, 2);
        junk[3] = 0.5;
        ch.check(2_000, &junk, 2, 2, &mut n, &mut |_, _| {});
        assert!(n.wrong >= 1);
    }

    #[test]
    fn channels_beyond_the_outputs_must_be_zero() {
        let mut ch = Checker::all(W);
        let mut rec = Vec::new();
        for i in 0..16u64 {
            rec.extend([signal(W, 500 + i, 0), signal(W, 500 + i, 1), 0.0, 0.0]);
        }
        let (n, _) = run(&mut ch, 700, &rec, 4, 2);
        assert_eq!(n.exact, 16);
    }

    /// Frames of ins inputs with outputs (from 0) out.. played at frame
    /// from + i - delay landing on inputs inp.. for each (out, inp, len,
    /// delay).
    fn routed(
        sig: Signal,
        t: u64,
        frames: usize,
        ins: usize,
        routes: &[(usize, usize, usize, u64)],
    ) -> Vec<f32> {
        let mut rec = vec![0.0; frames * ins];
        for (i, f) in rec.chunks_exact_mut(ins).enumerate() {
            for &(out, inp, len, d) in routes {
                for k in 0..len {
                    f[inp + k] = signal(sig, t + i as u64 - d, (out + k) as u32);
                }
            }
        }
        rec
    }

    #[test]
    fn steps24_on_one_channel_locks_at_the_true_delay() {
        // 1676 values a sample: one frame alone is met by chance within
        // MAX_DELAY frames; VERIFY frames are not.
        for t in [30_000u64, 47_123, 90_001] {
            let mut ch = Checker::routes(
                S,
                &[Route {
                    out: 0,
                    inp: 0,
                    len: 1,
                }],
            );
            let (n, evs) = run(&mut ch, t, &routed(S, t, 512, 1, &[(0, 0, 1, 4_321)]), 1, 1);
            assert_eq!(n.exact, 512, "{evs:?}");
            assert_eq!(evs[0], (t, Ev::Delay(0, 4_321)));
        }
    }

    #[test]
    fn a_round_trip_found_where_a_buffer_ends_is_checked_on_into_the_next() {
        let route = [Route {
            out: 0,
            inp: 0,
            len: 1,
        }];
        let t = 30_000;
        let mut ch = Checker::routes(S, &route);
        let mut n = Counts::default();
        let mut evs = Vec::new();
        // The signal comes back 4 frames before the first buffer ends.
        let first = routed(S, t, 4, 1, &[(0, 0, 1, 4_321)]);
        ch.check(t, &first, 1, 1, &mut n, &mut |t, e| evs.push((t, e)));
        assert!(evs.is_empty(), "taken on 4 frames: {evs:?}");
        assert_eq!(n, Counts::default());
        let next = routed(S, t + 4, 60, 1, &[(0, 0, 1, 4_321)]);
        ch.check(t + 4, &next, 1, 1, &mut n, &mut |t, e| evs.push((t, e)));
        assert_eq!(n.exact, 64);
        assert_eq!((n.wrong, n.zero), (0, 0));
        assert_eq!(
            evs,
            [(t, Ev::Delay(0, 4_321)), (t, Ev::Class(Class::Exact))]
        );
        // Buffers shorter than VERIFY frames still lock, across several.
        let mut ch = Checker::routes(S, &route);
        let mut n = Counts::default();
        let mut evs = Vec::new();
        for k in 0..16 {
            let at = t + 5 * k;
            let rec = routed(S, at, 5, 1, &[(0, 0, 1, 4_321)]);
            ch.check(at, &rec, 1, 1, &mut n, &mut |t, e| evs.push((t, e)));
        }
        assert_eq!(n.exact, 80);
        assert_eq!(evs[0], (t, Ev::Delay(0, 4_321)));
    }

    #[test]
    fn a_gap_between_buffers_does_not_count_as_frames_checked() {
        let route = [Route {
            out: 0,
            inp: 0,
            len: 1,
        }];
        let t = 30_000;
        let mut ch = Checker::routes(S, &route);
        let mut n = Counts::default();
        let mut evs = Vec::new();
        let mut take = |ch: &mut Checker, at: u64, frames: usize, n: &mut Counts| {
            let rec = routed(S, at, frames, 1, &[(0, 0, 1, 4_321)]);
            ch.check(at, &rec, 1, 1, n, &mut |t, e| evs.push((t, e)));
        };
        // 4 frames, then 100 frames later 11 more: 15 checked, not taken.
        take(&mut ch, t, 4, &mut n);
        take(&mut ch, t + 104, 11, &mut n);
        assert_eq!(n, Counts::default());
        // The 16th frame checked takes it.
        take(&mut ch, t + 115, 1, &mut n);
        assert_eq!(n.exact, 16);
        assert_eq!(evs[0], (t, Ev::Delay(0, 4_321)));
    }

    #[test]
    fn frames_held_at_the_end_of_a_run_are_counted() {
        let route = [Route {
            out: 0,
            inp: 0,
            len: 1,
        }];
        let t = 30_000;
        let mut ch = Checker::routes(S, &route);
        let mut n = Counts::default();
        let rec = routed(S, t, 4, 1, &[(0, 0, 1, 4_321)]);
        ch.check(t, &rec, 1, 1, &mut n, &mut |_, _| {});
        assert_eq!(n, Counts::default());
        ch.finish(&mut n, &mut |_, _| {});
        assert_eq!((n.exact, n.wrong), (0, 4));
    }

    #[test]
    fn a_short_match_at_a_buffers_end_is_not_taken_when_the_next_buffer_breaks_it() {
        let route = [Route {
            out: 0,
            inp: 0,
            len: 1,
        }];
        let t = 30_000;
        let mut ch = Checker::routes(S, &route);
        let mut n = Counts::default();
        let mut evs = Vec::new();
        // Four frames that fit a round trip of 300; then the true one.
        let first = routed(S, t, 4, 1, &[(0, 0, 1, 300)]);
        ch.check(t, &first, 1, 1, &mut n, &mut |t, e| evs.push((t, e)));
        let next = routed(S, t + 4, 64, 1, &[(0, 0, 1, 4_321)]);
        ch.check(t + 4, &next, 1, 1, &mut n, &mut |t, e| evs.push((t, e)));
        assert!(!evs.contains(&(t, Ev::Delay(0, 300))), "{evs:?}");
        assert_eq!((n.exact, n.wrong), (64, 4));
        assert_eq!(
            evs,
            [
                (t, Ev::Class(Class::Wrong)),
                (t + 4, Ev::Delay(0, 4_321)),
                (t + 4, Ev::Class(Class::Exact))
            ]
        );
    }

    #[test]
    fn outputs_come_back_on_other_inputs_each_at_its_own_delay() {
        // Outputs 1-2 on inputs 1-2 and outputs 3-4 on inputs 5-6, of 8 in.
        let routes = [
            Route {
                out: 0,
                inp: 0,
                len: 2,
            },
            Route {
                out: 2,
                inp: 4,
                len: 2,
            },
        ];
        let mut ch = Checker::routes(S, &routes);
        let rec = routed(S, 10_000, 256, 8, &[(0, 0, 2, 300), (2, 4, 2, 301)]);
        let (n, evs) = run(&mut ch, 10_000, &rec, 8, 16);
        assert_eq!(
            n,
            Counts {
                exact: 256,
                zero: 0,
                wrong: 0,
                stray: 0
            }
        );
        assert!(evs.contains(&(10_000, Ev::Delay(0, 300))), "{evs:?}");
        assert!(evs.contains(&(10_000, Ev::Delay(1, 301))), "{evs:?}");
    }

    #[test]
    fn bleed_onto_an_input_no_route_names_is_stray_and_wrong() {
        let routes = [Route {
            out: 2,
            inp: 4,
            len: 2,
        }];
        let mut ch = Checker::routes(S, &routes);
        // Outputs 3-4 also land on inputs 3-4: a mapping bleeding.
        let rec = routed(S, 10_000, 64, 8, &[(2, 4, 2, 200), (2, 2, 2, 200)]);
        let (n, _) = run(&mut ch, 10_000, &rec, 8, 8);
        assert_eq!(
            n,
            Counts {
                exact: 0,
                zero: 0,
                wrong: 64,
                stray: 64
            }
        );
        // The wrong channels of the right signal on the route is wrong too.
        let mut ch = Checker::routes(S, &routes);
        let rec = routed(S, 10_000, 64, 8, &[(0, 4, 2, 200)]);
        let (n, _) = run(&mut ch, 10_000, &rec, 8, 8);
        assert_eq!((n.exact, n.wrong, n.stray), (0, 64, 0));
    }

    #[test]
    fn one_route_silent_while_another_plays_is_wrong() {
        let routes = [
            Route {
                out: 0,
                inp: 0,
                len: 2,
            },
            Route {
                out: 2,
                inp: 2,
                len: 2,
            },
        ];
        let mut ch = Checker::routes(S, &routes);
        let rec = routed(S, 10_000, 64, 4, &[(0, 0, 2, 200)]);
        let (n, _) = run(&mut ch, 10_000, &rec, 4, 4);
        assert_eq!((n.exact, n.wrong, n.stray), (0, 64, 0));
    }

    fn parsed(v: &[&str]) -> Result<Args, String> {
        let mut a = Args {
            mode: Mode::Loop,
            seconds: 1.0,
            buffer: None,
            every: 1.0,
            signal: S,
            play: None,
            routes: Vec::new(),
        };
        let mut it = v.iter();
        while let Some(&f) = it.next() {
            let x = it.next().unwrap();
            match f {
                "--play" => a.play.get_or_insert_with(Vec::new).push(parse_range(x)?),
                _ => a.routes.push(parse_route(x)?),
            }
        }
        settle_routes(&mut a)?;
        Ok(a)
    }

    #[test]
    fn ranges_and_routes_are_typed_from_1() {
        assert_eq!(parse_range("3"), Ok((2, 1)));
        assert_eq!(parse_range("1-8"), Ok((0, 8)));
        assert!(parse_range("0-2").is_err());
        assert!(parse_range("4-3").is_err());
        assert!(parse_range("x").is_err());
        assert_eq!(
            parse_route("3-4:5-6"),
            Ok(Route {
                out: 2,
                inp: 4,
                len: 2
            })
        );
        assert!(parse_route("3-4:5-7").is_err());
        // --play alone expects the same inputs back.
        let a = parsed(&["--play", "1-2", "--play", "3-4"]).unwrap();
        assert_eq!(
            a.routes,
            vec![
                Route {
                    out: 0,
                    inp: 0,
                    len: 2
                },
                Route {
                    out: 2,
                    inp: 2,
                    len: 2
                }
            ]
        );
        assert_eq!(played_mask(&a.play), [0b1111, 0, 0, 0]);
        assert_eq!(played_mask(&None), [u64::MAX; 4]);
        // An expected output not played, and overlapping inputs, are refused.
        assert!(parsed(&["--play", "1-2", "--expect", "3-4"]).is_err());
        assert!(parsed(&["--play", "1-4", "--expect", "1-2:5-6", "--expect", "3-4:6-7"]).is_err());
        assert!(parsed(&["--play", "1-4", "--expect", "1-2", "--expect", "3-4:5-6"]).is_ok());
        assert_eq!(range_text(4, 2), "5-6");
        assert_eq!(range_text(4, 1), "5");
    }
}
