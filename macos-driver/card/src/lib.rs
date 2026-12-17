// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Library for the program that owns the Paradiso sound card.
//!
//! The plug-in keeps the card's audio and clock in named shared memory
//! ([`SHM_NAME`]). A [`Card`] maps it and either watches (reads status and
//! the card time) or owns the card's streams: it writes what the card's
//! input plays, reads what programs sent to the card's output, and publishes
//! the clock the card should follow. One program owns the card at a time.
//!
//! # Staying attached
//!
//! The ring calls return `Err(Reconfigured)` when the card changed under
//! this `Card`: its channel counts changed, Core Audio restarted (the
//! plug-in set the memory up afresh), or this owning `Card` lost the card
//! to another program. Call [`Card::reattach`] then. After a restart it
//! claims the card again; if another program holds it, it says
//! [`AttachError::Busy`] and the ring calls keep returning `Reconfigured`
//! until a later `reattach` succeeds.
//!
//! [`Card::reattach`] can block for about a second (it waits for a channel
//! change to settle) and makes system calls, so keep it off a real-time
//! thread, unlike the ring calls.
//!
//! # Contracts for an owner
//!
//! - Write input from one thread only, each frame at most once per
//!   attachment (write forward only). A `Card` is `Send` but not `Sync`.
//! - Publish the clock more often than every 0.5 s (see
//!   [`Card::publish_clock`]).
//!
//! # When the clock moves
//!
//! A plug-in with the idle ticker advances the card's clock, and applies a
//! published target, all the time: when Core Audio asks it for a zero
//! timestamp (while some program runs IO on the card) and, with no IO, from
//! a thread of its own every quarter of a zero period. The card time
//! ([`Card::time`]) is then never more than about 1.25 periods (0.43 s) old
//! while no program has IO started, and up to about 2.25 periods (0.77 s)
//! while one has IO started but Core Audio is not asking (the ticker steps
//! in only once the latest zero timestamp is two periods old), so an owner
//! can settle the card on its clock before any program starts.
//!
//! A plug-in without the idle ticker advances the clock only when Core Audio asks for a zero
//! timestamp. With no IO on such a card the card time goes stale, a
//! published target is not applied and the rate in [`Status::ppm`] stays
//! where it was. So an owner that publishes its own fixed line (with
//! [`Card::publish_target`]) while that card is idle will find the card that
//! far off the line when IO starts, and the card then chases it, at up to
//! 100 ppm off the line's ratio (the plug-in's `MAX_CORRECTION_PPM`, reached
//! and left by its 20 ppm a period slew limit): about 4.8 frames a second, so
//! 480 frames (10 ms) take some 100 s to close. [`Card::publish_clock`] does
//! not have this problem, since it draws the line through the card's current
//! frame: an owner that finds itself far from its line should re-anchor with
//! it rather than wait for the card to catch up.
//!
//! [`control`] talks to the installed card through Core Audio.

pub mod control;

use paradiso_card_layout::{
    valid_channels, OpenError, Region, LAYOUT_VERSION, REGION_BYTES, SAMPLE_RATE, SHM_NAME,
};
use std::ffi::CString;
use std::sync::Mutex;

pub use paradiso_card_layout::names;
pub use paradiso_card_layout::{CardTime, ClockTarget, Reconfigured};

/// Frames ahead of [`Card::frame_now`] to write input at.
pub const DEFAULT_INPUT_LEAD: u64 = 144;
/// Frames behind [`Card::frame_now`] to read output at.
pub const DEFAULT_OUTPUT_LAG: u64 = 48;

/// Why a `Card` could not attach.
#[derive(Debug)]
pub enum AttachError {
    /// The card's memory is not there, or the plug-in has not set it up, or
    /// (for [`Card::watch`] and [`Card::own`]) Core Audio does not list the
    /// card, as after an uninstall that left the memory behind.
    NotInstalled,
    /// The memory was laid out for another version of the card. `found` is
    /// 0 when its size already shows it is not this version's.
    Version { found: u32, expected: u32 },
    /// Another program owns the card.
    Busy { pid: u32 },
    /// The system refused (opening, sizing or mapping the memory).
    Os(std::io::Error),
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttachError::NotInstalled => {
                f.write_str("The Paradiso sound card is not installed (run macos-driver/install.sh).")
            }
            AttachError::Version { found, expected } => write!(
                f,
                "The Paradiso sound card is layout version {found}, this program needs version {expected}: reinstall the card (run macos-driver/install.sh)."
            ),
            AttachError::Busy { pid } => {
                write!(f, "Another program (process {pid}) is using the Paradiso sound card.")
            }
            AttachError::Os(e) => write!(f, "Cannot reach the Paradiso sound card's memory: {e}"),
        }
    }
}

