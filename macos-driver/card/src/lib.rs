// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Library for the program that owns the Anyway Card.
//!
//! The plug-in keeps the card's audio and clock in named shared memory. A
//! [`Card`] maps it and either watches (reads status and the card time) or
//! owns the card's streams: it writes what the card's input plays, reads
//! what programs sent to the card's output, and publishes the clock the
//! card should follow. One program owns the card at a time.
//!
//! # Only the user at the screen
//!
//! The memory's name is a secret, new each time the plug-in makes the
//! memory. [`Card::watch`] and [`Card::own`] ask Core Audio for it (the
//! device property `pdAc`), and the plug-in gives it only to programs of
//! the user at the Mac's screen; anyone else gets
//! [`AttachError::NotConsoleUser`]. The memory is mapped only if it
//! belongs to `_coreaudiod`, the plug-in's user, and has this layout. When
//! another user comes to the screen the plug-in withdraws the memory at
//! once: the ring calls return `Reconfigured` and [`Card::reattach`] says
//! [`AttachError::NotConsoleUser`] until this user is back.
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

use anyway_card_layout::{
    valid_channels, OpenError, Region, LAYOUT_VERSION, REGION_BYTES, SAMPLE_RATE,
};
use control::AccessError;
use std::ffi::CString;
use std::sync::Mutex;

pub use anyway_card_layout::names;
pub use anyway_card_layout::{CardTime, ClockTarget, Reconfigured};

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
    /// The card's memory goes only to programs of the user at the Mac's
    /// screen, and this program's user is not (another user is, or the
    /// login window). Try again when this user is back at the screen.
    NotConsoleUser,
    /// The plug-in withdrew the memory this `Card` names (it made new
    /// memory when another user came to the screen).
    Revoked,
    /// Core Audio answered the request for the card's memory with a value
    /// meant for another request, each time it was asked (a caching
    /// problem in Core Audio). Nothing was opened.
    AnswerNotForUs,
    /// The system refused (opening, sizing or mapping the memory).
    Os(std::io::Error),
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttachError::NotInstalled => {
                f.write_str("The Anyway Card is not installed (run macos-driver/install.sh).")
            }
            AttachError::Version { found, expected } => write!(
                f,
                "The Anyway Card is layout version {found}, this program needs version {expected}: reinstall the card (run macos-driver/install.sh)."
            ),
            AttachError::Busy { pid } => {
                write!(f, "Another program (process {pid}) is using the Anyway Card.")
            }
            AttachError::NotConsoleUser => f.write_str(
                "Another user is at the Mac's screen; the card goes to that user's Anyway.",
            ),
            AttachError::Revoked => f.write_str(
                "The Anyway Card withdrew this memory (the user at the Mac's screen changed).",
            ),
            AttachError::AnswerNotForUs => f.write_str(
                "Core Audio answered the request for the Anyway Card's memory with a value meant \
                 for another request (a Core Audio caching problem); nothing was opened.",
            ),
            AttachError::Os(e) => write!(f, "Cannot reach the Anyway Card's memory: {e}"),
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

impl From<AccessError> for AttachError {
    fn from(e: AccessError) -> AttachError {
        match e {
            AccessError::NotInstalled => AttachError::NotInstalled,
            AccessError::NotConsoleUser => AttachError::NotConsoleUser,
            AccessError::OldPlugin { layout } => AttachError::Version {
                found: layout,
                expected: LAYOUT_VERSION,
            },
            AccessError::BadName => AttachError::Os(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the card gave a memory name that is not one",
            )),
            AccessError::AnswerNotForUs => AttachError::AnswerNotForUs,
            AccessError::NoRandom(errno) => {
                AttachError::Os(std::io::Error::from_raw_os_error(errno))
            }
            AccessError::Refused(st) => AttachError::Os(std::io::Error::other(format!(
                "Core Audio refused the card's memory name: {}",
                control::status_text(st)
            ))),
        }
    }
}

