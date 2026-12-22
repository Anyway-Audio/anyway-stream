// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Who is asking, who is at the screen, and new names for the card's
//! memory. Not for the audio thread: everything here makes system calls.
//!
//! The caller's identity is only ever the process id the HAL hands the
//! plug-in with the request (`inClientProcessID`); nothing a client sends
//! in a qualifier or in the data counts. Any lookup that fails denies.
use anyway_card_layout::{AccessName, ACCESS_RANDOM_BYTES};
use std::ffi::c_void;

/// A fresh name from `prefix` and `ACCESS_RANDOM_BYTES` bytes of
/// `arc4random_buf` (the kernel's random source; the plug-in already used
/// it in Core Audio's helper for its instance number).
pub fn new_name(prefix: &str) -> AccessName {
    let mut random = [0u8; ACCESS_RANDOM_BYTES];
    unsafe { libc::arc4random_buf(random.as_mut_ptr() as *mut c_void, random.len()) };
    AccessName::with_prefix(prefix, random)
}

/// Why the name was not given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The HAL itself asked (pid 0) or gave no process.
    NoClient,
    /// The asking process's uid could not be found.
    UnknownClient,
    /// Nobody, or the login window, is at the screen, or it is not known who.
    NoConsoleUser,
    /// The asking process is not the console user's.
    OtherUser,
    /// The card has no shared memory (private memory only).
    NotShared,
}

impl Refusal {
    pub fn text(self) -> &'static str {
        match self {
            Refusal::NoClient => "no client process",
            Refusal::UnknownClient => "the client's user is not known",
            Refusal::NoConsoleUser => "no user at the screen",
            Refusal::OtherUser => "the client is not the user at the screen",
            Refusal::NotShared => "the card has no shared memory",
        }
    }
}

/// The gate, with its reason: `Ok` only for a real client whose uid is the
/// console user's (`may_access`).
pub fn decide(pid: i32, client_uid: Option<u32>, console_uid: Option<u32>) -> Result<u32, Refusal> {
    if pid <= 0 {
        return Err(Refusal::NoClient);
    }
    let Some(client) = client_uid else {
        return Err(Refusal::UnknownClient);
    };
    match console_uid {
        None | Some(0) => Err(Refusal::NoConsoleUser),
        console if anyway_card_layout::may_access(Some(client), console) => Ok(client),
        _ => Err(Refusal::OtherUser),
    }
}

/// Offsets in `struct kinfo_proc` (<sys/sysctl.h>), the same on arm64 and
/// x86_64: checked with the SDK's headers, and by a test against this
/// process.
const KINFO_PROC_SIZE: usize = 648;
const KP_PROC_P_PID: usize = 40;
const KP_EPROC_E_UCRED_CR_UID: usize = 420;

/// The effective uid of process `pid`, from `sysctl` (kern.proc.pid),
/// which Core Audio's sandbox allows (`sysctl-read`). None when the lookup
/// fails or answers for another process: the caller then denies.
pub fn uid_of_pid(pid: i32) -> Option<u32> {
    if pid <= 0 {
        return None;
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut buf = [0u8; KINFO_PROC_SIZE];
    let mut len = buf.len();
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || len != KINFO_PROC_SIZE {
        return None;
    }
    let word = |at: usize| u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap());
    (word(KP_PROC_P_PID) as i32 == pid).then(|| word(KP_EPROC_E_UCRED_CR_UID))
}

/// The uid of the user at the Mac's screen; None when it cannot be found.
/// The login window reads as uid 0, which the gate refuses.
pub fn console_uid() -> Option<u32> {
    #[cfg(feature = "test-hooks")]
    if let Some(uid) = *TEST_CONSOLE.lock().unwrap_or_else(|e| e.into_inner()) {
        return uid;
    }
    system_console_uid()
}

/// SCDynamicStoreCopyConsoleUser (configd, which Core Audio's sandbox lets
/// it reach), else the owner of /dev/console.
pub fn system_console_uid() -> Option<u32> {
    configd_console_uid().or_else(dev_console_uid)
}

type Cf = *const c_void;
#[link(name = "SystemConfiguration", kind = "framework")]
extern "C" {
    fn SCDynamicStoreCopyConsoleUser(store: Cf, uid: *mut libc::uid_t, gid: *mut libc::gid_t)
        -> Cf;
}

