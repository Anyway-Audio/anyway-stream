// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The card's state. Counts, the host and the region live in atomics, so
//! the audio thread can read them; the status text, the region's name and
//! its backing memory sit behind mutexes that only non-audio calls take.
use crate::abi::{
    cfstr, fcc, host_ticks_per_second, text_of, Addr, CFRelease, Host, HostInterface,
};
use crate::access::{self, Refusal};
use crate::props::{Names, Snapshot, DEVICE, SEL_NAMES};
use crate::{io, shm, ticker};
use anyway_card_layout::names::{parse_edit, NamesEdit};
use anyway_card_layout::{
    valid_channels, wrap_name, ConsoleGuard, Region, ACCESS_PREFIX, NONCE_BYTES, REGION_BYTES,
};
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Inputs and outputs until the user sets others.
pub const DEFAULT_CHANNELS: u32 = 2;
/// The configuration change that applies the pending channel counts.
pub const CHANGE_CHANNELS: u64 = 1;
/// The host storage key for the counts, as "in,out".
const STORAGE_KEY: &str = "channels";
/// The host storage key for the channel names, as the pdNm text.
const NAMES_KEY: &str = "names";

static INPUTS: AtomicU32 = AtomicU32::new(DEFAULT_CHANNELS);
static OUTPUTS: AtomicU32 = AtomicU32::new(DEFAULT_CHANNELS);
static IO_CLIENTS: AtomicU32 = AtomicU32::new(0);
static HOST: AtomicPtr<HostInterface> = AtomicPtr::new(std::ptr::null_mut());
static STATUS: Mutex<String> = Mutex::new(String::new());
/// The initialised region the card uses now, or null before Initialize.
/// The audio path loads it once per call, through `region`; a rotation
/// swaps it (see `rotate`).
static REGION: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
/// Calls holding a `RegionRef` now. A rotation waits for this to reach 0
/// after the swap before it lets the old memory go.
static IN_USE: AtomicU32 = AtomicU32::new(0);
/// Longest a rotation (on the ticker) waits for calls on the old memory to
/// finish; past it the old memory is kept, revoked and unnamed, in
/// `Access::retired`, and let go at a later wake.
const ROTATE_DRAIN: Duration = Duration::from_millis(100);
/// Longest the reset waits for calls to finish (tests).
const RESET_DRAIN: Duration = Duration::from_secs(1);
/// Set by configd's notification, or a request that saw the console
/// change: the ticker looks at the console at its next wake.
static CONSOLE_CHANGED: AtomicBool = AtomicBool::new(false);
/// The channel names. Only property calls and Initialize take this lock,
/// never the audio path.
static NAMES: Mutex<Names> = Mutex::new(Names::new());
/// Held from before the names change until they are in host storage.
static NAMES_STORE: Mutex<()> = Mutex::new(());
/// What holds the region's memory, and who was given its name. Taken by
/// Initialize, the reset, a channel change, the access property and the
/// ticker's console check; never by the audio path.
static ACCESS: Mutex<Access> = Mutex::new(Access {
    backing: None,
    retired: Vec::new(),
    guard: ConsoleGuard::new(),
    share_retry: None,
});
/// At most one refusal line a second in all. Its own lock, so a refusal
/// (of the settings, or of a request with no nonce) never waits for ACCESS.
static REFUSAL_LOG: Mutex<access::LogLimit> = Mutex::new(access::LogLimit::new());
/// What the memory names start with; empty means `ACCESS_PREFIX`. Only
/// tests set another.
static REGION_PREFIX: Mutex<String> = Mutex::new(String::new());
/// A test's stand-in for the fixed name of earlier plug-ins.
#[cfg(feature = "test-hooks")]
static TEST_LEGACY: Mutex<String> = Mutex::new(String::new());

struct Access {
    backing: Option<Backing>,
    /// Old memory still in use when a rotation let it go: revoked and
    /// unnamed, never used again, unmapped once no call holds a region.
    retired: Vec<Backing>,
    /// Who the memory's name went to, and when to look at the console
    /// (anyway_card_layout's `ConsoleGuard`).
    guard: ConsoleGuard,
    /// While the memory is private because sharing failed: when to try
    /// again, and the wait that was set.
    share_retry: Option<(Instant, Duration)>,
}

/// A test's request: this many attempts to share the memory fail.
#[cfg(feature = "test-hooks")]
static FAIL_SHARES: AtomicU32 = AtomicU32::new(0);

fn access_lock() -> MutexGuard<'static, Access> {
    ACCESS.lock().unwrap_or_else(|e| e.into_inner())
}
/// Channel requests waiting for Core Audio's go-ahead. INPUTS and OUTPUTS
/// change only when Core Audio performs the change, with IO stopped; the
/// audio path never reads this.
static PENDING: Mutex<Pending> = Mutex::new(Pending {
    counts: None,
    outstanding: 0,
});

struct Pending {
    /// The newest counts a program asked for.
    counts: Option<(u32, u32)>,
    /// Changes asked of Core Audio that it has neither performed nor aborted.
    /// Core Audio may abort an older one and still perform a newer one, so
    /// the counts are dropped only when the last of them is aborted.
    outstanding: u32,
}

enum Backing {
    Shared(shm::Made),
    Private(*mut u8),
}

impl Backing {
    fn ptr(&self) -> *mut u8 {
        match self {
            Backing::Shared(m) => m.ptr,
            Backing::Private(p) => *p,
        }
    }
}
// SAFETY: the pointer is only a handle to memory this module owns.
unsafe impl Send for Backing {}