/// Where a `Card` finds its memory.
enum Source {
    /// Through Core Audio (`pdAc`), asked again at each attach.
    Hal,
    /// Under a name the caller gave (tests and benches).
    Named(String),
    /// Under the name a function gives, asked again at each attach: stands
    /// in for Core Audio's `pdAc` in tests that run the plug-in in process.
    Asked(Ask),
}

/// What `Card::own_asking` asks for the name: None when refused.
pub type Ask = std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>;

impl Source {
    /// What OWNED knows this card by.
    fn key(&self) -> &str {
        match self {
            Source::Hal => "the installed card",
            Source::Named(n) => n,
            Source::Asked(_) => "the card asked for",
        }
    }
}

/// Asks for the name again this many times, 50 ms apart, when the memory
/// it named was withdrawn or removed meanwhile, or the plug-in refused
/// while it made new memory for a new user at the screen (a rotation in
/// progress); a program of a user not at the screen gets
/// `NotConsoleUser` after about 0.2 s.
const HAL_TRIES: u32 = 5;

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
    source: Source,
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
    /// [`AttachError::NotConsoleUser`] when this program's user is not at
    /// the Mac's screen.
    pub fn watch() -> Result<Card, AttachError> {
        Card::require_installed()?;
        Card::attach(Source::Hal)
    }

    /// Attaches to the installed card and claims its streams for this
    /// process. [`AttachError::NotConsoleUser`] when this program's user
    /// is not at the Mac's screen.
    pub fn own() -> Result<Card, AttachError> {
        Card::require_installed()?;
        Card::own_from(Source::Hal, std::process::id())
    }

    /// `watch` on the memory called `name`, without asking Core Audio.
    /// The memory must belong to `_coreaudiod` or to this program's user.
    pub fn watch_named(name: &str) -> Result<Card, AttachError> {
        Card::attach(Source::Named(name.to_string()))
    }

    /// `own` on the memory called `name`, without asking Core Audio.
    pub fn own_named(name: &str) -> Result<Card, AttachError> {
        Card::own_named_as(name, std::process::id())
    }

    /// `own_named` claiming as `pid` (not 0), for tests that stand in for
    /// two programs.
    #[doc(hidden)]
    pub fn own_named_as(name: &str, pid: u32) -> Result<Card, AttachError> {
        Card::own_from(Source::Named(name.to_string()), pid)
    }

    /// `own` on the memory `ask` names, asking again at each
    /// `reattach` as `own` asks Core Audio: for tests that run the plug-in
    /// in this process.
    #[doc(hidden)]
    pub fn own_asking(ask: Ask, pid: u32) -> Result<Card, AttachError> {
        Card::own_from(Source::Asked(ask), pid)
    }

    fn own_from(source: Source, pid: u32) -> Result<Card, AttachError> {
        let mut owned = owned();
        let key = source.key().to_string();
        if owned.iter().any(|(n, p)| *n == key && *p == pid) {
            return Err(AttachError::Busy { pid });
        }
        let mut card = Card::attach(source)?;
        card.claim(pid)?;
        card.pid = Some(pid);
        owned.push((key, pid));
        Ok(card)
    }

    fn require_installed() -> Result<(), AttachError> {
        if control::installed() {
            Ok(())
        } else {
            Err(AttachError::NotInstalled)
        }
    }

    /// Maps the memory `source` names. Through Core Audio, the name is
    /// asked for again if the memory it named was withdrawn meanwhile.
    fn attach(source: Source) -> Result<Card, AttachError> {
        match &source {
            Source::Named(name) => {
                let mut owners = vec![unsafe { libc::geteuid() }];
                owners.extend(coreaudiod_uid());
                let name = name.clone();
                Card::attach_at(&name, &owners, source)
            }
            Source::Asked(ask) => {
                let mut owners = vec![unsafe { libc::geteuid() }];
                owners.extend(coreaudiod_uid());
                let name = ask().ok_or(AttachError::NotConsoleUser)?;
                Card::attach_at(&name, &owners, source)
            }
            Source::Hal => {
                let owners = [coreaudiod_uid().ok_or_else(|| {
                    AttachError::Os(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "the user _coreaudiod, the card's, is not known",
                    ))
                })?];
                let mut tries = 0;
                loop {
                    // Refused while the plug-in makes new memory for a new
                    // user at the screen (it answers again within a wake),
                    // or given memory withdrawn or removed meanwhile: ask again.
                    let got = control::access_name()
                        .map_err(AttachError::from)
                        .and_then(|name| Card::map_checked(name.as_str(), &owners));
                    match got {
                        Err(
                            AttachError::Revoked
                            | AttachError::NotInstalled
                            | AttachError::NotConsoleUser,
                        ) if tries + 1 < HAL_TRIES => {
                            tries += 1;
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        Err(e) => return Err(e),
                        Ok((map, region)) => return Card::settle(map, region, Source::Hal),
                    }
                }
            }
        }
    }

    fn attach_at(name: &str, owners: &[u32], source: Source) -> Result<Card, AttachError> {
        let (map, region) = Card::map_checked(name, owners)?;
        Card::settle(map, region, source)
    }

    /// Maps `name` if it belongs to one of `owners` and holds a region of
    /// this layout.
    fn map_checked(name: &str, owners: &[u32]) -> Result<(*mut u8, Region), AttachError> {
        let map = map(name, owners)?;
        // SAFETY: map holds REGION_BYTES, page aligned, until this Card drops it.
        match unsafe { Region::open(map) } {
            Ok(r) => Ok((map, r)),
            Err(e) => {
                unsafe { unmap(map) };
                Err(match e {
                    OpenError::NotACard => AttachError::NotInstalled,
                    OpenError::Revoked => AttachError::Revoked,
                    OpenError::Version { found, expected } => {
                        AttachError::Version { found, expected }
                    }
                })
            }
        }
    }

    fn settle(map: *mut u8, region: Region, source: Source) -> Result<Card, AttachError> {
        let (gen, instance, channels) = match settled(&region) {
            Ok(v) => v,
            Err(e) => {
                unsafe { unmap(map) };
                return Err(e);
            }
        };
        Ok(Card {
            source,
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
        let source = match &self.source {
            Source::Hal => Source::Hal,
            Source::Named(n) => Source::Named(n.clone()),
            Source::Asked(a) => Source::Asked(a.clone()),
        };
        let mut fresh = Card::attach(source)?;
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
            let key = self.source.key();
            owned().retain(|(n, p)| !(n == key && *p == pid));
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

/// What a plug-in left when it went (Core Audio restarted with the plug-in
/// gone, as after an uninstall): the memory its record names
/// ([`anyway_card_layout::held`]) is withdrawn, so an engine still mapping
/// it stops, and its name removed, and so is the object that held the old
/// fixed name. Run as root (the objects are `_coreaudiod`'s); only objects
/// of `_coreaudiod`'s are touched, and only a name the plug-in makes.
/// True if memory was found and removed.
pub fn remove_left_memory() -> std::io::Result<bool> {
    let owner = coreaudiod_uid().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "the user _coreaudiod, the card's, is not known",
        )
    })?;
    remove_left_memory_at(anyway_card_layout::LEGACY_SHM_NAME, owner, |n| {
        anyway_card_layout::AccessName::parse(n).is_some()
    })
}

