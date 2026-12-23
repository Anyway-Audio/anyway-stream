// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Anyway Card: the Core Audio plug-in (an AudioServerPlugIn driver).
//! One device (object 2) with one input stream (3) and one output stream (4),
//! owned by the plug-in object (1).
#![allow(clippy::missing_safety_doc, clippy::too_many_arguments)]

pub mod abi;
mod access;
pub mod io;
pub mod props;
pub mod shm;
pub mod state;
mod ticker;

use abi::*;
use anyway_card_layout::NONCE_BYTES;
use props::{Val, DEVICE, PLUGIN, SEL_ACCESS, SEL_NAMES, STREAM_OUT};
use std::ffi::c_void;

const NO_ERROR: OSStatus = 0;
const UNKNOWN_PROPERTY: OSStatus = fcc(b"who?") as i32;
const BAD_OBJECT: OSStatus = fcc(b"!obj") as i32;
const BAD_SIZE: OSStatus = fcc(b"!siz") as i32;
const UNSUPPORTED: OSStatus = fcc(b"unop") as i32;
const ILLEGAL_OPERATION: OSStatus = fcc(b"nope") as i32;
/// kAudioDevicePermissionsError: the program may not change the card.
const NO_PERMISSION: OSStatus = fcc(b"!hog") as i32;
const E_POINTER: i32 = 0x8000_0003u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_0004u32 as i32;

static IFACE: Interface = Interface {
    reserved: std::ptr::null_mut(),
    query,
    addref,
    release,
    initialize,
    create_device,
    destroy_device,
    add_client,
    remove_client,
    perform_change,
    abort_change,
    has_property,
    is_settable,
    get_size,
    get_data,
    set_data,
    start_io,
    stop_io,
    get_zero,
    will_do,
    begin_io,
    do_io,
    end_io,
};

/// What Core Audio holds: a pointer to a pointer to the interface.
/// `repr(transparent)`, so that it has the pointer's layout and the
/// driver reference may be read as a `*const *const Interface`.
#[repr(transparent)]
struct DriverRef(#[allow(dead_code)] *const Interface); // read by Core Audio, through the pointer
unsafe impl Sync for DriverRef {}
static DRIVER: DriverRef = DriverRef(&IFACE);

fn driver_ref() -> *mut c_void {
    &DRIVER as *const DriverRef as *mut c_void
}

/// The factory named in Info.plist.
#[no_mangle]
pub unsafe extern "C" fn AnywayCard_Create(
    _alloc: *const c_void,
    type_uuid: *const c_void,
) -> *mut c_void {
    if type_uuid.is_null() || CFUUIDGetUUIDBytes(type_uuid) != TYPE_UUID {
        return std::ptr::null_mut();
    }
    driver_ref()
}

/// What the next Initialize's memory names start with.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_region_prefix_for_tests(prefix: &str) {
    state::set_region_name(prefix);
}

/// The fixed name of earlier plug-ins, as a test stands it in.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_legacy_name_for_tests(name: &str) {
    state::set_legacy_name(name);
}

/// The console user's uid as the plug-in sees it: Some(x) in place of the
/// system's answer, None for the system's.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_console_uid_for_tests(uid: Option<Option<u32>>) {
    access::set_test_console(uid);
}

/// Looks for a console change now, as the ticker does at each wake.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn check_console_for_tests() {
    state::check_console_now();
}

/// As configd's notification that the console user changed.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn console_notified_for_tests() {
    state::console_notified();
}

/// The next `n` attempts to share the card's memory fail. Not changed by
/// a reset, so it can be set for the next Initialize.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn fail_shares_for_tests(n: u32) {
    state::fail_shares(n);
}

/// The wait before the next attempt to share the memory again, while it
/// is private; None when shared.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn share_retry_for_tests() -> Option<std::time::Duration> {
    state::share_retry()
}

/// Makes the next attempt to share the memory again now.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn retry_share_now_for_tests() {
    state::retry_share_now();
}

/// Old memory kept mapped after a rotation, still in use then.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn retired_for_tests() -> usize {
    state::retired()
}

/// Holds the region as an unfinished IO call would, until dropped.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn hold_region_for_tests() -> Option<state::RegionRef> {
    state::region()
}

/// The lines the plug-in logged since the process began.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn log_lines_for_tests() -> Vec<String> {
    access::test_log()
}

/// Takes the clock as a GetZeroTimeStamp in progress would, so calls
/// that only try for it lose the race, until the claim is dropped.
#[doc(hidden)]
pub fn hold_clock_for_tests() -> io::Claim {
    io::Claim::wait()
}