fn private_layout() -> Layout {
    // Aligned like a mapping; Region needs 64.
    Layout::from_size_align(REGION_BYTES, 16_384).unwrap()
}

/// A number that differs from one Initialize to the next.
fn random_instance() -> u64 {
    let mut n = 0u64;
    unsafe { libc::arc4random_buf(&mut n as *mut u64 as *mut libc::c_void, 8) };
    n
}

/// Called from Initialize: remember Core Audio's host interface, take the
/// channel counts from the host's storage (2 and 2 if none are stored, or
/// they are not valid), retire what an earlier plug-in left under its
/// fixed name, make the region under a new secret name (private memory if
/// it cannot be shared), write a fresh header and start the clock. A second
/// Initialize keeps the region, the counts and the clock.
///
/// # Safety
/// `host` is null or a host interface that lives as long as the plug-in.
pub unsafe fn initialize(host: Host) {
    HOST.store(host as *mut HostInterface, Relaxed);
    let mut acc = access_lock();
    if acc.backing.is_some() {
        return;
    }
    let (inputs, outputs) = stored_channels(host).unwrap_or((DEFAULT_CHANNELS, DEFAULT_CHANNELS));
    INPUTS.store(inputs, Relaxed);
    OUTPUTS.store(outputs, Relaxed);
    *NAMES.lock().unwrap_or_else(|e| e.into_inner()) = stored_names(host).unwrap_or_default();
    // An earlier start (Core Audio restarted, or crashed) left its memory:
    // withdraw it, so an engine still mapping it sees the card changed and
    // asks again, and remove its name, so it does not stay until a restart.
    if let Some(left) = shm::recorded(&legacy_name()).filter(|n| n.starts_with(&region_prefix())) {
        shm::retire(&left);
        access::log("withdrew and removed the memory an earlier start of the plug-in left");
    }
    shm::retire_legacy(&legacy_name());
    access::watch_console();
    let (held, region, status) = make_backing(inputs, outputs);
    io::start_clock(region, host_ticks_per_second());
    REGION.store(held.ptr(), SeqCst);
    acc.share_retry = first_retry(&held);
    acc.backing = Some(held);
    acc.guard.revoke();
    publish_lease(&acc);
    drop(acc);
    if !access::notifying() {
        access::log(
            "configd's notification of a console change could not be set up; the ticker's looks alone find one",
        );
    }
    // Without the ticker the card still works, its clock moving only
    // while a program runs IO, as earlier builds did; a console change is
    // then seen at the next request for the name.
    set_status(&status);
    match ticker::start() {
        Ok(()) => set_ticker_note(""),
        Err(e) => {
            set_ticker_note(&format!("{}: no ticker thread: {e}", ticker::IO_ONLY));
            access::log(&format!(
                "could not start the ticker thread: {e}; it is tried again at the next request"
            ));
        }
    }
}

/// New memory for the region, its header written: shared under a new
/// name if it can be, else private. With the status to show. The status
/// never holds the name.
fn make_backing(inputs: u32, outputs: u32) -> (Backing, Region, String) {
    match make_shared(inputs, outputs) {
        Ok((made, region)) => (Backing::Shared(made), region, "ready".to_string()),
        Err(e) => {
            let layout = private_layout();
            let p = unsafe { alloc_zeroed(layout) };
            if p.is_null() {
                handle_alloc_error(layout);
            }
            // SAFETY: p holds REGION_BYTES, 16 KiB aligned, until let go.
            let region = unsafe { Region::init(p, inputs, outputs, random_instance()) };
            let why = format!("private memory only: cannot share the card's memory: {e}");
            access::log(&why);
            (Backing::Private(p), region, why)
        }
    }
}

/// When to try sharing again after `held` was made: None if it is shared.
fn first_retry(held: &Backing) -> Option<(Instant, Duration)> {
    matches!(held, Backing::Private(_))
        .then(|| (Instant::now() + SHARE_RETRY_FIRST, SHARE_RETRY_FIRST))
}

/// Shared memory under a new name, its header written and read back.
fn make_shared(inputs: u32, outputs: u32) -> Result<(shm::Made, Region), String> {
    #[cfg(feature = "test-hooks")]
    {
        let n = FAIL_SHARES.load(SeqCst);
        if n > 0 {
            FAIL_SHARES.store(n - 1, SeqCst);
            return Err("refused for a test".into());
        }
    }
    let made = shm::create(&region_prefix())?;
    // SAFETY: create mapped REGION_BYTES, page aligned; the counts are
    // valid (parse_channels or the defaults).
    let region = unsafe { Region::init(made.ptr, inputs, outputs, random_instance()) };
    if let Err(e) = unsafe { shm::check_header(made.ptr) } {
        shm::unlink(&made.name);
        unsafe { shm::unmap(made.ptr) };
        return Err(format!("the header did not read back: {e:?}"));
    }
    // Before the name is given to anyone: a later start finds it here.
    if let Err(why) = shm::record(&legacy_name(), made.name.as_str()) {
        access::log(&format!(
            "could not record the memory's name in the object holding the old fixed name {}: \
             {why}; {UNRECORDED}",
            legacy_name()
        ));
    }
    Ok((made, region))
}