impl std::error::Error for AttachError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AttachError::Os(e) => Some(e),
            _ => None,
        }
    }
}

/// What the card is doing, as the shared memory says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    pub inputs: u32,
    pub outputs: u32,
    pub generation: u32,
    pub owner: Option<u32>,
    pub output_head: u64,
    pub input_head: u64,
    pub input_missing: u64,
    /// The card's rate since its latest zero timestamp, in ppm away from
    /// 48 kHz; 0 before the plug-in published one.
    pub ppm: f64,
}

/// (name, pid) of every card a `Card` in this process owns, so two `Card`s
/// of one process cannot both write the input ring (the region's claim
/// lets a pid claim again, so it cannot tell them apart).
static OWNED: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

fn owned() -> std::sync::MutexGuard<'static, Vec<(String, u32)>> {
    OWNED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The card's shared memory, mapped. Watching or owning; owning releases
/// its claim on drop.
pub struct Card {
    name: String,
    map: *mut u8,
    region: Region,
    /// Generation, instance and counts as attached.
    gen: u32,
    instance: u64,
    channels: (usize, usize),
    /// The pid this `Card` owns the card as; None when watching.
    pid: Option<u32>,
    ticks_per_second: f64,
}

// SAFETY: the mapping belongs to this Card alone, and every shared field it
// reaches is an atomic. Not Sync: one thread at a time keeps the input
// ring's one-writer contract.
unsafe impl Send for Card {}

impl Card {
    /// Attaches to the installed card to read its status and time.
    pub fn watch() -> Result<Card, AttachError> {
        Card::require_installed()?;
        Card::watch_named(SHM_NAME)
    }

    /// Attaches to the installed card and claims its streams for this process.
    pub fn own() -> Result<Card, AttachError> {
        Card::require_installed()?;
        Card::own_named(SHM_NAME)
    }

    /// `watch` on the memory called `name`, without asking Core Audio.
    pub fn watch_named(name: &str) -> Result<Card, AttachError> {
        Card::attach(name)
    }

    /// `own` on the memory called `name`, without asking Core Audio.
    pub fn own_named(name: &str) -> Result<Card, AttachError> {
        Card::own_named_as(name, std::process::id())
    }

    /// `own_named` claiming as `pid` (not 0), for tests that stand in for
    /// two programs.
    #[doc(hidden)]
    pub fn own_named_as(name: &str, pid: u32) -> Result<Card, AttachError> {
        let mut owned = owned();
        if owned.iter().any(|(n, p)| n == name && *p == pid) {
            return Err(AttachError::Busy { pid });
        }
        let mut card = Card::attach(name)?;
        card.claim(pid)?;
        card.pid = Some(pid);
        owned.push((name.to_string(), pid));
        Ok(card)
    }

    fn require_installed() -> Result<(), AttachError> {
        if control::installed() {
            Ok(())
        } else {
            Err(AttachError::NotInstalled)
        }
    }

    fn attach(name: &str) -> Result<Card, AttachError> {
        let map = map(name)?;
        // SAFETY: map holds REGION_BYTES, page aligned, until this Card drops it.
        let region = match unsafe { Region::open(map) } {
            Ok(r) => r,
            Err(e) => {
                unsafe { unmap(map) };
                return Err(match e {
                    OpenError::NotACard => AttachError::NotInstalled,
                    OpenError::Version { found, expected } => {
                        AttachError::Version { found, expected }
                    }
                    // Layout version 2: another geometry or host clock is
                    // memory laid out for another card build.
                    OpenError::Geometry | OpenError::HostClock { .. } => AttachError::Version {
                        found: 0,
                        expected: LAYOUT_VERSION,
                    },
                });
            }
        };
        let (gen, instance, channels) = match settled(&region) {
            Ok(v) => v,
            Err(e) => {
                unsafe { unmap(map) };
                return Err(e);
            }
        };
        Ok(Card {
            name: name.to_string(),
            map,
            region,
            gen,
            instance,
            channels,
            pid: None,
            ticks_per_second: host_ticks_per_second(),
        })
    }