// The hooks below exist only with the `test-hooks` feature, which the
// plug-in's own tests turn on (a dev-dependency on this package) and
// build.sh does not: the bundle carries none of them.

/// Makes the card's clock read `ticks` as the host time, in place of the
/// host clock (None: the host clock again). Not changed by a reset.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_host_clock_for_tests(ticks: Option<u64>) {
    io::set_test_now(ticks);
}

/// How often the clock's ticker wakes (None: its usual quarter period).
/// Not changed by a reset.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_ticker_wake_for_tests(wake: Option<std::time::Duration>) {
    ticker::set_test_wake(wake);
}

/// How many ticker threads are running.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn ticker_threads_for_tests() -> u32 {
    ticker::running()
}

/// (wakes, steps): how many times the ticker reached its step, and how
/// many times it took the claim and moved the clock, since the process began.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn ticker_counts_for_tests() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        io::TICKER_WAKES.load(Relaxed),
        io::TICKER_STEPS.load(Relaxed),
    )
}

/// How many callers are waiting for the clock's claim now.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn clock_waiters_for_tests() -> u64 {
    io::CLAIM_WAITERS.load(std::sync::atomic::Ordering::Relaxed)
}

/// No ticker thread can start (at Initialize, or started again), as if
/// refused, until `allow_ticker_spawn_for_tests`. Not changed by a reset.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn refuse_ticker_spawn_for_tests() {
    ticker::refuse_next_spawn();
}

/// Each console lookup moves the fake host clock (`set_host_clock_for_tests`)
/// on by `delay`, as a configd that takes that long to answer (None: no
/// delay). Cleared by a reset.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_console_lookup_delay_for_tests(delay: Option<std::time::Duration>) {
    let ticks = delay.map_or(0, |d| {
        (d.as_secs_f64() * abi::host_ticks_per_second()) as u64
    });
    access::set_test_lookup_delay(ticks);
}

/// Each console lookup blocks for `block` of real time, as a configd that
/// does not answer (None: no block). Cleared by a reset.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_console_lookup_block_for_tests(block: Option<std::time::Duration>) {
    access::set_test_lookup_block(block.map_or(0, |d| d.as_nanos() as u64));
}

/// The strict timer is dead (never armed) while `dead`; the ticker's own
/// wait then wakes it. Not changed by a reset.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_dead_timer_for_tests(dead: bool) {
    ticker::set_dead_timer(dead);
}

/// The ticker thread runs but neither steps the clock nor looks while
/// `stalled`. Not changed by a reset.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn stall_ticker_for_tests(stalled: bool) {
    ticker::set_stalled(stalled);
}

/// Ticker threads can start again.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn allow_ticker_spawn_for_tests() {
    ticker::allow_spawn();
}

/// The running ticker panics at its next wake.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn panic_ticker_for_tests() {
    ticker::panic_at_next_wake();
}

/// As if the plug-in's process ended: its state goes, its shared memory
/// and the object holding the old fixed name stay as they were. The next
/// Initialize is a new start.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn forget_state_for_tests() {
    state::forget();
}

/// Forget everything, so the next Initialize starts fresh.
#[doc(hidden)]
pub fn reset_for_tests() {
    state::reset();
}