/// What an unrecorded name means, said wherever the record cannot be
/// written (another account's object, the sandbox refusing it): a restart
/// of Core Audio leaves the engine on memory nothing withdraws.
const UNRECORDED: &str = "after a Core Audio restart, Route must be restarted, \
     and this memory stays until the Mac restarts";

fn region_prefix() -> String {
    let n = REGION_PREFIX.lock().unwrap_or_else(|e| e.into_inner());
    if n.is_empty() {
        ACCESS_PREFIX.to_string()
    } else {
        n.clone()
    }
}

pub fn set_region_name(prefix: &str) {
    let mut n = REGION_PREFIX.lock().unwrap_or_else(|e| e.into_inner());
    n.clear();
    n.push_str(prefix);
}

/// The fixed name earlier plug-ins shared memory under.
#[cfg(not(feature = "test-hooks"))]
fn legacy_name() -> String {
    anyway_card_layout::LEGACY_SHM_NAME.to_string()
}

/// In test builds, never the real one (an installed card may hold it):
/// the test's stand-in, else one of this process's own.
#[cfg(feature = "test-hooks")]
fn legacy_name() -> String {
    let n = TEST_LEGACY.lock().unwrap_or_else(|e| e.into_inner());
    if n.is_empty() {
        format!("/anyway-cardL{}", std::process::id())
    } else {
        n.clone()
    }
}

#[cfg(feature = "test-hooks")]
pub fn set_legacy_name(name: &str) {
    let mut n = TEST_LEGACY.lock().unwrap_or_else(|e| e.into_inner());
    n.clear();
    n.push_str(name);
}

/// pdAc for process `pid` (the HAL's inClientProcessID): the memory's name
/// if that process is the console user's, else "". If the console user is
/// not the one the name went to, nobody is answered: the rotation is left
/// to the ticker (woken now), and only with no ticker running is it done
/// here. A request does not rotate while the ticker runs, but it can still
/// wait for the ACCESS lock while the ticker rotates (making new memory and
/// draining the old, at most ROTATE_DRAIN). Refusals are logged at most
/// once a second in all; the name is never logged.
pub fn access_for(pid: i32) -> String {
    ticker::revive("no ticker thread was running at a request");
    let mut acc = access_lock();
    // With no ticker, nothing else tries sharing again.
    if !ticker::alive() {
        retry_share(&mut acc, Instant::now());
    }
    // The time of the look is read before configd is asked, as in
    // look_at_console: a helper held up during the call must not date an
    // old answer as new (that would stretch the lease).
    let now = now_ns();
    let console = access::console_uid();
    // A request renews without judging how old the last confirmation was:
    // tell a lapse before this look can hide it.
    log_lapse(&mut acc, now);
    let changed = matches!(acc.guard.granted(), Some(g) if console != Some(g));
    if changed && !ticker::alive() {
        let look = acc.guard.look(now, console);
        if look.changed {
            log_console("a request", look.console);
        }
        if look.rotate {
            rotate(&mut acc);
        }
    } else if acc.guard.request(now, console).changed {
        log_console("a request", console);
    }
    if changed && ticker::alive() {
        CONSOLE_CHANGED.store(true, SeqCst);
        ticker::wake_now();
    }
    let answer = if changed && acc.guard.granted().is_some() {
        Err(Refusal::Rotating)
    } else {
        match &acc.backing {
            Some(Backing::Shared(m)) => access::decide(pid, access::uid_of_pid(pid), console)
                .map(|uid| (uid, m.name.as_str().to_string())),
            _ => Err(Refusal::NotShared),
        }
    };
    let given = match answer {
        Ok((uid, name)) => {
            acc.guard.grant(uid, now);
            name
        }
        Err(why) => {
            log_refusal(pid, why);
            String::new()
        }
    };
    publish_lease(&acc);
    report_look(now, "a request");
    given
}

/// pdAc for process `pid`, padded with the request's `nonce`: the
/// memory's name XOR the nonce if `access_for` gives the name, else
/// empty. A request with no nonce (none, not a CFData, or not exactly
/// NONCE_BYTES) is refused and logged like any refusal.
pub fn access_padded(pid: i32, nonce: Option<&[u8; NONCE_BYTES]>) -> Vec<u8> {
    let Some(nonce) = nonce else {
        log_refusal(pid, Refusal::NoNonce);
        return Vec::new();
    };
    let name = access_for(pid);
    if name.is_empty() {
        return Vec::new();
    }
    wrap_name(name.as_bytes(), nonce).unwrap_or_default()
}

/// One refusal line, at most one a second in all. Never the name.
fn log_refusal(pid: i32, why: Refusal) {
    let text = format!("refused the card's memory to process {pid}: {}", why.text());
    log_limited(&text);
}

/// `text` to the log, within the one-a-second limit of all refusals.
fn log_limited(text: &str) {
    let line = REFUSAL_LOG
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .line(Instant::now(), text);
    if let Some(line) = line {
        access::log(&line);
    }
}

/// configd's notification (on its own queue): the console user changed.
/// Looks and, if the user the name went to has left the screen, rotates
/// here, whether the ticker runs or not, so the cut-off waits for neither
/// a wake nor a request. Every notification is logged with what the look
/// answered (a uid, never a name).
pub fn console_notified() {
    ticker::revive("no ticker thread was running at configd's notification");
    look_at_console(Source::Configd);
}