    fn claim(&self, pid: u32) -> Result<(), AttachError> {
        self.region
            .claim(pid, host_now(), self.ticks_per_second, alive)
            .map_err(|b| AttachError::Busy { pid: b.pid })
    }

    /// Maps the memory afresh and takes its channel counts, generation and
    /// instance again; an owning `Card` claims the card again. Call it after
    /// a ring call returned `Reconfigured`. On an error this `Card` stays
    /// as it was and the ring calls keep returning `Reconfigured`; try again
    /// later. After it succeeds an owner can publish the clock at once (a
    /// reconfigure or restart unset the old target).
    pub fn reattach(&mut self) -> Result<(), AttachError> {
        let mut fresh = Card::attach(&self.name)?;
        if let Some(pid) = self.pid {
            fresh.claim(pid)?;
        }
        std::mem::swap(&mut self.map, &mut fresh.map);
        std::mem::swap(&mut self.region, &mut fresh.region);
        self.gen = fresh.gen;
        self.instance = fresh.instance;
        self.channels = fresh.channels;
        // `fresh` now holds the old mapping and no pid: dropping it unmaps
        // that and releases nothing.
        Ok(())
    }

    /// (inputs, outputs) as attached.
    pub fn channels(&self) -> (usize, usize) {
        self.channels
    }

    /// The card's latest zero timestamp (all zeros before the plug-in's first).
    /// Its read may try many times while the plug-in writes it: not for a
    /// real-time thread, which has [`Card::time_rt`].
    pub fn time(&self) -> CardTime {
        self.region.card_time()
    }

    /// [`Card::time`] for a real-time thread: None when the plug-in was in
    /// the middle of writing it on each of a few tries.
    pub fn time_rt(&self) -> Option<CardTime> {
        self.region.card_time_rt()
    }

    /// Input frames the card found missing since it was set up, as
    /// [`Status::input_missing`]: one atomic read, for a real-time thread.
    pub fn input_missing(&self) -> u64 {
        self.region.input_missing()
    }

    /// The card's frame count now, on the line of its latest zero timestamp.
    pub fn frame_now(&self) -> f64 {
        frame_on(&self.time(), host_now())
    }

    /// True while this `Card` owns the card it attached to.
    fn owning(&self) -> bool {
        match self.pid {
            Some(pid) => {
                self.region.instance() == self.instance && self.region.owner() == Some(pid)
            }
            None => false,
        }
    }

    /// Owner only: asks the card to run at `ratio` times 48 kHz from where it
    /// is now (the target line goes through the card's current frame). This
    /// is also the heartbeat: the card ignores a target older than 0.5 s and
    /// another program may take the card from an owner silent for 2 s, so
    /// call it more often than every 0.5 s. Does nothing on a watching
    /// `Card`, or once this one has lost the card (a ring call then says
    /// `Reconfigured`).
    pub fn publish_clock(&self, ratio: f64) {
        if !self.owning() {
            return;
        }
        let now = host_now();
        let frame = frame_on(&self.region.card_time(), now);
        self.region.publish_target(
            ClockTarget {
                host_ticks: now,
                frame,
                ratio,
            },
            now,
        );
    }

    /// Owner only: publishes `t` as the card's target line, with the
    /// heartbeat. Same rules as [`Card::publish_clock`].
    pub fn publish_target(&self, t: ClockTarget) {
        if self.owning() {
            self.region.publish_target(t, host_now());
        }
    }

    /// Owner: writes interleaved frames, at the attached input count, for
    /// the card's input from `frame` on (usually `frame_now` plus
    /// [`DEFAULT_INPUT_LEAD`]). Write each frame once, forward only, from
    /// one thread. `Err(Reconfigured)` when the card changed or this
    /// `Card` lost it: [`Card::reattach`]. A watching `Card` writes
    /// nothing and returns `Ok`.
    pub fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Reconfigured> {
        if self.pid.is_none() {
            return Ok(());
        }
        if !self.owning() {
            return Err(Reconfigured);
        }
        self.region.put_input(self.gen, frame, samples)
    }

    /// Fills `out` with interleaved frames, at the attached output count,
    /// that programs played to the card from `frame` on (usually
    /// `frame_now` minus [`DEFAULT_OUTPUT_LAG`]); returns how many frames
    /// the card held, the rest being silence. `Err(Reconfigured)` as for
    /// [`Card::write_input`]. A watching `Card` may read too.
    pub fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Reconfigured> {
        if self.region.instance() != self.instance || (self.pid.is_some() && !self.owning()) {
            return Err(Reconfigured);
        }
        self.region.take_output(self.gen, frame, out)
    }

