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
    /// The user at the screen changed and new memory is being made.
    Rotating,
    /// The request carried no nonce to pad the answer with.
    NoNonce,
}

impl Refusal {
    pub fn text(self) -> &'static str {
        match self {
            Refusal::NoClient => "no client process",
            Refusal::UnknownClient => "the client's user is not known",
            Refusal::NoConsoleUser => "no user at the screen",
            Refusal::OtherUser => "the client is not the user at the screen",
            Refusal::NotShared => "the card has no shared memory",
            Refusal::Rotating => "the user at the screen changed; new memory is being made",
            Refusal::NoNonce => "the request carried no 32-byte nonce",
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
const KP_PROC_P_FLAG: usize = 32;
const KP_PROC_P_STAT: usize = 36;
const KP_PROC_P_PID: usize = 40;
const KP_EPROC_E_UCRED_CR_UID: usize = 420;
/// `p_flag`: the process is exiting (<sys/proc.h>).
const P_WEXIT: u32 = 0x2000;
/// `p_stat`: the process is a zombie (<sys/proc.h>).
const SZOMB: u8 = 5;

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
    uid_from_kinfo(&buf, pid)
}

/// The effective uid in a `kinfo_proc` read for `pid`: None if it is
/// another process's, or the process is exiting or a zombie (its pid may
/// soon be another's).
fn uid_from_kinfo(buf: &[u8; KINFO_PROC_SIZE], pid: i32) -> Option<u32> {
    let word = |at: usize| u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap());
    let alive = word(KP_PROC_P_FLAG) & P_WEXIT == 0 && buf[KP_PROC_P_STAT] != SZOMB;
    (word(KP_PROC_P_PID) as i32 == pid && alive).then(|| word(KP_EPROC_E_UCRED_CR_UID))
}

/// At most one refusal line a second, whoever asks; the next line says
/// how many were left out.
#[derive(Default)]
pub struct LogLimit {
    last: Option<std::time::Instant>,
    suppressed: u32,
}

const LOG_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

impl LogLimit {
    pub const fn new() -> LogLimit {
        LogLimit {
            last: None,
            suppressed: 0,
        }
    }

    /// The line to log now, or None to leave it out.
    pub fn line(&mut self, now: std::time::Instant, text: &str) -> Option<String> {
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < LOG_EVERY)
        {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        self.last = Some(now);
        let n = std::mem::take(&mut self.suppressed);
        Some(if n == 0 {
            text.to_string()
        } else {
            format!("{text} (and {n} more refused since the last line)")
        })
    }
}

/// The uid of the user at the Mac's screen; None when it cannot be found
/// (a failed lookup: no news). The login window, and configd answering
/// that nobody is at the screen, read as uid 0: another user, which the
/// gate refuses and which closes the card at once.
pub fn console_uid() -> Option<u32> {
    #[cfg(feature = "test-hooks")]
    {
        let block = TEST_LOOKUP_BLOCK_NS.load(std::sync::atomic::Ordering::Relaxed);
        if block > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(block));
        }
        let delay = TEST_LOOKUP_DELAY.load(std::sync::atomic::Ordering::Relaxed);
        if delay > 0 {
            crate::io::advance_test_now(delay);
        }
        if let Some(uid) = *TEST_CONSOLE.lock().unwrap_or_else(|e| e.into_inner()) {
            return uid;
        }
    }
    system_console_uid()
}

/// Host ticks each console lookup moves a test's fake host clock on, as a
/// configd that takes that long to answer; 0 for none.
#[cfg(feature = "test-hooks")]
static TEST_LOOKUP_DELAY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Real time each console lookup blocks for, as a configd that does not
/// answer; 0 for none.
#[cfg(feature = "test-hooks")]
static TEST_LOOKUP_BLOCK_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "test-hooks")]
pub fn set_test_lookup_block(ns: u64) {
    TEST_LOOKUP_BLOCK_NS.store(ns, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "test-hooks")]
pub fn set_test_lookup_delay(ticks: u64) {
    TEST_LOOKUP_DELAY.store(ticks, std::sync::atomic::Ordering::Relaxed);
}