fn configd_console_uid() -> Option<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let user = unsafe { SCDynamicStoreCopyConsoleUser(std::ptr::null(), &mut uid, &mut gid) };
    if user.is_null() {
        return None;
    }
    unsafe { crate::abi::CFRelease(user) };
    Some(uid)
}

fn dev_console_uid() -> Option<u32> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::stat(c"/dev/console".as_ptr(), &mut st) };
    (r == 0).then_some(st.st_uid)
}

#[cfg(feature = "test-hooks")]
static TEST_CONSOLE: std::sync::Mutex<Option<Option<u32>>> = std::sync::Mutex::new(None);

/// Some(x): the console uid reads as x; None: the system's answer.
#[cfg(feature = "test-hooks")]
pub fn set_test_console(uid: Option<Option<u32>>) {
    *TEST_CONSOLE.lock().unwrap_or_else(|e| e.into_inner()) = uid;
}

/// One line to the system log (and, in test builds, to a list a test
/// reads). Never give it the memory's name.
pub fn log(line: &str) {
    #[cfg(feature = "test-hooks")]
    TEST_LOG
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(line.to_string());
    if let Ok(c) = std::ffi::CString::new(format!("Anyway Card: {line}")) {
        unsafe { libc::syslog(libc::LOG_NOTICE, c"%s".as_ptr(), c.as_ptr()) };
    }
}

#[cfg(feature = "test-hooks")]
static TEST_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(feature = "test-hooks")]
pub fn test_log() -> Vec<String> {
    TEST_LOG.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_card_layout::ACCESS_PREFIX;

    #[test]
    fn the_uid_of_this_process_is_found() {
        let me = std::process::id() as i32;
        assert_eq!(uid_of_pid(me), Some(unsafe { libc::geteuid() }));
        // The parent too (whoever started the tests).
        let parent = unsafe { libc::getppid() };
        assert!(uid_of_pid(parent).is_some());
    }

    #[test]
    fn no_process_has_no_uid() {
        for pid in [0, -1, i32::MIN, i32::MAX] {
            assert_eq!(uid_of_pid(pid), None, "{pid}");
        }
    }

    #[test]
    fn the_gate_gives_reasons() {
        assert_eq!(decide(10, Some(501), Some(501)), Ok(501));
        assert_eq!(decide(0, Some(501), Some(501)), Err(Refusal::NoClient));
        assert_eq!(decide(-3, Some(501), Some(501)), Err(Refusal::NoClient));
        assert_eq!(decide(10, None, Some(501)), Err(Refusal::UnknownClient));
        assert_eq!(decide(10, Some(501), None), Err(Refusal::NoConsoleUser));
        assert_eq!(decide(10, Some(0), Some(0)), Err(Refusal::NoConsoleUser));
        assert_eq!(decide(10, Some(502), Some(501)), Err(Refusal::OtherUser));
        assert_eq!(decide(10, Some(0), Some(501)), Err(Refusal::OtherUser));
    }

    #[test]
    fn new_names_are_well_formed_and_never_repeat() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..100_000 {
            let n = new_name(ACCESS_PREFIX);
            assert!(AccessName::parse(n.as_str()).is_some());
            assert!(seen.insert(n.as_str().to_string()));
        }
    }

    #[test]
    fn new_names_spread_over_the_whole_alphabet() {
        // 16 positions x 64 characters, each seen near 1/64 of the time.
        let mut counts = [[0u32; 128]; 16];
        let n = 64_000;
        for _ in 0..n {
            let name = new_name(ACCESS_PREFIX);
            for (i, c) in name.as_str()[ACCESS_PREFIX.len()..].bytes().enumerate() {
                counts[i][c as usize] += 1;
            }
        }
        for (i, pos) in counts.iter().enumerate() {
            let used: Vec<u32> = pos.iter().copied().filter(|&c| c > 0).collect();
            assert_eq!(used.len(), 64, "position {i}");
            for c in used {
                // Expected 1,000; far outside chance below 800 or above 1,200.
                assert!((800..=1_200).contains(&c), "position {i}: {c}");
            }
        }
    }

    #[test]
    fn the_console_user_is_found_here() {
        // On a Mac with someone signed in at the screen; both ways agree.
        let (a, b) = (configd_console_uid(), dev_console_uid());
        assert!(b.is_some());
        if let (Some(a), Some(b)) = (a, b) {
            assert_eq!(a, b);
        }
    }
}