    /// What the memory says now (not as attached).
    pub fn status(&self) -> Status {
        let r = &self.region;
        let (inputs, outputs) = r
            .channels()
            .unwrap_or((self.channels.0 as u32, self.channels.1 as u32));
        let t = r.card_time();
        let ppm = if t.ticks_per_frame.is_finite() && t.ticks_per_frame > 0.0 {
            (self.ticks_per_second / (SAMPLE_RATE as f64 * t.ticks_per_frame) - 1.0) * 1e6
        } else {
            0.0
        };
        Status {
            inputs,
            outputs,
            generation: r.generation(),
            owner: r.owner(),
            output_head: r.output_head(),
            input_head: r.input_head(),
            input_missing: r.input_missing(),
            ppm,
        }
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            self.region.release(pid);
            owned().retain(|(n, p)| !(n == &self.name && *p == pid));
        }
        // SAFETY: nothing uses the mapping after this.
        unsafe { unmap(self.map) };
    }
}

/// The frame count at `now` on `t`'s line; `t.frame` if `t` has no rate yet.
fn frame_on(t: &CardTime, now: u64) -> f64 {
    if t.ticks_per_frame.is_finite() && t.ticks_per_frame > 0.0 {
        t.frame_at(now)
    } else {
        t.frame as f64
    }
}

/// A stable generation (not mid-reconfigure), with the instance and counts
/// that go with it. Waits up to about a second for a reconfigure to finish.
/// Counts the card cannot have (outside 2 to 256) mean a damaged header and
/// are an error, so [`Card::channels`] is always in range.
fn settled(r: &Region) -> Result<(u32, u64, (usize, usize)), AttachError> {
    for _ in 0..1_000 {
        let gen = r.generation();
        let instance = r.instance();
        if gen.is_multiple_of(2) {
            if let Some((i, o)) = r.channels() {
                if r.generation() == gen && r.instance() == instance {
                    if !(valid_channels(i) && valid_channels(o)) {
                        return Err(AttachError::Os(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("the card's header gives channel counts {i} in, {o} out, which it cannot have"),
                        )));
                    }
                    return Ok((gen, instance, (i as usize, o as usize)));
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    Err(AttachError::Os(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the card stayed in the middle of a channel change",
    )))
}

/// Opens the named memory read-write without creating it, checks its size
/// and maps it shared.
fn map(name: &str) -> Result<*mut u8, AttachError> {
    let c = CString::new(name).map_err(|_| AttachError::NotInstalled)?;
    let os = || AttachError::Os(std::io::Error::last_os_error());
    unsafe {
        let fd = libc::shm_open(c.as_ptr(), libc::O_RDWR, 0 as libc::c_uint);
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::ENOENT) => AttachError::NotInstalled,
                _ => AttachError::Os(e),
            });
        }
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            let e = os();
            libc::close(fd);
            return Err(e);
        }
        match st.st_size as usize {
            REGION_BYTES => {}
            // Opened by the plug-in but not sized yet.
            0 => {
                libc::close(fd);
                return Err(AttachError::NotInstalled);
            }
            _ => {
                libc::close(fd);
                return Err(AttachError::Version {
                    found: 0,
                    expected: LAYOUT_VERSION,
                });
            }
        }
        let p = libc::mmap(
            std::ptr::null_mut(),
            REGION_BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        if p == libc::MAP_FAILED {
            let e = os();
            libc::close(fd);
            return Err(e);
        }
        libc::close(fd);
        Ok(p as *mut u8)
    }
}

/// # Safety
/// `p` came from `map` and nothing uses it any more.
unsafe fn unmap(p: *mut u8) {
    libc::munmap(p as *mut libc::c_void, REGION_BYTES);
}

/// Whether process `pid` exists (one we may not signal still does).
fn alive(pid: u32) -> bool {
    unsafe {
        libc::kill(pid as libc::pid_t, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}
extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
}

fn host_now() -> u64 {
    unsafe { mach_absolute_time() }
}

fn host_ticks_per_second() -> f64 {
    let mut tb = Timebase { numer: 0, denom: 0 };
    unsafe { mach_timebase_info(&mut tb) };
    1e9 * tb.denom as f64 / tb.numer as f64
}