/// `remove_left_memory` for the object `held`, objects of `owner`, and
/// names `allowed` lets through: for tests.
#[doc(hidden)]
pub fn remove_left_memory_at(
    held: &str,
    owner: u32,
    allowed: impl Fn(&str) -> bool,
) -> std::io::Result<bool> {
    use anyway_card_layout::held::read_record;
    const HELD_MODE: u32 = 0o600;
    let c = CString::new(held).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    // SAFETY: plain system calls; the page is mapped read-only and unmapped
    // before return.
    let name = unsafe {
        let fd = libc::shm_open(c.as_ptr(), libc::O_RDONLY, 0 as libc::c_uint);
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ENOENT) => Ok(false),
                _ => Err(e),
            };
        }
        let mut st: libc::stat = std::mem::zeroed();
        let ok = libc::fstat(fd, &mut st) == 0
            && st.st_uid == owner
            && (st.st_mode as u32) & 0o7777 == HELD_MODE
            && st.st_size as usize >= anyway_card_layout::held::RECORD_BYTES;
        let name = if ok {
            let size = st.st_size as usize;
            let p = libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            );
            if p == libc::MAP_FAILED {
                None
            } else {
                let page = std::slice::from_raw_parts(p as *const u8, size);
                let n = read_record(page).map(str::to_string);
                libc::munmap(p, size);
                n
            }
        } else {
            None
        };
        libc::close(fd);
        if !ok {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the object holding the old fixed name is not the plug-in's",
            ));
        }
        name
    };
    let mut removed = false;
    if let Some(name) = name.filter(|n| allowed(n)) {
        if let Ok(p) = map(&name, &[owner]) {
            // SAFETY: map holds REGION_BYTES, page aligned.
            unsafe {
                if matches!(Region::open(p), Ok(_) | Err(OpenError::Version { .. })) {
                    Region::from_init(p).revoke();
                }
                unmap(p);
            }
            if let Ok(n) = CString::new(name) {
                unsafe { libc::shm_unlink(n.as_ptr()) };
            }
            removed = true;
        }
    }
    unsafe { libc::shm_unlink(c.as_ptr()) };
    Ok(removed)
}

