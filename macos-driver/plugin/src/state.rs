//! The card's state. Counts and the host live in atomics, so the audio
//! thread can read them; the status text sits behind a mutex that only
//! property calls take.
use crate::abi::{Host, HostInterface};
use crate::props::Snapshot;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering::Relaxed};
use std::sync::Mutex;

/// Inputs and outputs until the user sets others.
pub const DEFAULT_CHANNELS: u32 = 2;

static INPUTS: AtomicU32 = AtomicU32::new(DEFAULT_CHANNELS);
static OUTPUTS: AtomicU32 = AtomicU32::new(DEFAULT_CHANNELS);
static IO_CLIENTS: AtomicU32 = AtomicU32::new(0);
static HOST: AtomicPtr<HostInterface> = AtomicPtr::new(std::ptr::null_mut());
static STATUS: Mutex<String> = Mutex::new(String::new());

/// Called from Initialize: remember Core Audio's host interface.
pub fn initialize(host: Host) {
    HOST.store(host as *mut HostInterface, Relaxed);
    set_status("ready");
}

/// Core Audio's host interface, or null before Initialize.
pub fn host() -> Host {
    HOST.load(Relaxed)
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

/// Back to the state before the first Initialize.
pub fn reset() {
    INPUTS.store(DEFAULT_CHANNELS, Relaxed);
    OUTPUTS.store(DEFAULT_CHANNELS, Relaxed);
    IO_CLIENTS.store(0, Relaxed);
    HOST.store(std::ptr::null_mut(), Relaxed);
    set_status("");
}