/// Whether process `pid` may change the card's settings (pdCh, pdNm):
/// only the console user's, as for the memory's name. A refusal is logged
/// at most once a second, with the other refusals.
pub fn may_set(pid: i32) -> bool {
    match access::decide(pid, access::uid_of_pid(pid), access::console_uid()) {
        Ok(_) => true,
        Err(why) => {
            log_limited(&format!(
                "refused a change of the card's settings to process {pid}: {}",
                why.text()
            ));
            false
        }
    }
}

/// The ticker's check at each wake: lets go of retired memory no call
/// holds any more, and, while the memory's name is out, looks at the
/// console (every wake: see anyway_card_layout's `ConsoleGuard`); if the
/// user the name went to is no longer at the screen, rotates. A look that
/// confirms that user renews the audio path's lease.
pub fn check_console() {
    look_at_console(Source::Ticker);
}

/// Who looks at the console.
#[derive(Clone, Copy)]
enum Source {
    /// A ticker wake.
    Ticker,
    /// configd's notification.
    Configd,
}

/// One look by `source`, as `check_console` and `console_notified` say.
/// Logs a lapse of the lease (once per lapse), every notification, and
/// every look whose answer changed; then publishes the lease to the
/// audio path.
fn look_at_console(source: Source) {
    let mut acc = access_lock();
    release_retired(&mut acc);
    retry_share(&mut acc, Instant::now());
    let now = now_ns();
    let asked = CONSOLE_CHANGED.swap(false, SeqCst);
    log_lapse(&mut acc, now);
    let (look, by) = match source {
        Source::Configd => (
            acc.guard.notified(now, access::console_uid),
            "configd's notification",
        ),
        Source::Ticker => (
            acc.guard.wake(now, access::console_uid),
            if asked {
                "the ticker, woken by a request"
            } else {
                "the ticker"
            },
        ),
    };
    if matches!(source, Source::Configd) || look.changed {
        log_console(by, look.console);
    }
    if look.rotate {
        rotate(&mut acc);
    }
    publish_lease(&acc);
    report_look(now, by);
}

/// Logs a lapse of the lease at `now`, once per lapse.
fn log_lapse(acc: &mut Access, now: u64) {
    if let Some(ago) = acc.guard.lapsed(now) {
        access::log(&format!(
            "the lease on the audio path ran out: the user the card's memory went to \
             was last confirmed at the screen {} ms ago; no audio moves to or from the \
             memory until a look confirms that user",
            ago / 1_000_000
        ));
    }
}

/// StartIO and StopIO calls since the counts were last taken.
static IO_STARTS: AtomicU64 = AtomicU64::new(0);
static IO_STOPS: AtomicU64 = AtomicU64::new(0);

/// A gap between looks this long (or longer) gets a line of counts.
const LATE_LOOK_NS: u64 = 500_000_000;

/// What the audio path did between looks, gathered until a line tells it.
#[derive(Default)]
struct IoReport {
    calls: u64,
    held: u64,
    starts: u64,
    stops: u64,
    /// When the gathering began, and when the last look was (host ns; 0: none yet).
    since: u64,
    last_look: u64,
    /// When the last line went out (at most one a second).
    last_line: Option<Instant>,
}

static IO_REPORT: Mutex<IoReport> = Mutex::new(IoReport {
    calls: 0,
    held: 0,
    starts: 0,
    stops: 0,
    since: 0,
    last_look: 0,
    last_line: None,
});

/// After each look (dated `now`, made by `by`): takes the audio path's
/// counts, and logs them when the lease held some calls or the look came
/// late (over 500 ms after the one before); at most one line a second, the
/// counts gathering meanwhile. Marks the look for DoIOOperation's nudge.
fn report_look(now: u64, by: &str) {
    io::looked();
    let (calls, held) = io::take_io_counts();
    let mut r = IO_REPORT.lock().unwrap_or_else(|e| e.into_inner());
    r.calls += calls;
    r.held += held;
    r.starts += IO_STARTS.swap(0, Relaxed);
    r.stops += IO_STOPS.swap(0, Relaxed);
    let gap = if r.last_look == 0 {
        0
    } else {
        now.saturating_sub(r.last_look)
    };
    r.last_look = now;
    let tell = r.held > 0 || gap >= LATE_LOOK_NS;
    let soon = r
        .last_line
        .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
    if tell && soon {
        return;
    }
    if tell {
        let n = |k: u64, one: &str, many: &str| format!("{k} {}", if k == 1 { one } else { many });
        let line = format!(
            "{by} looked {} ms after the look before; in the last {} ms the audio path \
             made {}, {} held, and IO had {} and {}",
            gap / 1_000_000,
            if r.since == 0 {
                0
            } else {
                now.saturating_sub(r.since) / 1_000_000
            },
            n(r.calls, "IO call", "IO calls"),
            r.held,
            n(r.starts, "start", "starts"),
            n(r.stops, "stop", "stops"),
        );
        r.last_line = Some(Instant::now());
        access::log(&line);
    }
    let last_line = r.last_line;
    *r = IoReport {
        since: now,
        last_look: now,
        last_line,
        ..IoReport::default()
    };
}
/// One line: what a look by `by` found at the screen. A uid, never a name.
fn log_console(by: &str, console: Option<u32>) {
    let who = match console {
        Some(0) => "uid 0 (the login window)".to_string(),
        Some(uid) => format!("uid {uid}"),
        None => "not known".to_string(),
    };
    access::log(&format!("{by}: the user at the screen is {who}"));
}