/// SCDynamicStoreCopyConsoleUser (configd, which Core Audio's sandbox lets
/// it reach), else the owner of /dev/console.
pub fn system_console_uid() -> Option<u32> {
    console_from(configd_console(), dev_console_uid)
}

/// What configd said of the console user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Configd {
    /// A user, by uid (the login window's 0 too).
    User(u32),
    /// A null answer: no news. SCError cannot tell "nobody" from "configd
    /// did not answer" (Apple's SCDConsoleUser.c sets kSCStatusNoKey for
    /// every failed lookup), and the login window answers uid 0.
    Failed,
}

/// The console uid from configd's answer, `dev` (the owner of
/// /dev/console) asked only when configd's lookup failed. None only when
/// both failed: no news.
pub(crate) fn console_from(configd: Configd, dev: impl FnOnce() -> Option<u32>) -> Option<u32> {
    match configd {
        Configd::User(uid) => Some(uid),
        Configd::Failed => dev(),
    }
}

type Cf = *const c_void;
type StoreCallBack = extern "C" fn(store: Cf, changed: Cf, info: *mut c_void);
#[link(name = "SystemConfiguration", kind = "framework")]
extern "C" {
    fn SCDynamicStoreCopyConsoleUser(store: Cf, uid: *mut libc::uid_t, gid: *mut libc::gid_t)
        -> Cf;
    fn SCDynamicStoreCreate(
        alloc: Cf,
        name: Cf,
        callout: StoreCallBack,
        context: *mut c_void,
    ) -> Cf;
    fn SCDynamicStoreKeyCreateConsoleUser(alloc: Cf) -> Cf;
    fn SCError() -> i32;
    fn SCDynamicStoreSetNotificationKeys(store: Cf, keys: Cf, patterns: Cf) -> u8;
    fn SCDynamicStoreSetDispatchQueue(store: Cf, queue: *mut c_void) -> u8;
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayCreate(alloc: Cf, values: *const Cf, n: isize, callbacks: *const c_void) -> Cf;
    static kCFTypeArrayCallBacks: c_void;
}
extern "C" {
    fn dispatch_queue_create(label: *const libc::c_char, attr: *const c_void) -> *mut c_void;
}

/// Whether configd tells the plug-in when the console user changes.
static NOTIFYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True once `watch_console` set up configd's notification.
pub fn notifying() -> bool {
    NOTIFYING.load(std::sync::atomic::Ordering::Acquire)
}

extern "C" fn console_changed(_store: Cf, _changed: Cf, _info: *mut c_void) {
    crate::state::console_notified();
}

/// Asks configd to say when its console-user key changes, on a queue of
/// the plug-in's own; the store lives as long as the process. Once only.
/// Core Audio's sandbox profile lets the plug-in reach configd; if this
/// fails anyway, the ticker looks at every wake instead.
pub fn watch_console() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let name = crate::abi::cfstr("Anyway Card console watch");
        let store = SCDynamicStoreCreate(
            std::ptr::null(),
            name,
            console_changed,
            std::ptr::null_mut(),
        );
        if !name.is_null() {
            crate::abi::CFRelease(name);
        }
        if store.is_null() {
            return;
        }
        let key = SCDynamicStoreKeyCreateConsoleUser(std::ptr::null());
        if key.is_null() {
            return;
        }
        let keys = CFArrayCreate(
            std::ptr::null(),
            &key,
            1,
            &kCFTypeArrayCallBacks as *const c_void,
        );
        crate::abi::CFRelease(key);
        if keys.is_null() {
            return;
        }
        let set = SCDynamicStoreSetNotificationKeys(store, keys, std::ptr::null());
        crate::abi::CFRelease(keys);
        let queue = dispatch_queue_create(c"audio.anyway.card.console".as_ptr(), std::ptr::null());
        if set != 0 && !queue.is_null() && SCDynamicStoreSetDispatchQueue(store, queue) != 0 {
            NOTIFYING.store(true, std::sync::atomic::Ordering::Release);
        }
    });
}

fn configd_console() -> Configd {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let user = unsafe { SCDynamicStoreCopyConsoleUser(std::ptr::null(), &mut uid, &mut gid) };
    if user.is_null() {
        return configd_from(None, unsafe { SCError() });
    }
    unsafe { crate::abi::CFRelease(user) };
    configd_from(Some(uid), 0)
}