/// Whether memory owned by `uid` may be mapped: only one of `owners`.
fn owner_allowed(uid: u32, owners: &[u32]) -> bool {
    owners.contains(&uid)
}

/// The uid of `_coreaudiod`, the user the plug-in runs as and the owner of
/// the memory it makes; looked up, not assumed.
fn coreaudiod_uid() -> Option<u32> {
    let name = c"_coreaudiod";
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let r = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            &mut pw,
            buf.as_mut_ptr(),
            buf.len(),
            &mut found,
        )
    };
    (r == 0 && !found.is_null()).then_some(pw.pw_uid)
}

/// Opens the named memory read-write without creating it, checks its
/// owner and size and maps it shared. No error carries the name.
fn map(name: &str, owners: &[u32]) -> Result<*mut u8, AttachError> {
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
        if !owner_allowed(st.st_uid, owners) {
            libc::close(fd);
            return Err(AttachError::Os(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the memory does not belong to the card's user",
            )));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_allowed_owners_memory_is_mapped() {
        assert!(owner_allowed(202, &[202]));
        assert!(!owner_allowed(501, &[202]));
        assert!(!owner_allowed(0, &[202]));
        assert!(owner_allowed(501, &[202, 501]));
        assert!(!owner_allowed(502, &[202, 501]));
        assert!(!owner_allowed(202, &[]));
    }

    #[test]
    fn an_answer_meant_for_another_request_says_so_plainly() {
        let e = AttachError::from(AccessError::AnswerNotForUs);
        assert!(matches!(e, AttachError::AnswerNotForUs));
        let text = e.to_string();
        assert!(text.contains("meant for another request"), "{text}");
        assert!(text.contains("caching"), "{text}");
        assert!(matches!(
            AttachError::from(AccessError::NoRandom(libc::EIO)),
            AttachError::Os(_)
        ));
    }

    #[test]
    fn the_card_daemons_user_is_found() {
        // Every Mac has _coreaudiod; its uid is not hard-coded here.
        let uid = coreaudiod_uid().expect("_coreaudiod");
        assert!(uid > 0);
    }
}