/// Hands the guard's lease to the audio path. Fails closed: with no
/// ticker running nothing but a request's or a notification's look renews
/// it, and the card is silent until one succeeds.
fn publish_lease(acc: &Access) {
    io::set_lease(acc.guard.lease_until());
}

/// What the status says about the ticker ("" when it runs): shown after
/// the status, and cleared when the ticker is started again.
static TICKER_NOTE: Mutex<String> = Mutex::new(String::new());

pub fn set_ticker_note(text: &str) {
    let mut n = TICKER_NOTE.lock().unwrap_or_else(|e| e.into_inner());
    n.clear();
    n.push_str(text);
}

/// The status as shown: the card's, the ticker's note, and why the card
/// is silent while the lease has run out.
fn shown_status() -> String {
    let mut parts = vec![STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()];
    parts.push(
        TICKER_NOTE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
    );
    if !io::lease_holds() {
        let secs = anyway_card_layout::LEASE_NS / 1_000_000_000;
        let mut why =
            format!("silent: no look has confirmed the user at the screen in the last {secs} s");
        if !ticker::alive() {
            why.push_str(", and no ticker thread runs to look");
        }
        parts.push(why);
    }
    parts.retain(|p| !p.is_empty());
    parts.join("; ")
}

/// The host time in nanoseconds (the card's clock's host time: a test's
/// fake one in test builds), for the console guard.
fn now_ns() -> u64 {
    io::host_nanos()
}

/// Tests: as a notification that the console changed, then the ticker's check.
#[cfg(feature = "test-hooks")]
pub fn check_console_now() {
    CONSOLE_CHANGED.store(true, SeqCst);
    check_console();
}

/// Tests: the next `n` attempts to share the memory fail.
#[cfg(feature = "test-hooks")]
pub fn fail_shares(n: u32) {
    FAIL_SHARES.store(n, SeqCst);
}

/// Tests: the wait set before the next attempt to share, while private.
#[cfg(feature = "test-hooks")]
pub fn share_retry() -> Option<Duration> {
    access_lock().share_retry.map(|(_, wait)| wait)
}

/// Tests: the next attempt to share, now.
#[cfg(feature = "test-hooks")]
pub fn retry_share_now() {
    let mut acc = access_lock();
    let now = Instant::now();
    if let Some((due, _)) = acc.share_retry.as_mut() {
        *due = now;
    }
    retry_share(&mut acc, now);
}

/// While the memory is private because sharing failed (at Initialize or a
/// rotation), tries again once its wait is over: shared memory under a new
/// name takes the private memory's place, as in a rotation. Each failure
/// doubles the wait, up to a minute.
fn retry_share(acc: &mut Access, now: Instant) {
    let Some((due, wait)) = acc.share_retry else {
        return;
    };
    if now < due {
        return;
    }
    match make_shared(inputs(), outputs()) {
        Ok((made, region)) => {
            acc.share_retry = None;
            swap_backing(acc, Backing::Shared(made), region);
            access::log("the card's memory is shared again");
            set_status("ready");
        }
        Err(_) => {
            let next = next_share_wait(wait);
            acc.share_retry = Some((now + next, next));
        }
    }
}

/// Old memory kept after rotations, not yet let go (tests).
#[cfg(feature = "test-hooks")]
pub fn retired() -> usize {
    access_lock().retired.len()
}

/// Unmaps retired memory once no call holds a region: every call that
/// loaded an old pointer did so before the swap and is counted in IN_USE,
/// so a zero seen after the swap means none of them is left.
fn release_retired(acc: &mut Access) {
    if !acc.retired.is_empty() && IN_USE.load(SeqCst) == 0 {
        for b in acc.retired.drain(..) {
            free(b);
        }
    }
}

fn free(b: Backing) {
    match b {
        Backing::Shared(m) => unsafe { shm::unmap(m.ptr) },
        Backing::Private(p) => unsafe { dealloc(p, private_layout()) },
    }
}

/// The memory's user left the screen: new memory under a new name, and the
/// old cut off. In order: the old header is revoked (an engine mapping it
/// sees the card changed), the audio path's pointer is swapped to the new
/// region (each IO call loads it once, so from the next call no frame goes
/// to or comes from the old memory), the old name is removed, and once no
/// call still holds the old region, it is unmapped (or kept in `retired`
/// if one still does after ROTATE_DRAIN).
fn rotate(acc: &mut Access) {
    let (inputs, outputs) = (inputs(), outputs());
    let (held, region, status) = make_backing(inputs, outputs);
    acc.share_retry = first_retry(&held);
    swap_backing(acc, held, region);
    access::log("the user at the screen changed: new memory made, the old withdrawn");
    set_status(&status);
}

/// `held` (its header written as `region`) takes the place of the
/// memory the card uses: the old revoked, the pointer swapped, the old
/// name removed, the old memory let go once drained (see `rotate`).
/// Nobody holds the new name yet.
fn swap_backing(acc: &mut Access, held: Backing, region: Region) {
    let old = acc.backing.take();
    if let Some(Backing::Shared(m)) = &old {
        // SAFETY: the plug-in made and still maps it.
        unsafe { Region::from_init(m.ptr) }.revoke();
    }
    REGION.store(held.ptr(), SeqCst);
    io::adopt_region(region);
    if let Some(Backing::Shared(m)) = &old {
        shm::unlink(&m.name);
    }
    if let Some(old) = old {
        if wait_drained(ROTATE_DRAIN) {
            free(old);
        } else {
            acc.retired.push(old);
            access::log(
                "the earlier memory was still in use at the change; it is let go at a later wake",
            );
        }
    }
    acc.backing = Some(held);
    acc.guard.revoke();
}