unsafe extern "C" fn query(_d: Drv, iid: UuidBytes, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    if iid == DRIVER_IID || iid == IUNKNOWN_IID {
        *out = driver_ref();
        NO_ERROR
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}
unsafe extern "C" fn addref(_d: Drv) -> u32 {
    1
}
unsafe extern "C" fn release(_d: Drv) -> u32 {
    1
}

unsafe extern "C" fn initialize(_d: Drv, host: Host) -> OSStatus {
    state::initialize(host);
    NO_ERROR
}
unsafe extern "C" fn create_device(
    _d: Drv,
    _a: *const c_void,
    _b: *const c_void,
    _o: *mut u32,
) -> OSStatus {
    UNSUPPORTED
}
unsafe extern "C" fn destroy_device(_d: Drv, _o: u32) -> OSStatus {
    UNSUPPORTED
}
unsafe extern "C" fn add_client(_d: Drv, _o: u32, _c: *const c_void) -> OSStatus {
    NO_ERROR
}
unsafe extern "C" fn remove_client(_d: Drv, _o: u32, _c: *const c_void) -> OSStatus {
    NO_ERROR
}
/// Core Audio's go-ahead for a change `request_channels` asked for; IO is stopped.
unsafe extern "C" fn perform_change(_d: Drv, dev: u32, action: u64, _i: *mut c_void) -> OSStatus {
    if dev != DEVICE {
        return BAD_OBJECT;
    }
    if action == state::CHANGE_CHANNELS {
        state::perform_channel_change();
    }
    NO_ERROR
}
unsafe extern "C" fn abort_change(_d: Drv, dev: u32, action: u64, _i: *mut c_void) -> OSStatus {
    if dev != DEVICE {
        return BAD_OBJECT;
    }
    if action == state::CHANGE_CHANNELS {
        state::abort_channel_change();
    }
    NO_ERROR
}

// ---- properties (never on the audio thread) ------------------------------

fn known(obj: u32) -> bool {
    (PLUGIN..=STREAM_OUT).contains(&obj)
}

/// The UID a 'uidd' question carries as its qualifier: None unless it is a
/// CFString, like every other value from outside.
unsafe fn uid_qualifier(a: &Addr, qsize: u32, qual: *const c_void) -> Option<String> {
    (a.sel == fcc(b"uidd") && qsize as usize == size_of::<*const c_void>() && !qual.is_null())
        .then(|| text_of(*(qual as *const *const c_void)))
        .flatten()
}

/// The nonce a pdAc request carries as its qualifier: a CFData of exactly
/// NONCE_BYTES. None for anything else.
unsafe fn nonce_qualifier(qsize: u32, qual: *const c_void) -> Option<[u8; NONCE_BYTES]> {
    if qsize as usize != size_of::<*const c_void>() || qual.is_null() {
        return None;
    }
    data_of(*(qual as *const *const c_void), NONCE_BYTES)?
        .try_into()
        .ok()
}

unsafe extern "C" fn has_property(_d: Drv, obj: u32, _pid: i32, a: *const Addr) -> Bool {
    if a.is_null() {
        return 0;
    }
    props::value(obj, &*a, None, &state::snapshot(&*a)).is_some() as Bool
}
unsafe extern "C" fn is_settable(
    _d: Drv,
    obj: u32,
    _pid: i32,
    a: *const Addr,
    out: *mut Bool,
) -> OSStatus {
    if !known(obj) {
        return BAD_OBJECT;
    }
    if a.is_null() || out.is_null() || props::value(obj, &*a, None, &state::snapshot(&*a)).is_none()
    {
        return UNKNOWN_PROPERTY;
    }
    *out = props::settable(obj, &*a) as Bool;
    NO_ERROR
}
unsafe extern "C" fn get_size(
    _d: Drv,
    obj: u32,
    _pid: i32,
    a: *const Addr,
    qsize: u32,
    qual: *const c_void,
    out: *mut u32,
) -> OSStatus {
    if !known(obj) {
        return BAD_OBJECT;
    }
    if a.is_null() || out.is_null() {
        return UNKNOWN_PROPERTY;
    }
    let q = uid_qualifier(&*a, qsize, qual);
    match props::value(obj, &*a, q.as_deref(), &state::snapshot(&*a)) {
        Some(Val::Bytes(b)) => *out = b.len() as u32,
        Some(Val::Text(_)) => *out = size_of::<*const c_void>() as u32,
        None => return UNKNOWN_PROPERTY,
    }
    NO_ERROR
}
unsafe extern "C" fn get_data(
    _d: Drv,
    obj: u32,
    pid: i32,
    a: *const Addr,
    qsize: u32,
    qual: *const c_void,
    in_size: u32,
    out_size: *mut u32,
    out: *mut c_void,
) -> OSStatus {
    if !known(obj) {
        return BAD_OBJECT;
    }
    if a.is_null() || out_size.is_null() {
        return UNKNOWN_PROPERTY;
    }
    if obj == DEVICE && (*a).sel == SEL_ACCESS {
        if (in_size as usize) < size_of::<*const c_void>() {
            return BAD_SIZE;
        }
        if out.is_null() {
            return UNKNOWN_PROPERTY;
        }
        // Who asks is what the HAL says (inClientProcessID), never anything
        // in the qualifier or the data; the qualifier only pads the answer.
        let padded = state::access_padded(pid, nonce_qualifier(qsize, qual).as_ref());
        *(out as *mut *const c_void) = cfdata(&padded);
        *out_size = size_of::<*const c_void>() as u32;
        return NO_ERROR;
    }
    let q = uid_qualifier(&*a, qsize, qual);
    match props::value(obj, &*a, q.as_deref(), &state::snapshot(&*a)) {
        Some(Val::Bytes(b)) => {
            // A shorter buffer gets the first part of a list, as Core Audio
            // expects; any other value must fit whole.
            if b.len() > in_size as usize && !props::is_list(&*a) {
                return BAD_SIZE;
            }
            let n = b.len().min(in_size as usize);
            if n > 0 {
                if out.is_null() {
                    return UNKNOWN_PROPERTY;
                }
                std::ptr::copy_nonoverlapping(b.as_ptr(), out as *mut u8, n);
            }
            *out_size = n as u32;
        }
        Some(Val::Text(v)) => {
            if (in_size as usize) < size_of::<*const c_void>() {
                return BAD_SIZE;
            }
            if out.is_null() {
                return UNKNOWN_PROPERTY;
            }
            *(out as *mut *const c_void) = cfstr(&v);
            *out_size = size_of::<*const c_void>() as u32;
        }
        None => return UNKNOWN_PROPERTY,
    }
    NO_ERROR
}
unsafe extern "C" fn set_data(
    _d: Drv,
    obj: u32,
    pid: i32,
    a: *const Addr,
    _qsize: u32,
    _qual: *const c_void,
    in_size: u32,
    data: *const c_void,
) -> OSStatus {
    if !known(obj) {
        return BAD_OBJECT;
    }
    if a.is_null() || props::value(obj, &*a, None, &state::snapshot(&*a)).is_none() {
        return UNKNOWN_PROPERTY;
    }
    if props::settable(obj, &*a) {
        // Only the console user's programs change the card, as only they
        // are given its memory; who asks is the HAL's pid.
        if !state::may_set(pid) {
            return NO_PERMISSION;
        }
        // The channel counts as a CFString "in,out", or the channel names.
        if (in_size as usize) < size_of::<*const c_void>() || data.is_null() {
            return BAD_SIZE;
        }
        let text = text_of(*(data as *const *const c_void));
        let request = if (*a).sel == SEL_NAMES {
            state::request_names
        } else {
            state::request_channels
        };
        return match text.as_deref().map(request) {
            Some(Ok(())) => NO_ERROR,
            _ => ILLEGAL_OPERATION,
        };
    }
    // As the trial did: setting a fixed property to anything is quietly accepted.
    NO_ERROR
}

// ---- IO ------------------------------------------------------------------

unsafe extern "C" fn start_io(_d: Drv, dev: u32, _client: u32) -> OSStatus {
    if dev != DEVICE {
        return BAD_OBJECT;
    }
    state::io_started();
    NO_ERROR
}
unsafe extern "C" fn stop_io(_d: Drv, dev: u32, _client: u32) -> OSStatus {
    if dev != DEVICE {
        return BAD_OBJECT;
    }
    state::io_stopped();
    NO_ERROR
}

// The four audio-thread entries: no locks, no allocation, no system calls
// other than reading the host clock (see io.rs).
unsafe extern "C" fn get_zero(
    _d: Drv,
    _dev: u32,
    _client: u32,
    sample: *mut f64,
    host: *mut u64,
    seed: *mut u64,
) -> OSStatus {
    let (s, h, g) = match io::zero_timestamp() {
        Some((frame, host, g)) => (frame as f64, host, g),
        None => (0.0, 0, 1),
    };
    if !sample.is_null() {
        *sample = s;
    }
    if !host.is_null() {
        *host = h;
    }
    if !seed.is_null() {
        *seed = g;
    }
    NO_ERROR
}
unsafe extern "C" fn will_do(
    _d: Drv,
    _dev: u32,
    _client: u32,
    op: u32,
    will: *mut Bool,
    in_place: *mut Bool,
) -> OSStatus {
    if !will.is_null() {
        *will = (op == OP_READ_INPUT || op == OP_WRITE_MIX) as Bool;
    }
    if !in_place.is_null() {
        *in_place = 1;
    }
    NO_ERROR
}
unsafe extern "C" fn begin_io(
    _d: Drv,
    _dev: u32,
    _c: u32,
    _op: u32,
    _n: u32,
    _i: *const CycleInfo,
) -> OSStatus {
    NO_ERROR
}
unsafe extern "C" fn do_io(
    _d: Drv,
    _dev: u32,
    stream: u32,
    _client: u32,
    op: u32,
    frames: u32,
    cycle: *const CycleInfo,
    main: *mut c_void,
    _secondary: *mut c_void,
) -> OSStatus {
    io::do_io(stream, op, frames, cycle, main);
    NO_ERROR
}
unsafe extern "C" fn end_io(
    _d: Drv,
    _dev: u32,
    _c: u32,
    _op: u32,
    _n: u32,
    _i: *const CycleInfo,
) -> OSStatus {
    NO_ERROR
}