/// configd_console's result from SCDynamicStoreCopyConsoleUser's answer
/// (the uid, None for a null answer) and SCError's status after it. A
/// null answer is no news whatever the status: SCDConsoleUser.c sets
/// kSCStatusNoKey (1004) for every failed lookup, configd not answering
/// included, so taking 1004 as "nobody at the screen" would close and
/// rotate the card on one hiccup. The 30 s lease bounds a null answer.
pub(crate) fn configd_from(answer: Option<u32>, _status: i32) -> Configd {
    match answer {
        Some(uid) => Configd::User(uid),
        None => Configd::Failed,
    }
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
    #[test]
    fn a_null_answer_from_configd_is_no_news_whatever_scerror_says() {
        use super::{configd_from, console_from};
        // Apple's SCDConsoleUser.c sets kSCStatusNoKey (1004) for every
        // failed lookup, configd not answering included: the status tells
        // nothing. /dev/console's owner, else no news.
        for status in [1004, 0, 1001, 1003] {
            assert_eq!(
                console_from(configd_from(None, status), || Some(501)),
                Some(501)
            );
            assert_eq!(console_from(configd_from(None, status), || None), None);
        }
        // An answer is taken as it is: the login window's uid 0 too.
        assert_eq!(
            console_from(configd_from(Some(0), 0), || Some(501)),
            Some(0)
        );
        assert_eq!(
            console_from(configd_from(Some(502), 0), || Some(501)),
            Some(502)
        );
    }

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
    fn a_zombie_has_no_uid() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        // Not waited for: once it has exited it is a zombie.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while uid_of_pid(pid).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let seen = uid_of_pid(pid);
        child.wait().unwrap();
        assert_eq!(seen, None);
    }

    fn kinfo(pid: i32, flag: u32, stat: u8, uid: u32) -> [u8; KINFO_PROC_SIZE] {
        let mut b = [0u8; KINFO_PROC_SIZE];
        b[KP_PROC_P_FLAG..KP_PROC_P_FLAG + 4].copy_from_slice(&flag.to_ne_bytes());
        b[KP_PROC_P_STAT] = stat;
        b[KP_PROC_P_PID..KP_PROC_P_PID + 4].copy_from_slice(&pid.to_ne_bytes());
        b[KP_EPROC_E_UCRED_CR_UID..KP_EPROC_E_UCRED_CR_UID + 4].copy_from_slice(&uid.to_ne_bytes());
        b
    }

    #[test]
    fn an_exiting_or_zombie_or_other_process_has_no_uid() {
        const SRUN: u8 = 2;
        assert_eq!(uid_from_kinfo(&kinfo(7, 0, SRUN, 501), 7), Some(501));
        assert_eq!(uid_from_kinfo(&kinfo(7, P_WEXIT, SRUN, 501), 7), None);
        assert_eq!(uid_from_kinfo(&kinfo(7, 0, SZOMB, 501), 7), None);
        assert_eq!(uid_from_kinfo(&kinfo(8, 0, SRUN, 501), 7), None);
    }

    #[test]
    fn refusal_lines_are_limited_to_one_a_second() {
        let t0 = std::time::Instant::now();
        let s = |ms: u64| t0 + std::time::Duration::from_millis(ms);
        let mut l = LogLimit::default();
        assert_eq!(l.line(s(0), "a").as_deref(), Some("a"));
        for k in 1..=50 {
            assert_eq!(l.line(s(k * 10), "b"), None);
        }
        assert_eq!(
            l.line(s(1_000), "c").as_deref(),
            Some("c (and 50 more refused since the last line)")
        );
        assert_eq!(l.line(s(1_500), "d"), None);
        assert_eq!(
            l.line(s(2_000), "e").as_deref(),
            Some("e (and 1 more refused since the last line)")
        );
        assert_eq!(l.line(s(3_000), "f").as_deref(), Some("f"));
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
        let (a, b) = (configd_console(), dev_console_uid());
        assert!(b.is_some());
        if let (Configd::User(a), Some(b)) = (a, b) {
            assert_eq!(a, b);
        }
    }
}
