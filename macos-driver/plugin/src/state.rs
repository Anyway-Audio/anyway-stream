//! The card's state. Counts, the host and the region live in atomics, so
//! the audio thread can read them; the status text, the region's name and
//! its backing memory sit behind mutexes that only non-audio calls take.
use crate::abi::{host_ticks_per_second, Host, HostInterface};
use crate::props::Snapshot;
use crate::{io, shm};
use paradiso_card_layout::{Region, REGION_BYTES, SHM_NAME};
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering::*};
use std::sync::Mutex;

/// Inputs and outputs until the user sets others.
pub const DEFAULT_CHANNELS: u32 = 2;

static INPUTS: AtomicU32 = AtomicU32::new(DEFAULT_CHANNELS);
static OUTPUTS: AtomicU32 = AtomicU32::new(DEFAULT_CHANNELS);
static IO_CLIENTS: AtomicU32 = AtomicU32::new(0);
static HOST: AtomicPtr<HostInterface> = AtomicPtr::new(std::ptr::null_mut());
static STATUS: Mutex<String> = Mutex::new(String::new());
/// The initialised region, or null before Initialize.
static REGION: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
/// What holds the region's memory, for letting it go.
static BACKING: Mutex<Option<Backing>> = Mutex::new(None);
/// The shared memory name; empty means `SHM_NAME`.
static REGION_NAME: Mutex<String> = Mutex::new(String::new());

enum Backing {
    Shared(*mut u8),
    Private(*mut u8),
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

/// Called from Initialize: remember Core Audio's host interface, map the
/// region (private memory if it cannot be shared), write a fresh header and
/// start the clock. A second Initialize keeps the region and the clock.
pub fn initialize(host: Host) {
    HOST.store(host as *mut HostInterface, Relaxed);
    let mut backing = BACKING.lock().unwrap_or_else(|e| e.into_inner());
    if backing.is_some() {
        return;
    }
    let name = region_name();
    let (ptr, held, status) = match shm::open_or_create(&name) {
        Ok(p) => (p, Backing::Shared(p), "ready".to_string()),
        Err(e) => {
            let layout = private_layout();
            let p = unsafe { alloc_zeroed(layout) };
            if p.is_null() {
                handle_alloc_error(layout);
            }
            let why = format!("private memory only: cannot share {name}: {e}");
            (p, Backing::Private(p), why)
        }
    };
    // SAFETY: ptr holds REGION_BYTES, 16 KiB aligned, until reset.
    let region = unsafe { Region::init(ptr, INPUTS.load(Relaxed), OUTPUTS.load(Relaxed), random_instance()) };
    io::start_clock(region, host_ticks_per_second());
    *backing = Some(held);
    REGION.store(ptr, Release);
    drop(backing);
    set_status(&status);
}

fn region_name() -> String {
    let n = REGION_NAME.lock().unwrap_or_else(|e| e.into_inner());
    if n.is_empty() {
        SHM_NAME.to_string()
    } else {
        n.clone()
    }
}

pub fn set_region_name(name: &str) {
    let mut n = REGION_NAME.lock().unwrap_or_else(|e| e.into_inner());
    n.clear();
    n.push_str(name);
}

/// The card's region, or None before Initialize. Atomic loads only: safe on
/// the audio thread.
pub fn region() -> Option<Region> {
    let p = REGION.load(Acquire);
    if p.is_null() {
        return None;
    }
    // SAFETY: REGION points at REGION_BYTES that stay mapped until reset.
    unsafe { Region::open(p) }.ok()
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

pub fn set_status(text: &str) {
    let mut s = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    s.clear();
    s.push_str(text);
}

pub fn io_started() {
    IO_CLIENTS.fetch_add(1, Relaxed);
}

pub fn io_stopped() {
    // Never below zero, whatever Core Audio sends.
    let mut n = IO_CLIENTS.load(Relaxed);
    while n > 0 {
        match IO_CLIENTS.compare_exchange_weak(n, n - 1, Relaxed, Relaxed) {
            Ok(_) => break,
            Err(now) => n = now,
        }
    }
}

/// The state as property answers see it. Takes the status lock: not for the audio thread.
pub fn snapshot() -> Snapshot {
    Snapshot {
        inputs: INPUTS.load(Relaxed),
        outputs: OUTPUTS.load(Relaxed),
        running: IO_CLIENTS.load(Relaxed) > 0,
        status: STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    }
}

/// Back to the state before the first Initialize: the clock forgotten, the
/// region let go, the default name. Only while no IO runs (tests).
pub fn reset() {
    REGION.store(std::ptr::null_mut(), Release);
    io::stop_clock();
    match BACKING.lock().unwrap_or_else(|e| e.into_inner()).take() {
        Some(Backing::Shared(p)) => unsafe { shm::unmap(p) },
        Some(Backing::Private(p)) => unsafe { dealloc(p, private_layout()) },
        None => {}
    }
    set_region_name("");
    INPUTS.store(DEFAULT_CHANNELS, Relaxed);
    OUTPUTS.store(DEFAULT_CHANNELS, Relaxed);
    IO_CLIENTS.store(0, Relaxed);
    HOST.store(std::ptr::null_mut(), Relaxed);
    set_status("");
}