/// The first wait before sharing the memory again after it could not be.
const SHARE_RETRY_FIRST: Duration = Duration::from_secs(1);
/// The longest wait between attempts.
const SHARE_RETRY_MOST: Duration = Duration::from_secs(60);

/// The wait after one of `wait` that failed again: twice as long, at most
/// SHARE_RETRY_MOST.
fn next_share_wait(wait: Duration) -> Duration {
    (wait * 2).min(SHARE_RETRY_MOST)
}

/// Waits up to `limit` until no call holds a `RegionRef`; false if that
/// took too long.
fn wait_drained(limit: Duration) -> bool {
    let give_up = Instant::now() + limit;
    while IN_USE.load(SeqCst) != 0 {
        if Instant::now() >= give_up {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

/// The card's region while it is held: a rotation does not let the
/// memory go until every `RegionRef` on it is dropped. Hold it only for
/// one call.
pub struct RegionRef(Region);

impl std::ops::Deref for RegionRef {
    type Target = Region;
    fn deref(&self) -> &Region {
        &self.0
    }
}

impl Drop for RegionRef {
    fn drop(&mut self) {
        IN_USE.fetch_sub(1, Release);
    }
}

/// The card's region, or None before Initialize. The one the plug-in made,
/// kept without checking the header again: a write to the shared memory
/// cannot take it away. Atomic operations only: safe on the audio thread.
pub fn region() -> Option<RegionRef> {
    // Counted before the load, so a rotation that swapped the pointer and
    // then sees no call counted knows no call holds the old one.
    IN_USE.fetch_add(1, SeqCst);
    let p = REGION.load(SeqCst);
    if p.is_null() {
        IN_USE.fetch_sub(1, Release);
        return None;
    }
    // SAFETY: REGION is a pointer Region::init filled in, REGION_BYTES
    // that stay mapped while IN_USE counts this call.
    Some(RegionRef(unsafe { Region::from_init(p) }))
}

/// Core Audio's host interface, or null before Initialize.
pub fn host() -> Host {
    HOST.load(Relaxed)
}

pub fn inputs() -> u32 {
    INPUTS.load(Relaxed)
}

pub fn outputs() -> u32 {
    OUTPUTS.load(Relaxed)
}

/// Adds `text` to the status, after "; ".
pub fn add_status(text: &str) {
    let mut s = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    if !s.is_empty() {
        s.push_str("; ");
    }
    s.push_str(text);
}

pub fn set_status(text: &str) {
    let mut s = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    s.clear();
    s.push_str(text);
}

/// StartIO: counts the client and asks the ticker for a fresh look (a
/// signal of its semaphore). It never waits: no lock, no call to configd.
/// Nothing is extended here: a lease that has run out stays silent until
/// the ticker's look renews it, so a user who has just logged in may lose
/// the first moments of a stream (the time the ticker takes to wake and
/// look; see docs/design/card-access.md).
pub fn io_started() {
    IO_CLIENTS.fetch_add(1, Relaxed);
    IO_STARTS.fetch_add(1, Relaxed);
    ticker::signal();
}

/// True while some program has IO started on the card.
pub fn io_running() -> bool {
    IO_CLIENTS.load(Relaxed) > 0
}

pub fn io_stopped() {
    IO_STOPS.fetch_add(1, Relaxed);
    // Never below zero, whatever Core Audio sends.
    let mut n = IO_CLIENTS.load(Relaxed);
    while n > 0 {
        match IO_CLIENTS.compare_exchange_weak(n, n - 1, Relaxed, Relaxed) {
            Ok(_) => break,
            Err(now) => n = now,
        }
    }
}

/// "in,out" with both counts within 2..=256; spaces round either number allowed.
pub fn parse_channels(text: &str) -> Option<(u32, u32)> {
    let (inputs, outputs) = text.split_once(',')?;
    let count = |s: &str| s.trim().parse::<u32>().ok().filter(|&n| valid_channels(n));
    Some((count(inputs)?, count(outputs)?))
}

/// Why a channel request was turned down.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not "in,out" with both within 2..=256.
    BadValue,
    /// No host to ask, or no thread to ask it from.
    CannotAsk,
}

/// A program set the channel counts to `text`. New counts become pending
/// and Core Audio is asked, from a thread of their own, to let the card
/// change; nothing else changes until it calls `perform_channel_change`.
/// The current counts drop any pending ones (the latest request wins).
pub fn request_channels(text: &str) -> Result<(), Refused> {
    let counts = parse_channels(text).ok_or(Refused::BadValue)?;
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if counts == (inputs(), outputs()) {
        pending.counts = None;
        return Ok(());
    }
    let host = HOST.load(Relaxed) as usize;
    if host == 0 {
        return Err(Refused::CannotAsk);
    }
    // Not from inside the property call: Core Audio may perform the change
    // on the calling thread, and the property call holds its locks.
    let asked = std::thread::Builder::new()
        .name("anyway-card-config".into())
        .spawn(move || {
            let host = host as Host;
            // SAFETY: the host interface Core Audio gave at Initialize lives as long as the plug-in.
            unsafe {
                ((*host).request_device_configuration_change)(
                    host,
                    DEVICE,
                    CHANGE_CHANNELS,
                    std::ptr::null_mut(),
                )
            };
        });
    if asked.is_err() {
        return Err(Refused::CannotAsk);
    }
    pending.counts = Some(counts);
    pending.outstanding += 1;
    Ok(())
}

/// PerformDeviceConfigurationChange for the channels, called by Core Audio
/// with IO stopped: the pending counts become the card's, the region takes
/// them (its frame count and owner carry on), the zero timestamp's seed
/// changes, and the host stores the counts for the next start. Nothing
/// pending, nothing done. The region's generation and the seed change
/// together under the clock's claim, so the ticker steps the clock either
/// wholly before the change or wholly after it.
pub fn perform_channel_change() {
    let taken = {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        pending.outstanding = pending.outstanding.saturating_sub(1);
        pending.counts.take()
    };
    let Some((inputs, outputs)) = taken else {
        return;
    };
    // Held so a rotation cannot make memory at the old counts meanwhile.
    let acc = access_lock();
    INPUTS.store(inputs, Relaxed);
    OUTPUTS.store(outputs, Relaxed);
    let claim = io::Claim::wait();
    if let Some(region) = region() {
        // Valid: they came through parse_channels.
        region.reconfigure(inputs, outputs);
    }
    io::new_timeline();
    drop(claim);
    drop(acc);
    unsafe {
        store_channels(host(), inputs, outputs);
        announce_channels(host());
    }
}

/// AbortDeviceConfigurationChange: one asked-for change is off. The pending
/// counts are dropped once none is left, so an abort of an older request
/// does not lose a newer one.
pub fn abort_channel_change() {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    pending.outstanding = pending.outstanding.saturating_sub(1);
    if pending.outstanding == 0 {
        pending.counts = None;
    }
}

impl Names {
    fn apply(&mut self, edit: NamesEdit) {
        match edit {
            NamesEdit::Clear => *self = Names::new(),
            NamesEdit::Set(lines) => {
                for (input, channel, name) in lines {
                    let side = if input {
                        &mut self.inputs
                    } else {
                        &mut self.outputs
                    };
                    if name.is_empty() {
                        side.remove(&channel);
                    } else {
                        side.insert(channel, name);
                    }
                }
            }
        }
    }
}

/// The channels whose name differs between two sets: (is an input, channel).
fn changed_names(before: &Names, after: &Names) -> Vec<(bool, u32)> {
    let mut changed = Vec::new();
    for (input, a, b) in [
        (true, &before.inputs, &after.inputs),
        (false, &before.outputs, &after.outputs),
    ] {
        let channels: std::collections::BTreeSet<u32> = a.keys().chain(b.keys()).copied().collect();
        changed.extend(
            channels
                .into_iter()
                .filter(|n| a.get(n) != b.get(n))
                .map(|n| (input, n)),
        );
    }
    changed
}

/// A program set the channel names to `text`. They apply at once (this is
/// not a device configuration change): stored in the card, written to the
/// host's storage, and announced. A value that does not parse changes
/// nothing. The host is called after the lock is let go.
pub fn request_names(text: &str) -> Result<(), Refused> {
    let edit = parse_edit(text).ok_or(Refused::BadValue)?;
    // Taken first and held through the storage write, so two sets cannot
    // leave the older text in storage. Storage writes do not call back into
    // the plug-in.
    let store = NAMES_STORE.lock().unwrap_or_else(|e| e.into_inner());
    let (changed, stored) = {
        let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
        let before = names.clone();
        names.apply(edit);
        (changed_names(&before, &names), names.text())
    };
    if changed.is_empty() {
        return Ok(());
    }
    // SAFETY: the host is null or the interface Core Audio gave at Initialize.
    unsafe { store_names(host(), &stored) };
    drop(store);
    unsafe { announce_names(host(), &changed) };
    Ok(())
}

/// Tells programs listening that the names of `changed` channels (those
/// the device has) and the pdNm text changed.
unsafe fn announce_names(host: Host, changed: &[(bool, u32)]) {
    if host.is_null() {
        return;
    }
    let (ins, outs) = (inputs(), outputs());
    let mut addresses: Vec<Addr> = changed
        .iter()
        .filter(|&&(input, n)| n <= if input { ins } else { outs })
        .map(|(input, n)| Addr {
            sel: fcc(b"lchn"),
            scope: fcc(if *input { b"inpt" } else { b"outp" }),
            elem: *n,
        })
        .collect();
    addresses.push(Addr {
        sel: SEL_NAMES,
        scope: fcc(b"glob"),
        elem: 0,
    });
    ((*host).properties_changed)(host, DEVICE, addresses.len() as u32, addresses.as_ptr());
}

/// Tells programs listening on the device's channel counts that they changed.
unsafe fn announce_channels(host: Host) {
    if host.is_null() {
        return;
    }
    let address = Addr {
        sel: fcc(b"pdCh"),
        scope: fcc(b"glob"),
        elem: 0,
    };
    ((*host).properties_changed)(host, DEVICE, 1, &address);
}

/// The counts in the host's storage, if it holds valid ones. Storage is
/// untrusted: anything but a CFString of valid counts reads as nothing.
unsafe fn stored_channels(host: Host) -> Option<(u32, u32)> {
    parse_channels(&stored_text(host, STORAGE_KEY)?)
}

/// The names in the host's storage, if it holds a valid list. Same trust as the counts.
unsafe fn stored_names(host: Host) -> Option<Names> {
    let mut names = Names::new();
    match parse_edit(&stored_text(host, NAMES_KEY)?)? {
        // "clear" is a command, not something that is stored.
        NamesEdit::Clear => return None,
        set => names.apply(set),
    }
    Some(names)
}

/// The text the host's storage holds under `key`, if it is a CFString.
unsafe fn stored_text(host: Host, key: &str) -> Option<String> {
    if host.is_null() {
        return None;
    }
    let key = cfstr(key);
    if key.is_null() {
        return None;
    }
    let mut data: *const std::ffi::c_void = std::ptr::null();
    let status = ((*host).copy_from_storage)(host, key, &mut data);
    CFRelease(key);
    if data.is_null() {
        return None;
    }
    let text = text_of(data);
    CFRelease(data);
    if status != 0 {
        return None;
    }
    text
}

/// Writes the names text to the host's storage.
unsafe fn store_names(host: Host, text: &str) {
    write_text(host, NAMES_KEY, text);
}

/// Writes the counts to the host's storage as "in,out".
unsafe fn store_channels(host: Host, inputs: u32, outputs: u32) {
    write_text(host, STORAGE_KEY, &format!("{inputs},{outputs}"));
}

unsafe fn write_text(host: Host, key: &str, text: &str) {
    if host.is_null() {
        return;
    }
    let key = cfstr(key);
    let value = cfstr(text);
    if !key.is_null() && !value.is_null() {
        ((*host).write_to_storage)(host, key, value);
    }
    for p in [key, value] {
        if !p.is_null() {
            CFRelease(p);
        }
    }
}

/// The state as property answers see it. Takes the status lock: not for the audio thread.
/// The names are copied only for the questions that need them: pdNm and the
/// element name.
pub fn snapshot(addr: &Addr) -> Snapshot {
    let needs_names = addr.sel == SEL_NAMES || addr.sel == fcc(b"lchn");
    Snapshot {
        inputs: INPUTS.load(Relaxed),
        outputs: OUTPUTS.load(Relaxed),
        running: IO_CLIENTS.load(Relaxed) > 0,
        status: shown_status(),
        names: if needs_names {
            NAMES.lock().unwrap_or_else(|e| e.into_inner()).clone()
        } else {
            Names::new()
        },
    }
}

/// Tests: as if the plug-in's process ended (a crash, or Core Audio
/// killed): all its state goes, nothing is withdrawn, unlinked or written
/// to the shared memory, which stays as the process left it. The mapping
/// stays too (a process that ends unmaps; this test process cannot).
#[cfg(feature = "test-hooks")]
pub fn forget() {
    ticker::stop();
    access::set_test_lookup_delay(0);
    access::set_test_lookup_block(0);
    REGION.store(std::ptr::null_mut(), SeqCst);
    let _ = wait_drained(RESET_DRAIN);
    io::stop_clock();
    let mut acc = access_lock();
    std::mem::forget(acc.backing.take());
    std::mem::forget(std::mem::take(&mut acc.retired));
    acc.guard = ConsoleGuard::new();
    acc.share_retry = None;
    io::set_lease(None);
    set_ticker_note("");
    drop(acc);
    CONSOLE_CHANGED.store(false, SeqCst);
    IO_CLIENTS.store(0, Relaxed);
    set_status("");
}

/// Back to the state before the first Initialize: the ticker stopped (and
/// joined, before the region goes), the clock forgotten, the region let go,
/// the default name prefix. Only while no IO runs (tests).
pub fn reset() {
    ticker::stop();
    #[cfg(feature = "test-hooks")]
    access::set_test_lookup_delay(0);
    #[cfg(feature = "test-hooks")]
    access::set_test_lookup_block(0);
    REGION.store(std::ptr::null_mut(), SeqCst);
    let drained = wait_drained(RESET_DRAIN);
    io::stop_clock();
    let mut acc = access_lock();
    let old = acc.backing.take();
    if let Some(Backing::Shared(m)) = &old {
        shm::unlink(&m.name);
    }
    if drained {
        old.into_iter().for_each(free);
        acc.retired.drain(..).for_each(free);
    }
    acc.guard = ConsoleGuard::new();
    acc.share_retry = None;
    io::set_lease(None);
    let _ = io::take_io_counts();
    IO_STARTS.store(0, Relaxed);
    IO_STOPS.store(0, Relaxed);
    *IO_REPORT.lock().unwrap_or_else(|e| e.into_inner()) = IoReport::default();
    set_ticker_note("");
    drop(acc);
    CONSOLE_CHANGED.store(false, SeqCst);
    set_region_name("");
    #[cfg(feature = "test-hooks")]
    set_legacy_name("");
    INPUTS.store(DEFAULT_CHANNELS, Relaxed);
    OUTPUTS.store(DEFAULT_CHANNELS, Relaxed);
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Pending {
        counts: None,
        outstanding: 0,
    };
    *NAMES.lock().unwrap_or_else(|e| e.into_inner()) = Names::new();
    IO_CLIENTS.store(0, Relaxed);
    HOST.store(std::ptr::null_mut(), Relaxed);
    set_status("");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_failed_share_waits_twice_as_long_up_to_a_minute() {
        let mut w = SHARE_RETRY_FIRST;
        let mut seen = vec![w];
        for _ in 0..10 {
            w = next_share_wait(w);
            seen.push(w);
        }
        let secs: Vec<u64> = seen.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 32, 60, 60, 60, 60, 60]);
        assert_eq!(SHARE_RETRY_MOST, Duration::from_secs(60));
    }
}
