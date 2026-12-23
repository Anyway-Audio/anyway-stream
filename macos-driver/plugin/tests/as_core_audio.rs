// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Calls the plug-in the way Core Audio does, in this process.
use anyway_card_layout::{AccessName, OpenError, ACCESS_PREFIX, LAYOUT_VERSION, NONCE_BYTES};
use anyway_card_layout::{CardClock, CardTime, ClockTarget, Region, REGION_BYTES, ZERO_PERIOD};
use anyway_card_plugin::abi::*;
use anyway_card_plugin::io::Claim;
use anyway_card_plugin::state::parse_channels;
use anyway_card_plugin::{
    allow_ticker_spawn_for_tests, check_console_for_tests, clock_waiters_for_tests,
    console_notified_for_tests, fail_shares_for_tests, forget_state_for_tests,
    hold_clock_for_tests, hold_region_for_tests, log_lines_for_tests, panic_ticker_for_tests,
    refuse_ticker_spawn_for_tests, reset_for_tests, retired_for_tests, retry_share_now_for_tests,
    set_console_lookup_block_for_tests, set_console_lookup_delay_for_tests,
    set_console_uid_for_tests, set_dead_timer_for_tests, set_host_clock_for_tests,
    set_legacy_name_for_tests, set_region_prefix_for_tests, set_ticker_wake_for_tests,
    share_retry_for_tests, stall_ticker_for_tests, ticker_counts_for_tests,
    ticker_threads_for_tests, AnywayCard_Create,
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The plug-in has one global state: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A stand-in for Core Audio's side of the plug-in: storage in a map, and a
/// record of every configuration change the plug-in asks for.
#[repr(C)]
struct FakeHost {
    iface: HostInterface,
    storage: Mutex<HashMap<String, String>>,
    requests: Mutex<Vec<(u32, u64)>>,
    /// Every PropertiesChanged address: (object, selector, scope, element).
    changes: Mutex<Vec<(u32, u32, u32, u32)>>,
}

impl FakeHost {
    fn new() -> Box<FakeHost> {
        Box::new(FakeHost {
            iface: HostInterface {
                properties_changed: fake_properties_changed,
                copy_from_storage: fake_copy_from_storage,
                write_to_storage: fake_write_to_storage,
                delete_from_storage: fake_delete_from_storage,
                request_device_configuration_change: fake_request_change,
            },
            storage: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            changes: Mutex::new(Vec::new()),
        })
    }
    fn as_host(&self) -> Host {
        &self.iface
    }
    fn requests(&self) -> Vec<(u32, u64)> {
        self.requests.lock().unwrap().clone()
    }
    fn changes(&self) -> Vec<(u32, u32, u32, u32)> {
        self.changes.lock().unwrap().clone()
    }
    fn stored(&self, key: &str) -> Option<String> {
        self.storage.lock().unwrap().get(key).cloned()
    }
    /// The requests once there are at least `n`, or whatever arrived within 1 s.
    fn wait_for_requests(&self, n: usize) -> Vec<(u32, u64)> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            let r = self.requests();
            if r.len() >= n || std::time::Instant::now() >= deadline {
                return r;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

unsafe fn fake(host: Host) -> &'static FakeHost {
    &*(host as *const FakeHost)
}
unsafe extern "C" fn fake_properties_changed(
    h: Host,
    obj: u32,
    n: u32,
    a: *const Addr,
) -> OSStatus {
    for i in 0..n as usize {
        let a = &*a.add(i);
        fake(h)
            .changes
            .lock()
            .unwrap()
            .push((obj, a.sel, a.scope, a.elem));
    }
    0
}
unsafe extern "C" fn fake_copy_from_storage(
    h: Host,
    key: *const c_void,
    out: *mut *const c_void,
) -> OSStatus {
    let key = from_cfstr(key);
    *out = match fake(h).storage.lock().unwrap().get(&key) {
        Some(v) => cfstr(v),
        None => std::ptr::null(),
    };
    0
}
unsafe extern "C" fn fake_write_to_storage(
    h: Host,
    key: *const c_void,
    data: *const c_void,
) -> OSStatus {
    fake(h)
        .storage
        .lock()
        .unwrap()
        .insert(from_cfstr(key), from_cfstr(data));
    0
}
unsafe extern "C" fn fake_delete_from_storage(h: Host, key: *const c_void) -> OSStatus {
    fake(h).storage.lock().unwrap().remove(&from_cfstr(key));
    0
}
unsafe extern "C" fn fake_request_change(
    h: Host,
    dev: u32,
    action: u64,
    _info: *mut c_void,
) -> OSStatus {
    fake(h).requests.lock().unwrap().push((dev, action));
    0
}

/// The prefix of the card's memory names in these tests: the plug-in's own.
fn test_name() -> String {
    ACCESS_PREFIX.to_string()
}

/// The fixed name of earlier plug-ins, as this test process stands it in:
/// the tests never touch the real one, which an installed card may hold.
fn legacy_name() -> String {
    format!("/anyway-cardL{}", std::process::id())
}

/// This test process's effective uid, which the tests make the console's.
fn my_uid() -> u32 {
    unsafe { libc::geteuid() }
}

/// A fresh nonce from the system's random source.
fn nonce() -> [u8; NONCE_BYTES] {
    let mut n = [0u8; NONCE_BYTES];
    unsafe { libc::arc4random_buf(n.as_mut_ptr() as *mut libc::c_void, NONCE_BYTES) };
    n
}

/// `padded` with `nonce` taken off again.
fn unpad(padded: &[u8], nonce: &[u8; NONCE_BYTES]) -> Vec<u8> {
    padded.iter().zip(nonce).map(|(a, b)| a ^ b).collect()
}

fn my_pid() -> i32 {
    std::process::id() as i32
}

/// The secret part of a name, to look for in what the plug-in shows.
fn secret_of(name: &str) -> &str {
    &name[ACCESS_PREFIX.len()..]
}

/// Unlinks a shared memory name when dropped, test failure included.
struct Unlink(String);
impl Drop for Unlink {
    fn drop(&mut self) {
        let c = CString::new(self.0.as_str()).unwrap();
        unsafe { libc::shm_unlink(c.as_ptr()) };
    }
}

/// A mapping of named shared memory, as an owning program makes one.
struct Mapping {
    ptr: *mut u8,
    len: usize,
}
impl Mapping {
    /// Opens `name`, creating it at `len` bytes when `len` is given.
    fn open(name: &str, create: Option<usize>) -> Mapping {
        let c = CString::new(name).unwrap();
        unsafe {
            let flags = if create.is_some() {
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL
            } else {
                libc::O_RDWR
            };
            let fd = libc::shm_open(c.as_ptr(), flags, 0o600 as libc::c_uint);
            assert!(
                fd >= 0,
                "shm_open {name}: {}",
                std::io::Error::last_os_error()
            );
            if let Some(len) = create {
                assert_eq!(libc::ftruncate(fd, len as libc::off_t), 0);
            }
            let mut st: libc::stat = std::mem::zeroed();
            assert_eq!(libc::fstat(fd, &mut st), 0);
            let len = st.st_size as usize;
            let p = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            libc::close(fd);
            assert!(
                p != libc::MAP_FAILED,
                "mmap: {}",
                std::io::Error::last_os_error()
            );
            Mapping {
                ptr: p as *mut u8,
                len,
            }
        }
    }
    fn region(&self) -> Region {
        assert_eq!(self.len, REGION_BYTES);
        unsafe { Region::open(self.ptr) }.expect("a card region")
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr as *mut c_void, self.len) };
    }
}

/// The plug-in as Core Audio holds it.
struct Card {
    drv: Drv,
    host: Box<FakeHost>,
    _name: Unlink,
}

impl Drop for Card {
    fn drop(&mut self) {
        // Let go of the region before its name is unlinked.
        reset_for_tests();
        // A test that refused the ticker leaves the next one its own.
        allow_ticker_spawn_for_tests();
        // The plug-in holds the old fixed name (this process's stand-in).
        Unlink(legacy_name());
    }
}

impl Card {
    /// A freshly initialised card with an empty fake host, on this test
    /// process's own shared memory.
    fn start() -> Card {
        Card::start_on(&test_name())
    }
    fn start_on(name: &str) -> Card {
        Card::start_with(name, &[])
    }
    /// A freshly initialised card whose host storage already holds
    /// `stored`, its memory named from `prefix`, this process's user at
    /// the console.
    fn start_with(prefix: &str, stored: &[(&str, &str)]) -> Card {
        reset_for_tests();
        set_region_prefix_for_tests(prefix);
        set_legacy_name_for_tests(&legacy_name());
        set_console_uid_for_tests(Some(Some(my_uid())));
        let host = FakeHost::new();
        host.storage
            .lock()
            .unwrap()
            .extend(stored.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let drv = unsafe {
            let uuid = CFUUIDCreateFromUUIDBytes(std::ptr::null(), TYPE_UUID);
            let drv = AnywayCard_Create(std::ptr::null(), uuid);
            CFRelease(uuid);
            drv
        };
        assert!(!drv.is_null(), "factory returned nothing");
        let mut card = Card {
            drv,
            host,
            _name: Unlink(String::new()),
        };
        assert_eq!(
            unsafe { (card.iface().initialize)(drv, card.host.as_host()) },
            0
        );
        card._name = Unlink(card.access_as(my_pid()));
        card
    }
    /// What pdAc answers process `pid` for a request whose qualifier is
    /// `qsize` bytes at `qual`: the bytes of the CFData it sends (None if
    /// it sends something else).
    fn access_raw(&self, pid: i32, qsize: u32, qual: *const c_void) -> Option<Vec<u8>> {
        let a = addr("pdAc", "glob", 0);
        unsafe {
            let mut p: *const c_void = std::ptr::null();
            let mut got = 0u32;
            let st = (self.iface().get_data)(
                self.drv,
                2,
                pid,
                &a,
                qsize,
                qual,
                size_of::<*const c_void>() as u32,
                &mut got,
                &mut p as *mut _ as _,
            );
            assert_eq!(st, 0, "pdAc");
            assert_eq!(got, 8);
            assert!(!p.is_null());
            let b = data_of(p, 4096);
            CFRelease(p);
            b
        }
    }
    /// What pdAc sends process `pid` for a request padded with `nonce`.
    fn access_padded(&self, pid: i32, nonce: &[u8; NONCE_BYTES]) -> Vec<u8> {
        unsafe {
            let q = cfdata(nonce);
            assert!(!q.is_null());
            let b = self.access_raw(pid, size_of::<*const c_void>() as u32, &q as *const _ as _);
            CFRelease(q);
            b.expect("pdAc sent no CFData")
        }
    }
    /// What pdAc answers process `pid`, as an engine asks: the memory's
    /// name, or "".
    fn access_as(&self, pid: i32) -> String {
        let n = nonce();
        String::from_utf8(unpad(&self.access_padded(pid, &n), &n)).expect("a name")
    }
    /// Core Audio started again after the plug-in's process ended
    /// (`forget_state_for_tests`): Initialize on the same host.
    fn initialize_again(&self) {
        assert_eq!(
            unsafe { (self.iface().initialize)(self.drv, self.host.as_host()) },
            0
        );
    }
    /// The name the memory has now (asked as this process at the console).
    fn name(&self) -> String {
        self._name.0.clone()
    }
    fn iface(&self) -> &Interface {
        unsafe { &**(self.drv as *const *const Interface) }
    }
    fn has(&self, obj: u32, a: &Addr) -> bool {
        unsafe { (self.iface().has_property)(self.drv, obj, 0, a) != 0 }
    }
    /// The raw bytes of a property, after checking size and data agree.
    fn get(&self, obj: u32, a: &Addr) -> Result<Vec<u8>, OSStatus> {
        unsafe {
            let mut size = 0u32;
            let st = (self.iface().get_size)(self.drv, obj, 0, a, 0, std::ptr::null(), &mut size);
            if st != 0 {
                return Err(st);
            }
            let mut data = vec![0u8; size as usize];
            let mut got = 0u32;
            let st = (self.iface().get_data)(
                self.drv,
                obj,
                0,
                a,
                0,
                std::ptr::null(),
                size,
                &mut got,
                data.as_mut_ptr() as _,
            );
            if st != 0 {
                return Err(st);
            }
            assert_eq!(got, size, "data and size disagree for {}", four(a.sel));
            Ok(data)
        }
    }
    fn get_text(&self, obj: u32, a: &Addr) -> String {
        let b = self.get(obj, a).expect("text property");
        assert_eq!(b.len(), 8);
        unsafe {
            let p = usize::from_ne_bytes(b.try_into().unwrap()) as *const c_void;
            assert!(!p.is_null());
            let s = from_cfstr(p);
            CFRelease(p);
            s
        }
    }
    /// The shared region, mapped as the owning program would.
    fn shared(&self) -> Mapping {
        assert!(!self._name.0.is_empty(), "the card shares no memory");
        Mapping::open(&self._name.0, None)
    }
    fn start_io(&self) {
        assert_eq!(unsafe { (self.iface().start_io)(self.drv, 2, 0) }, 0);
    }
    fn stop_io(&self) {
        assert_eq!(unsafe { (self.iface().stop_io)(self.drv, 2, 0) }, 0);
    }
    /// GetZeroTimeStamp: (sample time, host time, seed).
    fn zero(&self) -> (f64, u64, u64) {
        let (mut s, mut h, mut seed) = (0.0, 0u64, 0u64);
        assert_eq!(
            unsafe { (self.iface().get_zero)(self.drv, 2, 0, &mut s, &mut h, &mut seed) },
            0
        );
        (s, h, seed)
    }
    /// GetZeroTimeStamp, asked again (for at most 2 s) while it answers
    /// `last`: a call that meets the ticker holding the clock is given the
    /// last zero timestamp, by design, so one answer equal to the last is
    /// no sign that the timeline has stopped.
    fn zero_after(&self, last: (f64, u64, u64)) -> (f64, u64, u64) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let now = self.zero();
            if now != last || Instant::now() >= deadline {
                return now;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    /// GetZeroTimeStamp, asked again (for at most 2 s) until the card has
    /// reached its first zero period: for the same reason as zero_after,
    /// one early answer may be the idle card's last record.
    fn zero_from_first_period(&self) -> (f64, u64, u64) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let now = self.zero();
            if now.0 >= ZERO_PERIOD as f64 || Instant::now() >= deadline {
                return now;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    /// One IO operation on `buf` (interleaved, 2 channels), in place, at
    /// sample time `at`, framed by Begin and End as Core Audio does.
    fn io(&self, op: u32, at: f64, buf: &mut [f32]) {
        let frames = (buf.len() / 2) as u32;
        let stream = if op == OP_WRITE_MIX { 4 } else { 3 };
        unsafe {
            let mut will = 0u8;
            let mut in_place = 0u8;
            assert_eq!(
                (self.iface().will_do)(self.drv, 2, 0, op, &mut will, &mut in_place),
                0
            );
            assert_eq!((will, in_place), (1, 1), "{}", four(op));
            let mut info: CycleInfo = std::mem::zeroed();
            info.nominal = frames;
            info.input.sample = at;
            info.output.sample = at;
            let i = &info as *const CycleInfo;
            assert_eq!((self.iface().begin_io)(self.drv, 2, 0, op, frames, i), 0);
            let st = (self.iface().do_io)(
                self.drv,
                2,
                stream,
                0,
                op,
                frames,
                i,
                buf.as_mut_ptr() as _,
                std::ptr::null_mut(),
            );
            assert_eq!(st, 0);
            assert_eq!((self.iface().end_io)(self.drv, 2, 0, op, frames, i), 0);
        }
    }
    /// SetPropertyData with `text` as a CFString.
    fn set_text(&self, obj: u32, a: &Addr, text: &str) -> OSStatus {
        unsafe {
            let s = cfstr(text);
            let size = size_of::<*const c_void>() as u32;
            let st = (self.iface().set_data)(
                self.drv,
                obj,
                my_pid(),
                a,
                0,
                std::ptr::null(),
                size,
                &s as *const _ as _,
            );
            CFRelease(s);
            st
        }
    }
    /// SetPropertyData of a CFString, as process `pid` asks.
    fn set_text_as(&self, pid: i32, obj: u32, a: &Addr, text: &str) -> OSStatus {
        unsafe {
            let s = cfstr(text);
            let size = size_of::<*const c_void>() as u32;
            let st = (self.iface().set_data)(
                self.drv,
                obj,
                pid,
                a,
                0,
                std::ptr::null(),
                size,
                &s as *const _ as _,
            );
            CFRelease(s);
            st
        }
    }
    /// SetPropertyData with a caller-chosen size and data pointer.
    fn set_raw(&self, obj: u32, a: &Addr, size: u32, data: *const c_void) -> OSStatus {
        unsafe {
            (self.iface().set_data)(self.drv, obj, my_pid(), a, 0, std::ptr::null(), size, data)
        }
    }
    /// PerformDeviceConfigurationChange on the device, as Core Audio would call it.
    fn perform(&self, action: u64) -> OSStatus {
        unsafe { (self.iface().perform_change)(self.drv, 2, action, std::ptr::null_mut()) }
    }
    fn abort(&self, action: u64) -> OSStatus {
        unsafe { (self.iface().abort_change)(self.drv, 2, action, std::ptr::null_mut()) }
    }
    fn channels_text(&self) -> String {
        self.get_text(2, &addr("pdCh", "glob", 0))
    }
    /// mChannelsPerFrame of a stream's format.
    fn stream_channels(&self, stream: u32) -> u32 {
        let f = self.get(stream, &addr("sfmt", "glob", 0)).unwrap();
        u32::from_ne_bytes(f[28..32].try_into().unwrap())
    }
    fn get_u32s(&self, obj: u32, a: &Addr) -> Vec<u32> {
        self.get(obj, a)
            .expect("number property")
            .chunks(4)
            .map(|c| u32::from_ne_bytes(c.try_into().unwrap()))
            .collect()
    }
}

fn four(v: u32) -> String {
    String::from_utf8_lossy(&v.to_be_bytes()).into_owned()
}
fn addr(sel: &str, scope: &str, elem: u32) -> Addr {
    Addr {
        sel: fcc(sel.as_bytes().try_into().unwrap()),
        scope: fcc(scope.as_bytes().try_into().unwrap()),
        elem,
    }
}

const BAD_OBJECT: OSStatus = fcc(b"!obj") as i32;
// ---- channel names ---------------------------------------------------------

impl Card {
    fn names_text(&self) -> String {
        self.get_text(2, &addr("pdNm", "glob", 0))
    }
    fn set_names(&self, text: &str) -> OSStatus {
        self.set_text(2, &addr("pdNm", "glob", 0), text)
    }
    fn lchn(&self, scope: &str, elem: u32) -> String {
        self.get_text(2, &addr("lchn", scope, elem))
    }
}

#[test]
fn names_answer_through_the_element_name_property() {
    let _turn = serial();
    let card = Card::start();
    assert_eq!(card.names_text(), "");
    assert_eq!(card.set_names("i1=L\no2=Sub"), 0);
    assert_eq!(card.lchn("inpt", 1), "L");
    assert_eq!(card.lchn("outp", 2), "Sub");
    // Channels without a name answer as they did.
    assert_eq!(card.lchn("inpt", 2), "Anyway Card 2");
    assert_eq!(card.lchn("outp", 1), "Anyway Card 1");
    assert_eq!(card.names_text(), "i1=L\no2=Sub");
    assert_eq!(card.host.stored("names").as_deref(), Some("i1=L\no2=Sub"));
    // Names are not a configuration change.
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(card.host.requests(), []);
    let changes = card.host.changes();
    for want in [
        (2, fcc(b"lchn"), fcc(b"inpt"), 1),
        (2, fcc(b"lchn"), fcc(b"outp"), 2),
        (2, fcc(b"pdNm"), fcc(b"glob"), 0),
    ] {
        assert!(
            changes.contains(&want),
            "{want:?} not announced in {changes:?}"
        );
    }
    assert_eq!(changes.len(), 3, "{changes:?}");
}

#[test]
fn names_are_trimmed_cleared_and_listed_in_channel_order() {
    let _turn = serial();
    let card = Card::start();
    assert_eq!(card.set_names("o1=  Main  \ni2= B \ni1=A"), 0);
    assert_eq!(card.names_text(), "i1=A\ni2=B\no1=Main");
    // An empty name clears one channel; the later line for a channel wins.
    assert_eq!(card.set_names("i1=\ni2=X\ni2=Y"), 0);
    assert_eq!(card.names_text(), "i2=Y\no1=Main");
    assert_eq!(card.lchn("inpt", 1), "Anyway Card 1");
    assert_eq!(card.lchn("inpt", 2), "Y");
    assert_eq!(card.set_names("clear"), 0);
    assert_eq!(card.names_text(), "");
    assert_eq!(card.lchn("outp", 1), "Anyway Card 1");
    assert_eq!(card.host.stored("names").as_deref(), Some(""));
}

#[test]
fn setting_the_same_names_again_announces_nothing() {
    let _turn = serial();
    let card = Card::start();
    assert_eq!(card.set_names("i1=L"), 0);
    let n = card.host.changes().len();
    assert_eq!(card.set_names("i1=L"), 0);
    assert_eq!(card.host.changes().len(), n);
}

#[test]
fn names_survive_a_restart() {
    let _turn = serial();
    {
        let card = Card::start_with(&test_name(), &[("names", "i1=L\no2=Sub")]);
        assert_eq!(card.lchn("inpt", 1), "L");
        assert_eq!(card.lchn("outp", 2), "Sub");
        assert_eq!(card.names_text(), "i1=L\no2=Sub");
    }
    // Storage is untrusted: what does not parse reads as no names.
    for junk in ["junk", "i0=L", "i1=A\nx", "clear"] {
        let card = Card::start_with(&test_name(), &[("names", junk)]);
        assert_eq!(card.names_text(), "", "{junk:?}");
        assert_eq!(card.lchn("inpt", 1), "Anyway Card 1");
    }
}

#[test]
fn bad_names_change_nothing() {
    let _turn = serial();
    let card = Card::start();
    assert_eq!(card.set_names("i1=Keep"), 0);
    let changes = card.host.changes();
    let long = "é".repeat(32); // 64 bytes
    let bad = [
        "x1=L",
        "i0=L",
        "i257=L",
        "o0=L",
        "i1",
        "i=L",
        "i+1=L",
        "i1=A\nbad",
        "i1=A\n",
        "",
        "clear\ni1=A",
        &format!("i1={long}"),
    ];
    for text in bad {
        assert_eq!(card.set_names(text), ILLEGAL_OPERATION, "{text:?}");
    }
    assert_eq!(card.names_text(), "i1=Keep");
    assert_eq!(card.host.stored("names").as_deref(), Some("i1=Keep"));
    assert_eq!(card.host.changes(), changes);
    // 63 bytes and channel 256 are fine; a good line beside a bad one is not applied.
    let ok = format!("i256={}a", "é".repeat(31));
    assert_eq!(card.set_names(&ok), 0);
    assert_eq!(card.set_names("i2=Fine\ni0=Bad"), ILLEGAL_OPERATION);
    assert_eq!(card.names_text(), format!("i1=Keep\n{ok}"));
}

#[test]
fn the_shared_table_of_names_values_is_refused_and_accepted_alike() {
    use anyway_card_layout::names::{BAD, GOOD};
    let _turn = serial();
    let card = Card::start();
    assert_eq!(card.set_names("i1=Keep"), 0);
    let changes = card.host.changes();
    // (A NUL cannot reach the plug-in in a C string: cfstr turns it into a space.)
    for text in BAD.iter().filter(|t| !t.contains('\0')) {
        assert_eq!(card.set_names(text), ILLEGAL_OPERATION, "{text:?}");
    }
    assert_eq!(card.names_text(), "i1=Keep");
    assert_eq!(card.host.changes(), changes);
    for (text, _) in GOOD {
        assert_eq!(card.set_names(text), 0, "{text:?}");
    }
    // More than 512 lines, and control characters inside a name.
    let lines: Vec<String> = (0..513).map(|i| format!("i{}=x", i % 256 + 1)).collect();
    assert_eq!(card.set_names(&lines.join("\n")), ILLEGAL_OPERATION);
    assert_eq!(card.set_names("i1=a\rb"), ILLEGAL_OPERATION);
    assert_eq!(card.set_names("i+1=L"), ILLEGAL_OPERATION);
}

#[test]
fn a_cfstring_above_the_limit_is_refused_and_changes_nothing() {
    let _turn = serial();
    let card = Card::start();
    assert_eq!(card.set_names("i1=Keep"), 0);
    let changes = card.host.changes();
    // 65,537 units, though every line is valid on its own; and a far longer one.
    let line = "i1=x\n".repeat(13_108); // 65,540 units
    let huge = format!("i1={}", "x".repeat(50_000_000));
    for text in [line.trim_end().to_string(), huge.clone()] {
        assert_eq!(card.set_names(&text), ILLEGAL_OPERATION);
        assert_eq!(
            card.set_text(
                2,
                &addr("pdCh", "glob", 0),
                &format!("8,{}", " ".repeat(text.len()))
            ),
            ILLEGAL_OPERATION
        );
    }
    assert_eq!(
        card.set_text(
            2,
            &addr("pdCh", "glob", 0),
            &format!("{}8,4", " ".repeat(70_000))
        ),
        ILLEGAL_OPERATION
    );
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(card.host.requests(), []);
    assert_eq!(card.names_text(), "i1=Keep");
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!(card.host.changes(), changes);
    assert_eq!(card.host.stored("names").as_deref(), Some("i1=Keep"));
}

#[test]
fn names_value_that_is_not_text_or_too_small_is_refused() {
    let _turn = serial();
    let card = Card::start();
    let pdnm = addr("pdNm", "glob", 0);
    let value = 8i32;
    let number = unsafe { CFNumberCreate(std::ptr::null(), 3, &value as *const i32 as _) };
    assert!(!number.is_null());
    let st = card.set_raw(
        2,
        &pdnm,
        size_of::<*const c_void>() as u32,
        &number as *const _ as _,
    );
    unsafe { CFRelease(number) };
    assert_eq!(st, ILLEGAL_OPERATION);
    let s = unsafe { cfstr("i1=L") };
    let small = card.set_raw(2, &pdnm, 4, &s as *const _ as _);
    let none = card.set_raw(
        2,
        &pdnm,
        size_of::<*const c_void>() as u32,
        std::ptr::null(),
    );
    unsafe { CFRelease(s) };
    assert_eq!((small, none), (BAD_SIZE, BAD_SIZE));
    assert_eq!(card.names_text(), "");
    assert_eq!(card.host.changes(), []);
    assert_eq!(card.host.stored("names"), None);
}

#[test]
fn names_for_channels_not_there_yet_apply_when_the_count_grows() {
    let _turn = serial();
    let card = Card::start();
    assert_eq!(card.set_names("i9=Nine\no16=Last"), 0);
    assert!(!card.has(2, &addr("lchn", "inpt", 9)));
    assert_eq!(card.names_text(), "i9=Nine\no16=Last");
    assert_eq!(card.set_text(2, &addr("pdCh", "glob", 0), "16,16"), 0);
    assert_eq!(card.host.wait_for_requests(1), [(2, 1)]);
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.lchn("inpt", 9), "Nine");
    assert_eq!(card.lchn("outp", 16), "Last");
    assert_eq!(card.lchn("inpt", 10), "Anyway Card 10");
}

#[test]
fn every_element_has_a_name_and_the_global_scope_has_none() {
    let _turn = serial();
    let card = Card::start();
    assert_eq!(card.set_text(2, &addr("pdCh", "glob", 0), "8,4"), 0);
    assert_eq!(card.host.wait_for_requests(1), [(2, 1)]);
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.set_names("i3=Three\no4=Four"), 0);
    for (scope, count) in [("inpt", 8), ("outp", 4)] {
        for elem in 1..=count {
            let a = addr("lchn", scope, elem);
            assert!(card.has(2, &a), "{scope} {elem}");
            let want = match (scope, elem) {
                ("inpt", 3) => "Three".to_string(),
                ("outp", 4) => "Four".to_string(),
                _ => format!("Anyway Card {elem}"),
            };
            assert_eq!(card.lchn(scope, elem), want);
        }
        assert!(!card.has(2, &addr("lchn", scope, 0)));
        assert!(!card.has(2, &addr("lchn", scope, count + 1)));
    }
    assert!(!card.has(2, &addr("lchn", "glob", 1)));
}

#[test]
fn all_512_names_fit_and_read_back() {
    let _turn = serial();
    let card = Card::start();
    let name = "é".repeat(31);
    let mut lines = Vec::new();
    for d in ["i", "o"] {
        for n in 1..=256 {
            lines.push(format!("{d}{n}={name}"));
        }
    }
    let text = lines.join("\n");
    assert!(text.len() > 16_384);
    assert_eq!(card.set_names(&text), 0);
    assert_eq!(card.names_text(), text);
    assert_eq!(card.host.stored("names").as_deref(), Some(text.as_str()));
}

const TEXT: [&str; 10] = [
    "lnam", "lmak", "rsrc", "uid ", "muid", "lchn", "pdCh", "pdSt", "pdNm", "pdVr",
];

#[test]
fn the_version_property_gives_the_crate_version_and_the_layout_range() {
    let _turn = serial();
    let card = Card::start();
    let a = addr("pdVr", "glob", 0);
    assert!(card.has(2, &a));
    let layout = anyway_card_layout::LAYOUT_VERSION;
    assert_eq!(
        card.get_text(2, &a),
        format!("{} layout {layout}-{layout}", env!("CARGO_PKG_VERSION"))
    );
    // The custom property list names it with the others.
    let list = card.get_u32s(2, &addr("cust", "glob", 0));
    assert!(
        list.chunks(3)
            .any(|p| p[0] == fcc(b"pdVr") && p[1] == fcc(b"cfst")),
        "pdVr not listed: {list:?}"
    );
    // The plug-in object does not have it.
    assert!(!card.has(1, &a));
}

#[test]
fn the_version_property_cannot_be_set() {
    let _turn = serial();
    let card = Card::start();
    let mut out = 9u8;
    let a = addr("pdVr", "glob", 0);
    assert_eq!(
        unsafe { (card.iface().is_settable)(card.drv, 2, 0, &a, &mut out) },
        0
    );
    assert_eq!(out, 0);
}

#[test]
fn every_property_answers() {
    let _turn = serial();
    unsafe {
        let wrong = CFUUIDCreateFromUUIDBytes(std::ptr::null(), DRIVER_IID);
        assert!(
            AnywayCard_Create(std::ptr::null(), wrong).is_null(),
            "factory accepted the wrong type"
        );
        CFRelease(wrong);
    }
    let card = Card::start();
    let mut out = std::ptr::null_mut();
    assert_eq!(
        unsafe { (card.iface().query)(card.drv, DRIVER_IID, &mut out) },
        0
    );
    assert_eq!(out, card.drv);

    let sels = [
        "bcls", "clas", "stdv", "lnam", "lmak", "ownd", "dev#", "box#", "clk#", "rsrc", "uid ",
        "muid", "tran", "akin", "clkd", "livn", "goin", "dflt", "sflt", "ltnc", "saft", "stm#",
        "ctrl", "nsrt", "nsr#", "hidn", "dch2", "srnd", "ring", "cust", "cstb", "sact", "sdir",
        "term", "schn", "sfmt", "pft ", "sfma", "pfta", "uidd", "lchn", "pdCh", "pdSt", "pdNm",
        "pdVr", "pdAc", "zzzz",
    ];
    let mut answered = 0;
    for obj in 1..=4u32 {
        for sel in sels {
            for scope in ["glob", "inpt", "outp"] {
                for elem in [0, 1] {
                    let a = addr(sel, scope, elem);
                    if !card.has(obj, &a) {
                        continue;
                    }
                    if sel == "pdAc" {
                        // A CFData, padded for the request (see the access tests).
                        assert_eq!(card.access_as(my_pid()), card.name());
                    } else if TEXT.contains(&sel) {
                        card.get_text(obj, &a);
                    } else {
                        card.get(obj, &a)
                            .unwrap_or_else(|st| panic!("object {obj} {sel} {scope}: {st}"));
                    }
                    answered += 1;
                }
            }
        }
        assert!(
            !card.has(obj, &addr("zzzz", "glob", 0)),
            "object {obj} claims zzzz"
        );
    }
    assert!(answered > 100, "only {answered} answers");

    assert_eq!(card.get_text(2, &addr("lnam", "glob", 0)), "Anyway Card");
    assert_eq!(card.get_text(2, &addr("lmak", "glob", 0)), "Anyway Audio");
    assert_eq!(
        card.get_text(2, &addr("uid ", "glob", 0)),
        "ParadisoCard_UID"
    );
    assert_eq!(card.get_text(2, &addr("lchn", "inpt", 1)), "Anyway Card 1");
    assert_eq!(card.get_u32s(2, &addr("stm#", "glob", 0)), [3, 4]);
    assert_eq!(card.get_u32s(2, &addr("stm#", "inpt", 0)), [3]);
    assert_eq!(card.get_u32s(2, &addr("stm#", "outp", 0)), [4]);
    assert_eq!(card.get_u32s(2, &addr("dflt", "glob", 0)), [1]);
    assert_eq!(card.get_u32s(2, &addr("sflt", "glob", 0)), [0]);
    assert_eq!(card.get_u32s(2, &addr("dch2", "outp", 0)), [1, 2]);

    let f = card.get(3, &addr("sfmt", "glob", 0)).unwrap();
    assert_eq!(f64::from_ne_bytes(f[0..8].try_into().unwrap()), 48_000.0);
    let w = |at: usize| u32::from_ne_bytes(f[at..at + 4].try_into().unwrap());
    assert_eq!(w(8), fcc(b"lpcm"));
    assert_eq!(w(24), 8, "bytes per frame");
    assert_eq!(w(28), 2, "channels");

    assert_eq!(card.get_text(2, &addr("pdCh", "glob", 0)), "2,2");
    card.get_text(2, &addr("pdSt", "glob", 0));
    let settable = |sel| {
        let mut out = 9u8;
        assert_eq!(
            unsafe { (card.iface().is_settable)(card.drv, 2, 0, &addr(sel, "glob", 0), &mut out) },
            0
        );
        out != 0
    };
    assert!(settable("pdCh"));
    assert!(!settable("pdSt"));
    assert!(!settable("lnam"));

    // The device is found by its UID.
    unsafe {
        let uid = cfstr("ParadisoCard_UID");
        let a = addr("uidd", "glob", 0);
        let mut id = 0u32;
        let mut got = 0u32;
        let st = (card.iface().get_data)(
            card.drv,
            1,
            0,
            &a,
            8,
            &uid as *const _ as _,
            4,
            &mut got,
            &mut id as *mut _ as _,
        );
        CFRelease(uid);
        assert_eq!((st, got, id), (0, 4, 2));
    }

    assert!(!card.has(9, &addr("lnam", "glob", 0)));
    assert_eq!(card.get(9, &addr("lnam", "glob", 0)), Err(BAD_OBJECT));
    let mut out = 0u8;
    assert_eq!(
        unsafe { (card.iface().is_settable)(card.drv, 9, 0, &addr("lnam", "glob", 0), &mut out) },
        BAD_OBJECT
    );
}

const BAD_SIZE: OSStatus = fcc(b"!siz") as i32;
const ILLEGAL_OPERATION: OSStatus = fcc(b"nope") as i32;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFNumberCreate(alloc: *const c_void, kind: isize, value: *const c_void) -> *const c_void;
}

/// get_data with a caller-chosen buffer: (status, bytes written).
unsafe fn get_raw(card: &Card, obj: u32, a: &Addr, size: u32, out: *mut c_void) -> (OSStatus, u32) {
    let mut got = 0u32;
    let st = (card.iface().get_data)(
        card.drv,
        obj,
        0,
        a,
        0,
        std::ptr::null(),
        size,
        &mut got,
        out,
    );
    (st, got)
}

#[test]
fn empty_property_needs_no_buffer() {
    let _turn = serial();
    let card = Card::start();
    for (obj, sel) in [(1, "box#"), (1, "clk#"), (2, "ctrl")] {
        let r = unsafe { get_raw(&card, obj, &addr(sel, "glob", 0), 0, std::ptr::null_mut()) };
        assert_eq!(r, (0, 0), "{sel}");
    }
    // A property with bytes to write still needs somewhere to put them.
    let r = unsafe { get_raw(&card, 2, &addr("livn", "glob", 0), 4, std::ptr::null_mut()) };
    assert_ne!(r.0, 0);
}

#[test]
fn short_buffer_is_bad_size_for_a_scalar_not_a_list() {
    let _turn = serial();
    let card = Card::start();
    let mut buf = [0u8; 8];
    for (obj, sel) in [(2, "livn"), (2, "nsrt"), (3, "sfmt")] {
        let r = unsafe { get_raw(&card, obj, &addr(sel, "glob", 0), 2, buf.as_mut_ptr() as _) };
        assert_eq!(r.0, BAD_SIZE, "{sel}");
    }
    // A list gives the part that fits.
    let r = unsafe { get_raw(&card, 2, &addr("stm#", "glob", 0), 4, buf.as_mut_ptr() as _) };
    assert_eq!(r, (0, 4));
    assert_eq!(u32::from_ne_bytes(buf[..4].try_into().unwrap()), 3);
}

fn ramp(frames: usize) -> Vec<f32> {
    (0..frames * 2).map(|i| i as f32 / 1024.0 - 0.5).collect()
}

#[test]
fn played_audio_reaches_the_owner() {
    let _turn = serial();
    let card = Card::start();
    card.start_io();
    let mut played = ramp(512);
    let sent = played.clone();
    card.io(OP_WRITE_MIX, 96_000.0, &mut played);
    let m = card.shared();
    let r = m.region();
    let mut got = vec![0.0f32; 1024];
    assert_eq!(r.take_output(r.generation(), 96_000, &mut got), Ok(512));
    assert_eq!(got, sent);
}

#[test]
fn owner_audio_reaches_programs() {
    let _turn = serial();
    let card = Card::start();
    card.start_io();
    let m = card.shared();
    let r = m.region();
    let sent = ramp(512);
    r.put_input(r.generation(), 96_000, &sent).unwrap();
    let mut got = vec![0.0f32; 1024];
    card.io(OP_READ_INPUT, 96_000.0, &mut got);
    assert_eq!(got, sent);
}

#[test]
fn no_owner_is_silence() {
    let _turn = serial();
    let card = Card::start();
    card.start_io();
    let mut got = vec![1.0f32; 1024];
    card.io(OP_READ_INPUT, 96_000.0, &mut got);
    assert!(got.iter().all(|&x| x == 0.0));
}

#[test]
fn clock_follows_published_target() {
    // The brief asks for 3 s. The card starts on the line at 48 kHz. Since
    // the slew limit (20 ppm a zero period) a +500 ppm line takes 25 periods
    // (8.5 s) to reach and more to close the error built up meanwhile, so
    // this asks for +100 ppm (formerly +500): 5 periods to reach it, about
    // 5 frames of error to remove, under 1 ppm off within 8 s.
    let _turn = serial();
    let card = Card::start();
    card.start_io();
    let m = card.shared();
    let r = m.region();
    let start = r.card_time();
    assert!(start.host_ticks > 0, "no card time published at Initialize");
    let target = ClockTarget {
        host_ticks: start.host_ticks,
        frame: start.frame as f64,
        ratio: 1.0001,
    };
    let mut last = 0.0;
    for _ in 0..160 {
        r.publish_target(target, now_ticks());
        let (sample, host, _) = card.zero();
        assert_eq!(sample % ZERO_PERIOD as f64, 0.0, "{sample}");
        assert!(sample >= last, "{sample} after {last}");
        assert!(host > 0 && host <= now_ticks());
        last = sample;
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(last >= 22.0 * ZERO_PERIOD as f64, "only reached {last}");
    let nominal = host_ticks_per_second() / 48_000.0 / 1.0001;
    let tpf = r.card_time().ticks_per_frame;
    assert!(
        (tpf / nominal - 1.0).abs() < 1e-6,
        "{} ppm off",
        (tpf / nominal - 1.0) * 1e6
    );
}

#[test]
fn clock_does_not_restart_with_io() {
    let _turn = serial();
    let card = Card::start();
    card.start_io();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let (before, _, _) = card.zero_from_first_period();
    assert!(before >= ZERO_PERIOD as f64, "{before}");
    card.stop_io();
    card.start_io();
    let (after, _, _) = card.zero();
    assert!(after >= before, "{after} < {before}");
}

#[test]
fn huge_buffer_is_safe() {
    let _turn = serial();
    let card = Card::start();
    card.start_io();
    let mut buf = ramp(16_384);
    card.io(OP_WRITE_MIX, 1_000.0, &mut buf);
    card.io(OP_READ_INPUT, 1_000.0, &mut buf);
    assert!(buf.iter().all(|&x| x == 0.0));
}

#[test]
fn unmappable_region_falls_back_to_private_memory() {
    let _turn = serial();
    // Longer than the 31 characters macOS allows.
    let card = Card::start_on("/anyway-card-name-far-too-long-to-map");
    let status = card.get_text(2, &addr("pdSt", "glob", 0));
    assert!(status.contains("private memory"), "{status}");
    // Nothing is shared, so nobody is given a name.
    assert_eq!(card.access_as(my_pid()), "");
    card.start_io();
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 0.0, &mut buf);
    card.io(OP_READ_INPUT, 0.0, &mut buf);
    assert!(buf.iter().all(|&x| x == 0.0));
    card.zero();
}

#[test]
fn scribbled_header_does_not_move_the_timeline() {
    let _turn = serial();
    let card = Card::start();
    card.start_io();
    let m = card.shared();
    let tps = host_ticks_per_second();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let first = card.zero_from_first_period();
    assert!(first.0 >= ZERO_PERIOD as f64, "{first:?}");
    let seed = first.2;
    let mut last = first;
    // Mark (8 bytes), version (4) and generation (4) open the header.
    let generation = unsafe { (m.ptr.add(12) as *const u32).read_volatile() };
    for scribble in [generation ^ 1, generation.wrapping_add(1_000), 0, u32::MAX] {
        unsafe {
            (m.ptr as *mut u64).write_volatile(0);
            (m.ptr.add(8) as *mut u32).write_volatile(0xDEAD);
            (m.ptr.add(12) as *mut u32).write_volatile(scribble);
        }
        let mut out = ramp(512);
        card.io(OP_WRITE_MIX, last.0, &mut out);
        let mut inp = vec![1.0f32; 1024];
        card.io(OP_READ_INPUT, last.0, &mut inp);
        std::thread::sleep(std::time::Duration::from_millis(400));
        // On a slow machine the sleep can outlast IO_SILENT_PERIODS, the
        // ticker steps the clock, and this call can meet it holding the
        // clock: see zero_after.
        let now = card.zero_after(last);
        assert_eq!(now.2, seed, "seed moved with generation {scribble}");
        assert_eq!(now.0 % ZERO_PERIOD as f64, 0.0, "{now:?}");
        assert!(now.0 > last.0 && now.1 > last.1, "{now:?} after {last:?}");
        // Still 48 kHz: the frames carry on with host time.
        let rate = (now.0 - first.0) / ((now.1 - first.1) as f64 / tps);
        assert!(
            (rate / 48_000.0 - 1.0).abs() < 1e-4,
            "{rate} frames a second"
        );
        last = now;
    }
}

/// Holds the plug-in's clock until dropped, as a GetZeroTimeStamp in progress.
struct ClockHeld {
    _claim: Claim,
}
impl ClockHeld {
    fn take() -> ClockHeld {
        ClockHeld {
            _claim: hold_clock_for_tests(),
        }
    }
}

#[test]
fn losing_caller_gets_the_last_zero_timestamp() {
    let _turn = serial();
    let card = Card::start();
    card.start_io();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let first = card.zero_from_first_period();
    assert!(first.0 >= ZERO_PERIOD as f64, "{first:?}");
    let m = card.shared();
    let r = m.region();
    {
        // Dropped before the card, whose reset waits for the clock.
        let _held = ClockHeld::take();
        // What a reader of the region could see from a winner caught mid-write.
        r.publish_card_time(CardTime {
            host_ticks: 1,
            frame: 7,
            ticks_per_frame: 1.0,
        });
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(
            card.zero(),
            first,
            "a loser must return the last zero timestamp"
        );
    }
    let next = card.zero();
    assert!(
        next.0 > first.0 && next.1 > first.1,
        "{next:?} after {first:?}"
    );
}

// ---- changing the channel count -------------------------------------------

const BAD_CHANNELS: [&str; 7] = ["0,2", "300,2", "2,1", "abc", "2", "2,2,2", ""];

#[test]
fn parse_channels_accepts_only_in_range_pairs() {
    assert_eq!(parse_channels("2,2"), Some((2, 2)));
    assert_eq!(parse_channels(" 64 , 16 "), Some((64, 16)));
    assert_eq!(parse_channels("256,256"), Some((256, 256)));
    for bad in BAD_CHANNELS {
        assert_eq!(parse_channels(bad), None, "{bad:?}");
    }
}

#[test]
fn channel_change_end_to_end() {
    let _turn = serial();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let gen = r.generation();
    let pdch = addr("pdCh", "glob", 0);
    assert_eq!(card.set_text(2, &pdch, "8,4"), 0);
    assert_eq!(card.host.wait_for_requests(1), [(2, 1)]);
    // Nothing changes until Core Audio says so.
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!((card.stream_channels(3), card.stream_channels(4)), (2, 2));
    assert_eq!(r.channels(), Some((2, 2)));
    assert_eq!(card.host.stored("channels"), None);

    let seed = card.zero().2;
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "8,4");
    assert_eq!((card.stream_channels(3), card.stream_channels(4)), (8, 4));
    assert_eq!(r.generation(), gen + 2);
    // Core Audio is told the timeline changed.
    assert_ne!(card.zero().2, seed);
    assert_eq!(r.channels(), Some((8, 4)));
    assert_eq!(card.host.stored("channels").as_deref(), Some("8,4"));
    assert_eq!(card.host.requests().len(), 1);
    // A program listening on pdCh hears of the change, once.
    assert_eq!(card.host.changes(), [(2, fcc(b"pdCh"), fcc(b"glob"), 0)]);
}

#[test]
fn bad_channel_requests_change_nothing() {
    let _turn = serial();
    let card = Card::start();
    let pdch = addr("pdCh", "glob", 0);
    for bad in BAD_CHANNELS {
        assert_ne!(card.set_text(2, &pdch, bad), 0, "{bad:?}");
    }
    // The current value is accepted and does nothing.
    assert_eq!(card.set_text(2, &pdch, "2,2"), 0);
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(card.host.requests(), []);
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!(card.host.stored("channels"), None);
}

#[test]
fn abort_keeps_old_counts() {
    let _turn = serial();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let gen = r.generation();
    assert_eq!(card.set_text(2, &addr("pdCh", "glob", 0), "8,4"), 0);
    assert_eq!(card.host.wait_for_requests(1), [(2, 1)]);
    assert_eq!(card.abort(1), 0);
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!((card.stream_channels(3), card.stream_channels(4)), (2, 2));
    assert_eq!(r.generation(), gen);
    assert_eq!(card.host.stored("channels"), None);
}

#[test]
fn counts_survive_restart() {
    let _turn = serial();
    {
        let card = Card::start_with(&test_name(), &[("channels", "8,4")]);
        assert_eq!(card.channels_text(), "8,4");
        assert_eq!((card.stream_channels(3), card.stream_channels(4)), (8, 4));
        assert_eq!(card.shared().region().channels(), Some((8, 4)));
    }
    let card = Card::start_with(&test_name(), &[("channels", "junk")]);
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!(card.shared().region().channels(), Some((2, 2)));
}

#[test]
fn channel_change_works_on_private_memory() {
    let _turn = serial();
    let card = Card::start_on("/anyway-card-name-far-too-long-to-map");
    assert_eq!(card.set_text(2, &addr("pdCh", "glob", 0), "8,4"), 0);
    assert_eq!(card.host.wait_for_requests(1), [(2, 1)]);
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "8,4");
    assert_eq!(card.host.stored("channels").as_deref(), Some("8,4"));
}

#[test]
fn abort_of_an_older_request_keeps_the_newest() {
    let _turn = serial();
    let card = Card::start();
    let pdch = addr("pdCh", "glob", 0);
    assert_eq!(card.set_text(2, &pdch, "8,4"), 0);
    assert_eq!(card.set_text(2, &pdch, "16,16"), 0);
    assert_eq!(card.host.wait_for_requests(2), [(2, 1), (2, 1)]);
    // Core Audio gives up on the first request and performs the second.
    assert_eq!(card.abort(1), 0);
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "16,16");
    assert_eq!((card.stream_channels(3), card.stream_channels(4)), (16, 16));
    assert_eq!(card.host.stored("channels").as_deref(), Some("16,16"));
    // Nothing is left pending: another perform changes nothing.
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "16,16");
    assert_eq!(card.host.changes().len(), 1);
}

#[test]
fn abort_of_the_only_request_still_drops_it() {
    let _turn = serial();
    let card = Card::start();
    let pdch = addr("pdCh", "glob", 0);
    assert_eq!(card.set_text(2, &pdch, "8,4"), 0);
    assert_eq!(card.abort(1), 0);
    // A request made after the abort is not mistaken for the aborted one.
    assert_eq!(card.set_text(2, &pdch, "4,4"), 0);
    assert_eq!(card.host.wait_for_requests(2), [(2, 1), (2, 1)]);
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "4,4");
}

#[test]
fn channel_value_that_is_not_text_is_refused() {
    let _turn = serial();
    let card = Card::start();
    let pdch = addr("pdCh", "glob", 0);
    let value = 8i32;
    let number = unsafe { CFNumberCreate(std::ptr::null(), 3, &value as *const i32 as _) };
    assert!(!number.is_null());
    let st = card.set_raw(
        2,
        &pdch,
        size_of::<*const c_void>() as u32,
        &number as *const _ as _,
    );
    unsafe { CFRelease(number) };
    assert_eq!(st, ILLEGAL_OPERATION);
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(card.host.requests(), []);
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!(card.host.changes(), []);
}

#[test]
fn channel_data_too_small_or_missing_is_bad_size() {
    let _turn = serial();
    let card = Card::start();
    let pdch = addr("pdCh", "glob", 0);
    let s = unsafe { cfstr("8,4") };
    let small = card.set_raw(2, &pdch, 4, &s as *const _ as _);
    let none = card.set_raw(
        2,
        &pdch,
        size_of::<*const c_void>() as u32,
        std::ptr::null(),
    );
    let zero = card.set_raw(2, &pdch, 0, &s as *const _ as _);
    unsafe { CFRelease(s) };
    assert_eq!((small, none, zero), (BAD_SIZE, BAD_SIZE, BAD_SIZE));
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(card.host.requests(), []);
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "2,2");
}

#[test]
fn asking_for_the_current_counts_cancels_a_pending_change() {
    let _turn = serial();
    let card = Card::start();
    let pdch = addr("pdCh", "glob", 0);
    assert_eq!(card.set_text(2, &pdch, "8,4"), 0);
    assert_eq!(card.set_text(2, &pdch, "2,2"), 0);
    assert_eq!(card.host.wait_for_requests(1), [(2, 1)]);
    assert_eq!(card.perform(1), 0);
    assert_eq!(card.channels_text(), "2,2");
    assert_eq!((card.stream_channels(3), card.stream_channels(4)), (2, 2));
    assert_eq!(card.host.stored("channels"), None);
    assert_eq!(card.host.changes(), []);
}

// ---- the clock with no program using the card ------------------------------

/// Puts the card's clock on a host time the test moves, with the ticker
/// waking every `wake`. Made before the card, so dropped after it: back to
/// the host clock and the usual wake.
struct FakeClock;
impl FakeClock {
    fn at(ticks: u64, wake: Duration) -> FakeClock {
        set_host_clock_for_tests(Some(ticks));
        set_ticker_wake_for_tests(Some(wake));
        FakeClock
    }
    fn set(&self, ticks: u64) {
        set_host_clock_for_tests(Some(ticks));
    }
}
impl Drop for FakeClock {
    fn drop(&mut self) {
        set_host_clock_for_tests(None);
        set_ticker_wake_for_tests(None);
    }
}

/// Waits (at most 2 s) until the ticker has begun `n` more wakes: then
/// every wake that began before this call has ended, and the ticker has
/// looked at the clock as it stands now at least `n - 1` times.
fn ticker_wakes(n: u64) {
    let from = ticker_counts_for_tests().0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while ticker_counts_for_tests().0 < from + n {
        assert!(
            Instant::now() < deadline,
            "the ticker did not wake {n} times"
        );
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Host ticks in a zero period at 48 kHz.
fn period_ticks() -> f64 {
    ZERO_PERIOD as f64 * host_ticks_per_second() / 48_000.0
}

/// The card's rate in a zero timestamp, in ppm.
fn ppm(t: &CardTime) -> f64 {
    (host_ticks_per_second() / (48_000.0 * t.ticks_per_frame) - 1.0) * 1e6
}

/// Waits (at most 2 s) until the card time published is the latest zero
/// timestamp at or before `now` (the host clock is held at `now`, well
/// inside a period), and gives it.
fn published_by(r: &Region, now: u64) -> CardTime {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let t = r.card_time();
        let next = t.host_ticks as f64 + ZERO_PERIOD as f64 * t.ticks_per_frame;
        if t.host_ticks <= now && (now as f64) < next - 1.0 {
            return t;
        }
        assert!(
            Instant::now() < deadline,
            "the card time stayed at {t:?} with the host clock at {now}"
        );
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// The same zero timestamp, but for the host time rounded to a whole tick.
fn assert_same(got: CardTime, want: CardTime, what: &str) {
    assert_eq!(got.frame, want.frame, "{what}: {got:?} {want:?}");
    assert!(
        got.host_ticks.abs_diff(want.host_ticks) <= 1,
        "{what}: {got:?} {want:?}"
    );
    assert_eq!(
        got.ticks_per_frame, want.ticks_per_frame,
        "{what}: {got:?} {want:?}"
    );
}

/// Lets the test share a card with threads of its own, as Core Audio calls
/// the plug-in from several threads.
struct Shared<'a>(&'a Card);
// SAFETY: the plug-in's entry points are made to be called from any thread.
unsafe impl Sync for Shared<'_> {}
impl Shared<'_> {
    fn card(&self) -> &Card {
        self.0
    }
}

#[test]
fn the_clock_runs_with_no_program_using_the_card() {
    let _turn = serial();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    // No IO, and nobody asks for a zero timestamp: the card moves by itself,
    // and its latest zero timestamp is fresh. On the real clock and the
    // usual wake, so a loaded machine gets a generous deadline: any one
    // look that sees both passes.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let t = r.card_time();
        assert_eq!(t.frame % ZERO_PERIOD as u64, 0, "{t:?}");
        let age = now_ticks().saturating_sub(t.host_ticks) as f64;
        if t.frame >= 2 * ZERO_PERIOD as u64 && age < 2.0 * period_ticks() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "idle card at {t:?}, {age} ticks old"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn idle_card_follows_a_target_and_returns_home() {
    let _turn = serial();
    let start = now_ticks();
    let clock = FakeClock::at(start, Duration::from_millis(1));
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let tps = host_ticks_per_second();
    let p = period_ticks();
    assert_eq!(r.card_time().host_ticks, start);
    // A fixed +500 ppm line from where the card starts; the same clock asked
    // once a period is what the card must do.
    let target = ClockTarget {
        host_ticks: start,
        frame: 0.0,
        ratio: 1.0005,
    };
    let mut reference = CardClock::new(start, tps);
    reference.advance(start, None);
    r.publish_target(target, start);
    // The host clock a quarter period past each boundary, the heartbeat
    // after each move: never older than 0.5 s when the card looks.
    let at = |k: u64| start + ((k as f64 + 0.25) * p) as u64;
    let mut rates = vec![0.0];
    for k in 1..=40 {
        let now = at(k);
        clock.set(now);
        r.publish_target(target, now);
        let t = published_by(&r, now);
        assert_same(
            t,
            reference.advance(now, Some(target)),
            &format!("period {k}"),
        );
        rates.push(ppm(&t));
    }
    // The owner goes: no more heartbeats.
    let last_beat = at(40);
    for k in 41..=110 {
        let now = at(k);
        clock.set(now);
        let t = published_by(&r, now);
        let fresh = (now - last_beat) as f64 <= 0.5 * tps;
        assert_same(
            t,
            reference.advance(now, fresh.then_some(target)),
            &format!("period {k}"),
        );
        rates.push(ppm(&t));
    }
    for (k, w) in rates.windows(2).enumerate() {
        assert!(
            (w[1] - w[0]).abs() <= 20.0 + 1e-6,
            "period {}: {} to {} ppm",
            k + 1,
            w[0],
            w[1]
        );
    }
    // 20 ppm a period up to the target's ratio...
    for (k, rate) in rates.iter().enumerate().take(26) {
        assert!(
            (rate - 20.0 * k as f64).abs() < 0.01,
            "period {k}: {rate} ppm"
        );
    }
    let top = rates.iter().cloned().fold(f64::MIN, f64::max);
    assert!(top < 650.0, "{top} ppm");
    // ...and home to exactly 48 kHz, never below, with the owner gone.
    assert!(rates[41..].iter().all(|&x| x >= -1e-9), "{rates:?}");
    assert_eq!(r.card_time().ticks_per_frame, tps / 48_000.0);
}

#[test]
fn io_after_an_idle_stretch_continues_the_timeline() {
    let _turn = serial();
    let start = now_ticks();
    let clock = FakeClock::at(start, Duration::from_millis(1));
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let p = period_ticks();
    let target = ClockTarget {
        host_ticks: start,
        frame: 0.0,
        ratio: 1.0002,
    };
    let mut reference = CardClock::new(start, host_ticks_per_second());
    reference.advance(start, None);
    r.publish_target(target, start);
    // Over 50 periods idle, the host clock moving 0.3 to 0.9 periods at a time.
    let mut now = start;
    for i in 0..100u64 {
        now += ((0.3 + 0.6 * ((i * 7) % 10) as f64 / 10.0) * p) as u64;
        clock.set(now);
        r.publish_target(target, now);
        let t = published_by(&r, now);
        assert_same(
            t,
            reference.advance(now, Some(target)),
            &format!("idle step {i}"),
        );
    }
    let idle = r.card_time();
    assert!(idle.frame >= 50 * ZERO_PERIOD as u64, "{idle:?}");
    // A program starts. Let a tick that began before it end.
    card.start_io();
    ticker_wakes(2);
    let (sample, host, _) = card.zero();
    assert_eq!(
        (sample as u64, host),
        (idle.frame, idle.host_ticks),
        "the first zero timestamp is the idle card's"
    );
    for i in 0..30 {
        now += (p / 3.0) as u64;
        clock.set(now);
        r.publish_target(target, now);
        let (sample, host, _) = card.zero();
        let want = reference.advance(now, Some(target));
        assert_eq!(sample, want.frame as f64, "IO step {i}");
        assert!(
            host.abs_diff(want.host_ticks) <= 1,
            "IO step {i}: {host} {want:?}"
        );
    }
    card.stop_io();
}

#[test]
fn io_starting_and_stopping_under_the_ticker_loses_and_doubles_no_period() {
    let _turn = serial();
    let start = now_ticks();
    // The ticker as busy as it may be.
    let clock = FakeClock::at(start, Duration::ZERO);
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let tpf = host_ticks_per_second() / 48_000.0;
    let p = period_ticks();
    let done = AtomicBool::new(false);
    // The host time the card reads, stored before the card's is moved: read
    // after a zero timestamp, it is never earlier than the host time that
    // zero timestamp was made at.
    let host_now = AtomicU64::new(start);
    let shared = Shared(&card);
    let steps_before = ticker_counts_for_tests().1;
    // True from just after IO starts to just before it stops.
    let io_on = AtomicBool::new(false);
    // Six threads here never sleep (three askers, the toggler, the ticker
    // and this one): with fewer cores each move waits its turn, so fewer
    // moves are made. No bound on the whole test's time: each move has its
    // own deadline below, and the rest would measure the machine.
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let steps = if cores >= 6 { 50_000u64 } else { 10_000u64 };
    // Most moves cross a period boundary, so most claims step the clock.
    let at = |i: u64| start + (i as f64 * 0.9 * p) as u64;
    let (seen, toggles) = std::thread::scope(|s| {
        // Core Audio's IO threads, asking for zero timestamps all the time
        // while IO runs (a look at the flag, then the ask: some asks land
        // just after IO stopped, as they may with Core Audio).
        let askers: Vec<_> = (0..3)
            .map(|_| {
                s.spawn(|| {
                    let mut seen = Vec::new();
                    let mut asked = 0u64;
                    let mut ahead = Vec::new();
                    while !done.load(Ordering::Relaxed) {
                        if !io_on.load(Ordering::Relaxed) {
                            std::hint::spin_loop();
                            continue;
                        }
                        let z = shared.card().zero();
                        let now = host_now.load(Ordering::SeqCst);
                        if z.1 > now {
                            ahead.push((z, now));
                        }
                        asked += 1;
                        if seen.last() != Some(&z) {
                            seen.push(z);
                        }
                    }
                    (seen, asked, ahead)
                })
            })
            .collect();
        // Programs starting and stopping IO: a short burst of IO, then
        // idle until the ticker has woken again.
        let toggler = s.spawn(|| {
            let mut n = 0u64;
            while !done.load(Ordering::Relaxed) {
                shared.card().start_io();
                io_on.store(true, Ordering::Relaxed);
                for _ in 0..2_000 {
                    std::hint::spin_loop();
                }
                io_on.store(false, Ordering::Relaxed);
                shared.card().stop_io();
                let wakes = ticker_counts_for_tests().0;
                while ticker_counts_for_tests().0 < wakes + 8 && !done.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
                n += 1;
            }
            n
        });
        // The host clock, moved on once whoever is stepping has caught up.
        for i in 1..=steps {
            host_now.store(at(i), Ordering::SeqCst);
            clock.set(at(i));
            let due = ((at(i) - start) as f64 / p).floor() as u64 * ZERO_PERIOD as u64;
            let deadline = Instant::now() + Duration::from_secs(2);
            while r.card_time().frame < due {
                assert!(
                    Instant::now() < deadline,
                    "nobody stepped the clock to {due} at move {i}"
                );
                std::thread::yield_now();
            }
        }
        done.store(true, Ordering::Relaxed);
        let seen: Vec<_> = askers.into_iter().map(|a| a.join().unwrap()).collect();
        (seen, toggler.join().unwrap())
    });
    let ticker_steps = ticker_counts_for_tests().1 - steps_before;
    // Half a period past a boundary, so the count below rests on no rounding.
    let end = at(steps) + (0.5 * p) as u64;
    clock.set(end);
    let last = published_by(&r, end);
    // With no target the card runs at exactly 48 kHz: every period is
    // stepped once, so the latest zero timestamp is a whole number of
    // periods from the start, on the start's line.
    let periods = ((end - start) as f64 / p).floor() as u64;
    assert_eq!(last.frame, periods * ZERO_PERIOD as u64, "{last:?}");
    assert!(
        last.host_ticks
            .abs_diff(start + (last.frame as f64 * tpf).round() as u64)
            <= 1,
        "{last:?}"
    );
    assert!(toggles > 100, "IO started and stopped only {toggles} times");
    let seed = seen[0].0[0].2;
    for (asker, (zeros, asked, ahead)) in seen.iter().enumerate() {
        assert!(*asked > 1_000, "asker {asker} asked only {asked} times");
        // A period stepped twice puts the zero timestamp after now.
        assert!(
            ahead.is_empty(),
            "asker {asker}: zero timestamps after now: {:?}",
            &ahead[..ahead.len().min(5)]
        );
        assert!(
            zeros.len() > 10,
            "asker {asker} saw only {} zero timestamps",
            zeros.len()
        );
        for w in zeros.windows(2) {
            assert!(
                w[1].0 >= w[0].0 && w[1].1 >= w[0].1,
                "asker {asker}: {:?} after {:?}",
                w[1],
                w[0]
            );
        }
        for &(sample, host, s) in zeros {
            assert_eq!(s, seed);
            let frame = sample as u64;
            assert_eq!(frame % ZERO_PERIOD as u64, 0, "{sample}");
            assert!(frame <= last.frame, "{sample} past {last:?}");
            let want = start + (frame as f64 * tpf).round() as u64;
            assert!(
                host.abs_diff(want) <= 1,
                "asker {asker}: frame {frame} at {host}, its line says {want}"
            );
        }
    }
    // The ticker did its share of the stepping (about a fifth of the
    // moves in practice).
    assert!(
        ticker_steps > steps / 20,
        "the ticker stepped the clock only {ticker_steps} times"
    );
}

#[test]
fn a_host_clock_jump_leaves_a_sane_timeline() {
    let _turn = serial();
    let start = now_ticks();
    let clock = FakeClock::at(start, Duration::from_millis(1));
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let tps = host_ticks_per_second();
    let p = period_ticks();
    // An owner has the card at +500 ppm or so...
    let target = ClockTarget {
        host_ticks: start,
        frame: 0.0,
        ratio: 1.0005,
    };
    r.publish_target(target, start);
    let mut now = start;
    for k in 1..=30u64 {
        now = start + ((k as f64 + 0.25) * p) as u64;
        clock.set(now);
        r.publish_target(target, now);
        published_by(&r, now);
    }
    let before = r.card_time();
    assert!(ppm(&before) > 450.0, "{before:?}");
    // ...then ten hours pass between two looks at the host clock.
    let later = now + (10.0 * 3_600.0 * tps) as u64;
    clock.set(later);
    let after = published_by(&r, later);
    assert_eq!(after.frame % ZERO_PERIOD as u64, 0, "{after:?}");
    let frames = (after.frame - before.frame) as f64;
    let ideal = (after.host_ticks - before.host_ticks) as f64 * 48_000.0 / tps;
    // The oldest periods ran at the rate in force (as an idle card would);
    // the last 64 brought the rate home, the owner long gone.
    assert!(
        frames >= ideal && frames <= ideal * (1.0 + 1e-3),
        "{frames} frames in {ideal} at 48 kHz"
    );
    assert_eq!(ppm(&after), 0.0, "{after:?}");
    // The host clock read going back moves nothing...
    clock.set(later - (5.0 * tps) as u64);
    ticker_wakes(3);
    assert_eq!(r.card_time(), after);
    let (sample, host, _) = card.zero();
    assert_eq!((sample as u64, host), (after.frame, after.host_ticks));
    // ...and going on again carries on, a period at a time.
    let next = after.host_ticks + (1.25 * p) as u64;
    clock.set(next);
    let t = published_by(&r, next);
    assert_eq!(t.frame, after.frame + ZERO_PERIOD as u64, "{t:?}");
}

#[test]
fn a_channel_change_while_idle_waits_for_the_clock_and_keeps_the_timeline() {
    let _turn = serial();
    let start = now_ticks();
    let clock = FakeClock::at(start, Duration::from_millis(1));
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let tpf = host_ticks_per_second() / 48_000.0;
    let p = period_ticks();
    let now = start + (2.25 * p) as u64;
    clock.set(now);
    assert_eq!(published_by(&r, now).frame, 2 * ZERO_PERIOD as u64);
    let (gen, seed) = (r.generation(), card.zero().2);
    assert_eq!(card.set_text(2, &addr("pdCh", "glob", 0), "8,4"), 0);
    assert_eq!(card.host.wait_for_requests(1), [(2, 1)]);
    let shared = Shared(&card);
    std::thread::scope(|s| {
        // The change waits for whoever is stepping the clock.
        let held = ClockHeld::take();
        let perform = s.spawn(|| shared.card().perform(1));
        let deadline = Instant::now() + Duration::from_secs(2);
        while clock_waiters_for_tests() == 0 {
            assert!(
                !perform.is_finished(),
                "the change went ahead while the clock was held"
            );
            assert!(
                Instant::now() < deadline,
                "the change never waited for the clock"
            );
            std::thread::sleep(Duration::from_micros(200));
        }
        assert!(
            !perform.is_finished(),
            "the change went ahead while the clock was held"
        );
        assert_eq!(r.generation(), gen);
        drop(held);
        assert_eq!(perform.join().unwrap(), 0);
    });
    assert_eq!(r.generation(), gen + 2);
    let (sample, host, new_seed) = card.zero();
    assert_ne!(new_seed, seed);
    assert_eq!(sample as u64, 2 * ZERO_PERIOD as u64);
    // The frame count carries on along the same line.
    let now = start + (5.25 * p) as u64;
    clock.set(now);
    let t = published_by(&r, now);
    assert_eq!(t.frame, 5 * ZERO_PERIOD as u64, "{t:?}");
    assert!(
        t.host_ticks
            .abs_diff(start + (t.frame as f64 * tpf).round() as u64)
            <= 1,
        "{t:?}"
    );
    assert!(host <= t.host_ticks);
}

#[test]
fn the_ticker_runs_from_initialize_until_reset() {
    let _turn = serial();
    assert_eq!(ticker_threads_for_tests(), 0);
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 1);
    // A second Initialize keeps the one ticker.
    assert_eq!(
        unsafe { (card.iface().initialize)(card.drv, card.host.as_host()) },
        0
    );
    assert_eq!(ticker_threads_for_tests(), 1);
    drop(card);
    assert_eq!(ticker_threads_for_tests(), 0);
}

#[test]
fn uid_lookup_with_a_qualifier_that_is_not_text_finds_nothing() {
    let _turn = serial();
    let card = Card::start();
    let value = 2i32;
    let a = addr("uidd", "glob", 0);
    unsafe {
        let number = CFNumberCreate(std::ptr::null(), 3, &value as *const i32 as _);
        assert!(!number.is_null());
        let mut size = 0u32;
        let st =
            (card.iface().get_size)(card.drv, 1, 0, &a, 8, &number as *const _ as _, &mut size);
        assert_eq!((st, size), (0, 4));
        let mut id = 9u32;
        let mut got = 0u32;
        let st = (card.iface().get_data)(
            card.drv,
            1,
            0,
            &a,
            8,
            &number as *const _ as _,
            4,
            &mut got,
            &mut id as *mut _ as _,
        );
        CFRelease(number);
        assert_eq!((st, got, id), (0, 4, 0));
    }
}

#[test]
fn the_ticker_gives_way_while_io_runs_unless_core_audio_stops_asking() {
    let _turn = serial();
    let start = now_ticks();
    let clock = FakeClock::at(start, Duration::from_millis(1));
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let p = period_ticks();
    card.start_io();
    // Let a tick that began before IO started end: it looked for IO before
    // this thread started it, and would step the clock when it then reads
    // the time moved on below. On the card that step is one a period's end
    // earned, under the claim; here it would be the fake clock's jump.
    ticker_wakes(2);
    // A period and a half on: Core Audio would have asked by now, so the
    // ticker leaves the clock to it.
    clock.set(start + (1.5 * p) as u64);
    let steps = ticker_counts_for_tests().1;
    ticker_wakes(5);
    assert_eq!(
        r.card_time().frame,
        0,
        "the ticker stepped the clock while IO ran"
    );
    assert_eq!(ticker_counts_for_tests().1, steps);
    // Past two periods and nobody asked: Core Audio stopped, the ticker steps.
    let now = start + (2.25 * p) as u64;
    clock.set(now);
    assert_eq!(published_by(&r, now).frame, 2 * ZERO_PERIOD as u64);
    assert!(ticker_counts_for_tests().1 > steps);
    card.stop_io();
}

#[test]
fn a_card_whose_ticker_cannot_start_says_so_and_runs_with_io() {
    let _turn = serial();
    let start = now_ticks();
    let clock = FakeClock::at(start, Duration::from_millis(1));
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 0);
    let status = card.get_text(2, &addr("pdSt", "glob", 0));
    assert!(
        status.starts_with("ready; the clock moves only during IO: no ticker thread"),
        "{status}"
    );
    // As earlier builds: the clock moves when Core Audio asks.
    card.start_io();
    clock.set(start + (2.25 * period_ticks()) as u64);
    assert_eq!(card.zero().0 as u64, 2 * ZERO_PERIOD as u64);
    card.stop_io();
    // The next card starts its ticker again.
    drop(card);
    let _card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 1);
}

#[test]
fn a_ticker_that_panics_says_the_clock_moves_only_during_io() {
    let _turn = serial();
    let start = now_ticks();
    let clock = FakeClock::at(start, Duration::from_millis(1));
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 1);
    assert_eq!(card.get_text(2, &addr("pdSt", "glob", 0)), "ready");
    // It cannot be started again at once, so it stays down for now.
    refuse_ticker_spawn_for_tests();
    panic_ticker_for_tests();
    let deadline = Instant::now() + Duration::from_secs(2);
    while ticker_threads_for_tests() != 0 {
        assert!(Instant::now() < deadline, "the ticker did not end");
        std::thread::sleep(Duration::from_millis(1));
    }
    let status = card.get_text(2, &addr("pdSt", "glob", 0));
    assert_eq!(
        status,
        "ready; the clock moves only during IO: the ticker thread stopped"
    );
    // Its claim was not held: GetZeroTimeStamp still steps the clock.
    card.start_io();
    clock.set(start + (1.25 * period_ticks()) as u64);
    assert_eq!(card.zero().0 as u64, ZERO_PERIOD as u64);
    card.stop_io();
    // Once it may start, the next request starts it again, and says so.
    allow_ticker_spawn_for_tests();
    std::thread::sleep(Duration::from_millis(1_100));
    let _ = card.access_as(my_pid());
    assert_eq!(ticker_threads_for_tests(), 1);
    assert_eq!(card.get_text(2, &addr("pdSt", "glob", 0)), "ready");
    assert!(log_lines_for_tests()
        .iter()
        .any(|l| l.contains("started the ticker thread again")));
}

#[test]
fn a_ticker_that_panics_is_started_again_by_itself() {
    let _turn = serial();
    let card = Card::start();
    let before = log_lines_for_tests().len();
    panic_ticker_for_tests();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let lines = log_lines_for_tests();
        if lines[before..]
            .iter()
            .any(|l| l.contains("the ticker thread stopped; started the ticker thread again"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "{:?}", &lines[before..]);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(ticker_threads_for_tests(), 1);
    ticker_wakes(2);
    assert_eq!(card.get_text(2, &addr("pdSt", "glob", 0)), "ready");
}

// ---- who may open the card's memory -----------------------------------------

/// The fstat of named shared memory, opened read-only.
fn stat_of(name: &str) -> std::io::Result<libc::stat> {
    let c = CString::new(name).unwrap();
    unsafe {
        let fd = libc::shm_open(c.as_ptr(), libc::O_RDONLY, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut st: libc::stat = std::mem::zeroed();
        let r = libc::fstat(fd, &mut st);
        libc::close(fd);
        assert_eq!(r, 0);
        Ok(st)
    }
}

#[test]
fn the_access_property_is_listed_read_only_and_gives_a_fresh_secret_name() {
    let _turn = serial();
    let card = Card::start();
    let a = addr("pdAc", "glob", 0);
    assert!(card.has(2, &a));
    assert!(!card.has(1, &a));
    let mut out = 9u8;
    assert_eq!(
        unsafe { (card.iface().is_settable)(card.drv, 2, 0, &a, &mut out) },
        0
    );
    assert_eq!(out, 0);
    let list = card.get_u32s(2, &addr("cust", "glob", 0));
    assert!(
        list.chunks(3)
            .any(|p| p == [fcc(b"pdAc"), fcc(b"plst"), fcc(b"plst")]),
        "pdAc not listed: {list:?}"
    );
    let name = card.access_as(my_pid());
    assert!(
        AccessName::parse(&name).is_some(),
        "{} characters",
        name.len()
    );
    // Setting it changes nothing.
    assert_eq!(card.set_text(2, &a, "/anyway-card.AAAAAAAAAAAAAAAA"), 0);
    assert_eq!(card.access_as(my_pid()), name);
    // Not under the fixed name of earlier plug-ins: that is held closed.
    let held = stat_of(&legacy_name()).expect("the old fixed name is held");
    assert_eq!(
        (held.st_mode as u32 & 0o7777, held.st_size),
        (0o600, 16_384)
    );
}

#[test]
fn the_access_property_answers_only_the_console_user() {
    let _turn = serial();
    let card = Card::start();
    assert!(!card.access_as(my_pid()).is_empty());
    // The Host's own requests (pid 0), and pids that are no process.
    for pid in [0, -1, i32::MAX] {
        assert_eq!(card.access_as(pid), "", "pid {pid}");
    }
    // A second account at the console: this process is not its user.
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    assert_eq!(card.access_as(my_pid()), "");
    // The login window has the screen, or nobody is known to.
    for console in [Some(0), None] {
        set_console_uid_for_tests(Some(console));
        assert_eq!(card.access_as(my_pid()), "", "{console:?}");
    }
    // The size question answers the same for everyone, with or without a
    // nonce, and needs no secret: a CF reference.
    let n = unsafe { cfdata(&nonce()) };
    for (pid, qsize, qual) in [
        (4242, 0, std::ptr::null()),
        (my_pid(), 0, std::ptr::null()),
        (4242, 8, &n as *const _ as *const c_void),
        (my_pid(), 8, &n as *const _ as *const c_void),
    ] {
        let mut size = 0u32;
        let st = unsafe {
            (card.iface().get_size)(
                card.drv,
                2,
                pid,
                &addr("pdAc", "glob", 0),
                qsize,
                qual,
                &mut size,
            )
        };
        assert_eq!((st, size), (0, 8));
    }
    unsafe { CFRelease(n) };
}

#[test]
fn the_identity_comes_from_the_pid_never_from_the_qualifier() {
    let _turn = serial();
    let card = Card::start();
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    // A good nonce opens nothing for a process not of the console's user.
    assert_eq!(card.access_padded(my_pid(), &nonce()), Vec::<u8>::new());
    // Nor does a qualifier naming the console's uid, or this process.
    for q in [my_uid() + 1, my_uid(), my_pid() as u32] {
        let got = card.access_raw(my_pid(), 4, &q as *const u32 as _);
        assert_eq!(got, Some(Vec::new()), "qualifier {q}");
    }
}

#[test]
fn a_request_without_a_32_byte_nonce_is_refused() {
    let _turn = serial();
    let card = Card::start();
    let name = card.name();
    let before = log_lines_for_tests().len();
    let refused = |qsize: u32, qual: *const c_void, what: &str| {
        assert_eq!(
            card.access_raw(my_pid(), qsize, qual),
            Some(Vec::new()),
            "{what}"
        );
    };
    // No qualifier.
    refused(0, std::ptr::null(), "none");
    refused(8, std::ptr::null(), "a null pointer");
    unsafe {
        // Not a CFData: a CFString of the right length, raw bytes.
        let s = cfstr(&"x".repeat(NONCE_BYTES));
        refused(8, &s as *const _ as _, "a CFString");
        CFRelease(s);
        let raw = nonce();
        refused(NONCE_BYTES as u32, raw.as_ptr() as _, "raw bytes");
        // A CFData of another length.
        for len in [0, 1, 16, NONCE_BYTES - 1, NONCE_BYTES + 1, 64] {
            let d = cfdata(&vec![7u8; len]);
            refused(8, &d as *const _ as _, &format!("{len} bytes"));
            CFRelease(d);
        }
        // The right CFData behind a size that is not a reference's.
        let d = cfdata(&nonce());
        refused(4, &d as *const _ as _, "size 4");
        CFRelease(d);
    }
    // A good request still answers.
    assert_eq!(card.access_as(my_pid()), name);
    // Logged (at most once a second), never with the name.
    let lines = log_lines_for_tests();
    let new = &lines[before..];
    let told = new.iter().filter(|l| l.contains("nonce")).count();
    assert!(told <= 2, "{new:?}");
    for l in new {
        assert!(!l.contains(secret_of(&name)), "{l}");
    }
}

#[test]
fn a_padded_answer_unpads_only_with_its_own_nonce() {
    let _turn = serial();
    let card = Card::start();
    let name = card.name();
    let n = nonce();
    let padded = card.access_padded(my_pid(), &n);
    assert_eq!(padded.len(), name.len());
    assert_eq!(unpad(&padded, &n), name.as_bytes());
    // The bytes sent are not the name, nor its secret part.
    let secret = secret_of(&name).as_bytes();
    assert!(!padded.windows(4).any(|w| secret.windows(4).any(|s| s == w)));
    // Any other nonce gives no name.
    for _ in 0..100 {
        let other = nonce();
        let got = String::from_utf8(unpad(&padded, &other)).unwrap_or_default();
        assert_ne!(got, name);
        assert!(AccessName::parse(&got).is_none());
    }
}

#[test]
fn two_requests_send_different_bytes() {
    let _turn = serial();
    let card = Card::start();
    let name = card.name();
    let mut sent = std::collections::HashSet::new();
    for _ in 0..50 {
        let n = nonce();
        let padded = card.access_padded(my_pid(), &n);
        assert_eq!(unpad(&padded, &n), name.as_bytes());
        assert!(sent.insert(padded), "the same bytes went out twice");
    }
}

#[test]
fn each_initialize_makes_memory_under_a_new_name() {
    let _turn = serial();
    let first = Card::start();
    let a = first.name();
    drop(first);
    let second = Card::start();
    let b = second.name();
    assert_ne!(a, b);
    assert!(stat_of(&a).is_err(), "the first name is still there");
}

#[test]
fn the_memory_is_the_plugins_mode_0666_and_exactly_sized() {
    let _turn = serial();
    let card = Card::start();
    let st = stat_of(&card.name()).unwrap();
    assert_eq!(st.st_uid, my_uid());
    assert_eq!(st.st_mode as u32 & 0o7777, 0o666, "mode {:o}", st.st_mode);
    assert_eq!(st.st_size as usize, REGION_BYTES);
    let m = card.shared();
    assert!(!m.region().revoked());
}

#[test]
fn the_name_is_in_no_status_or_log_line() {
    let _turn = serial();
    let card = Card::start();
    let name = card.name();
    card.access_as(0);
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    card.access_as(my_pid());
    check_console_for_tests();
    set_console_uid_for_tests(Some(Some(my_uid())));
    let new = card.access_as(my_pid());
    let lines = log_lines_for_tests();
    assert!(!lines.is_empty(), "the refusals were not logged");
    let status = card.get_text(2, &addr("pdSt", "glob", 0));
    for n in [&name, &new] {
        for text in lines.iter().chain([&status]) {
            assert!(!text.contains(secret_of(n)), "{text}");
        }
    }
    let _cleanup = Unlink(new);
}

/// Frames of the output ring that hold anything but silence.
fn loud_output_frames(m: &Mapping) -> u64 {
    m.region().output_head()
}

#[test]
fn a_console_change_cuts_the_old_memory_off_at_once() {
    let _turn = serial();
    let card = Card::start();
    let old_name = card.name();
    // The console user's engine maps the memory, as a client would.
    let old = card.shared();
    card.start_io();
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 0.0, &mut buf);
    let before = loud_output_frames(&old);
    assert!(before > 0, "the first frames did not reach the memory");
    let instance = old.region().instance();
    // The engine writes input ahead, as it does, into the old memory: a
    // block the card would play at frames 512 to 1023.
    let block: Vec<f32> = (0..1024).map(|i| 0.25 + i as f32 * 1e-4).collect();
    let gen = old.region().generation();
    old.region().put_input(gen, 512, &block).unwrap();
    // Before the change the card plays it (so the path works).
    let mut heard = vec![0.0f32; 1024];
    card.io(OP_READ_INPUT, 512.0, &mut heard);
    assert_eq!(heard, block, "the block did not play before the change");

    // Another user comes to the screen.
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    check_console_for_tests();

    // The old memory is withdrawn: revoked, under no name, and no frame
    // rendered after the switch reaches it.
    let r = unsafe { Region::from_init(old.ptr) };
    assert!(r.revoked());
    assert_ne!(r.instance(), instance);
    assert_eq!(
        unsafe { Region::open(old.ptr) }.err(),
        Some(OpenError::Revoked)
    );
    assert!(stat_of(&old_name).is_err(), "the old name is still there");
    for k in 1..=8 {
        let mut buf = ramp(512);
        card.io(OP_WRITE_MIX, 512.0 * k as f64, &mut buf);
    }
    assert_eq!(r.output_head(), before, "frames reached the old memory");
    // The old engine, hostile now, undoes the revocation in the header it
    // still maps (the generation is the u32 after the 8-byte mark and the
    // version) and writes the block again: the card must not play it, since
    // it no longer reads that memory at all.
    unsafe { (old.ptr.add(12) as *mut u32).write_volatile(gen) };
    r.put_input(gen, 512, &block).unwrap();
    let mut left = vec![0.0f32; 1024];
    r.take_input(gen, 512, &mut left);
    assert_eq!(left, block, "the block is not in the old memory");
    for _ in 0..4 {
        let mut input = vec![0.0f32; 1024];
        card.io(OP_READ_INPUT, 512.0, &mut input);
        assert!(
            input.iter().all(|&x| x == 0.0),
            "input came from the old memory"
        );
        assert_ne!(input, block);
    }

    // The old user is refused; the new one gets new memory, which the
    // card now plays into.
    assert_eq!(card.access_as(my_pid()), "");
    set_console_uid_for_tests(Some(Some(my_uid())));
    let new_name = card.access_as(my_pid());
    let _cleanup = Unlink(new_name.clone());
    assert!(AccessName::parse(&new_name).is_some());
    assert_ne!(new_name, old_name);
    let new = Mapping::open(&new_name, None);
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 8192.0, &mut buf);
    assert!(new.region().output_head() > 0);
    assert_eq!(new.region().channels(), Some((2, 2)));
    // The card's timeline carries on across the change.
    let (s, _, _) = card.zero();
    assert!(s >= 0.0);
}

#[test]
fn the_ticker_cuts_the_old_memory_off_by_itself() {
    let _turn = serial();
    set_ticker_wake_for_tests(Some(Duration::from_millis(1)));
    let card = Card::start();
    let old = card.shared();
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    let deadline = Instant::now() + Duration::from_secs(2);
    let r = unsafe { Region::from_init(old.ptr) };
    while !r.revoked() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    set_ticker_wake_for_tests(None);
    assert!(r.revoked(), "the ticker did not see the console change");
}

#[test]
fn memory_left_under_the_old_fixed_name_is_revoked_and_removed() {
    let _turn = serial();
    let legacy = legacy_name();
    let _unlink = Unlink(legacy.clone());
    Unlink(legacy.clone());
    // An earlier plug-in's memory, with its engine still mapping it.
    let old = Mapping::open(&legacy, Some(REGION_BYTES));
    let r = unsafe { Region::init(old.ptr, 2, 2, 5) };
    let _card = Card::start();
    assert!(r.revoked());
    // Removed, and made again one page long and closed to every other user, so
    // nobody can make it for an older engine to map.
    let held = stat_of(&legacy).expect("the old fixed name is not held");
    assert_eq!(held.st_mode as u32 & 0o7777, 0o600);
    assert_eq!(held.st_uid, my_uid());
    assert_eq!(held.st_size, 16_384);
}

#[test]
fn the_old_fixed_name_made_by_somebody_else_first_is_replaced_by_a_closed_one() {
    let _turn = serial();
    let legacy = legacy_name();
    let _unlink = Unlink(legacy.clone());
    Unlink(legacy.clone());
    // Made first, open to everyone, not a card.
    unsafe {
        let c = CString::new(legacy.as_str()).unwrap();
        let fd = libc::shm_open(
            c.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o666,
        );
        assert!(fd >= 0);
        assert_eq!(libc::ftruncate(fd, 16_384), 0);
        libc::close(fd);
    }
    let _card = Card::start();
    let held = stat_of(&legacy).expect("the old fixed name is not held");
    assert_eq!(
        (held.st_mode as u32 & 0o7777, held.st_size),
        (0o600, 16_384)
    );
}

/// A faithful copy of how the plug-in before layout 3 (main ac160bbc,
/// plugin/src/shm.rs, `open_or_create`) opened its fixed name: open or
/// create read-write at 0666, `fchmod` 0666 (which does nothing on macOS),
/// an object of the region's size reused, one of another non-zero size
/// unlinked and made again, an empty one sized in place.
fn old_plugin_open_or_create(name: &str) -> Result<(), String> {
    let c = CString::new(name).unwrap();
    let err = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    unsafe {
        let open = || {
            let fd = libc::shm_open(
                c.as_ptr(),
                libc::O_RDWR | libc::O_CREAT,
                0o666 as libc::c_uint,
            );
            if fd >= 0 {
                libc::fchmod(fd, 0o666);
            }
            fd
        };
        let mut fd = open();
        if fd < 0 {
            return Err(err("shm_open"));
        }
        let mut st: libc::stat = std::mem::zeroed();
        assert_eq!(libc::fstat(fd, &mut st), 0);
        let size = st.st_size as usize;
        if size != REGION_BYTES {
            if size != 0 {
                libc::close(fd);
                if libc::shm_unlink(c.as_ptr()) != 0 {
                    return Err(err("shm_unlink"));
                }
                fd = open();
                if fd < 0 {
                    return Err(err("shm_open"));
                }
            }
            if libc::ftruncate(fd, REGION_BYTES as libc::off_t) != 0 {
                let e = err("ftruncate");
                libc::close(fd);
                return Err(e);
            }
        }
        libc::close(fd);
        Ok(())
    }
}

#[test]
fn an_old_plugin_put_back_makes_its_own_open_memory_over_the_held_name() {
    let _turn = serial();
    let legacy = legacy_name();
    let _unlink = Unlink(legacy.clone());
    // Initialize holds the name; then the old plug-in is put back.
    let card = Card::start();
    assert!(stat_of(&legacy).is_ok(), "the old name is not held");
    old_plugin_open_or_create(&legacy).expect("the old plug-in could not make its memory");
    let st = stat_of(&legacy).unwrap();
    assert_eq!(
        (st.st_mode as u32 & 0o7777, st.st_size as usize),
        (0o666, REGION_BYTES),
        "the old plug-in's memory is not open to its engines"
    );
    drop(card);
}

#[test]
fn without_a_ticker_configds_notification_rotates_by_itself() {
    let _turn = serial();
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 0);
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    let old_name = card.name();
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    console_notified_for_tests();
    assert!(r.revoked(), "the notification did not rotate");
    assert!(stat_of(&old_name).is_err());
}

#[test]
fn after_the_ticker_died_configds_notification_rotates_by_itself() {
    let _turn = serial();
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    // It stays down: it cannot be started again.
    refuse_ticker_spawn_for_tests();
    panic_ticker_for_tests();
    let deadline = Instant::now() + Duration::from_secs(2);
    while ticker_threads_for_tests() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(ticker_threads_for_tests(), 0, "the ticker did not stop");
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    console_notified_for_tests();
    assert!(r.revoked(), "the notification did not rotate");
}

#[test]
fn a_rotation_that_cannot_share_tries_again_with_back_off() {
    let _turn = serial();
    let card = Card::start();
    set_ticker_wake_for_tests(Some(Duration::from_secs(3_600)));
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    fail_shares_for_tests(3);
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    check_console_for_tests();
    assert!(r.revoked());
    let status = card.get_text(2, &addr("pdSt", "glob", 0));
    assert!(status.contains("private memory"), "{status}");
    assert_eq!(share_retry_for_tests(), Some(Duration::from_secs(1)));
    // The new user's engine gets nothing while the memory is private.
    set_console_uid_for_tests(Some(Some(my_uid())));
    assert_eq!(card.access_as(my_pid()), "");
    // Not before its time.
    check_console_for_tests();
    assert_eq!(share_retry_for_tests(), Some(Duration::from_secs(1)));
    // Then each failure waits twice as long.
    retry_share_now_for_tests();
    assert_eq!(share_retry_for_tests(), Some(Duration::from_secs(2)));
    retry_share_now_for_tests();
    assert_eq!(share_retry_for_tests(), Some(Duration::from_secs(4)));
    // Shared again: a name for the console user, the card ready.
    retry_share_now_for_tests();
    assert_eq!(share_retry_for_tests(), None);
    let name = card.access_as(my_pid());
    let _unlink = Unlink(name.clone());
    assert!(
        AccessName::parse(&name).is_some(),
        "no name after the retry"
    );
    assert_eq!(card.get_text(2, &addr("pdSt", "glob", 0)), "ready");
    let m = Mapping::open(&name, None);
    assert!(unsafe { Region::open(m.ptr) }.is_ok());
    set_ticker_wake_for_tests(None);
}

#[test]
fn without_a_ticker_a_request_tries_sharing_again_once_due() {
    let _turn = serial();
    refuse_ticker_spawn_for_tests();
    fail_shares_for_tests(1);
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 0);
    assert_eq!(share_retry_for_tests(), Some(Duration::from_secs(1)));
    assert_eq!(card.access_as(my_pid()), "");
    std::thread::sleep(Duration::from_millis(1_100));
    let name = card.access_as(my_pid());
    let _unlink = Unlink(name.clone());
    assert!(AccessName::parse(&name).is_some(), "not shared again");
    assert_eq!(share_retry_for_tests(), None);
}

#[test]
fn only_the_console_user_may_set_the_channels_or_the_names() {
    let _turn = serial();
    let card = Card::start();
    let no = fcc(b"!hog") as i32;
    let (ch, nm) = (addr("pdCh", "glob", 0), addr("pdNm", "glob", 0));
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    assert_eq!(card.set_text_as(my_pid(), 2, &ch, "4,4"), no);
    assert!(card.host.requests().is_empty(), "a change was asked for");
    assert_eq!(card.set_text_as(my_pid(), 2, &nm, "i1=Kick"), no);
    assert_eq!(card.get_text(2, &nm), "");
    set_console_uid_for_tests(Some(Some(my_uid())));
    for pid in [0, -1, i32::MAX] {
        assert_eq!(card.set_text_as(pid, 2, &nm, "i1=Kick"), no, "pid {pid}");
    }
    assert_eq!(card.get_text(2, &nm), "");
    assert_eq!(card.set_text_as(my_pid(), 2, &nm, "i1=Kick"), 0);
    assert_eq!(card.get_text(2, &nm), "i1=Kick");
}

#[test]
fn the_layout_is_the_one_with_private_access() {
    assert_eq!(LAYOUT_VERSION, 3);
}

#[test]
fn unknown_console_answers_never_rotate() {
    let _turn = serial();
    // Only this test's looks count, at the times it sets.
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    let at = |s: f64| t0 + (s * tps) as u64;
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    // configd does not answer, for 20 s of looks: no news, nothing happens.
    set_console_uid_for_tests(Some(None));
    for k in 1..=40 {
        clock.set(at(0.5 * f64::from(k)));
        check_console_for_tests();
        assert!(
            !r.revoked(),
            "unknown answers rotated at {} s",
            0.5 * f64::from(k)
        );
    }
    // Another uid still rotates at once.
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    check_console_for_tests();
    assert!(r.revoked(), "another uid did not rotate");
    drop(card);
    drop(clock);
}

#[test]
fn memory_still_in_use_at_a_rotation_is_let_go_later() {
    let _turn = serial();
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    let lines_before = log_lines_for_tests().len();
    // An IO call that has not finished holds the region.
    let held = hold_region_for_tests();
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    check_console_for_tests();
    assert!(r.revoked());
    assert_eq!(
        retired_for_tests(),
        1,
        "the old memory was not kept for later"
    );
    drop(held);
    check_console_for_tests();
    assert_eq!(retired_for_tests(), 0, "the old memory was not let go");
    let lines = log_lines_for_tests();
    let new: Vec<&String> = lines[lines_before..].iter().collect();
    assert!(new.iter().any(|l| l.contains("still in use")), "{new:?}");
    for l in &new {
        assert!(!l.contains(secret_of(&card.name())), "{l}");
    }
}

#[test]
fn a_request_after_a_console_change_is_refused_and_the_ticker_rotates() {
    let _turn = serial();
    let card = Card::start();
    let old_name = card.name();
    // configd already says another user is at the screen, before its
    // notification reached the plug-in.
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    // The request is refused, and the rotation left to the ticker, which
    // it wakes.
    assert_eq!(card.access_as(my_pid()), "");
    let deadline = Instant::now() + Duration::from_secs(2);
    while stat_of(&old_name).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(stat_of(&old_name).is_err(), "the ticker did not rotate");
}

#[test]
fn refusals_are_logged_at_most_once_a_second() {
    let _turn = serial();
    let card = Card::start();
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    // Let the rotation the change asks for happen first.
    check_console_for_tests();
    std::thread::sleep(Duration::from_millis(1_100));
    let before = log_lines_for_tests().len();
    for pid in [0, -1, my_pid(), i32::MAX].iter().cycle().take(200) {
        card.access_as(*pid);
    }
    let lines = log_lines_for_tests();
    let refused = lines[before..]
        .iter()
        .filter(|l| l.contains("refused"))
        .count();
    assert_eq!(refused, 1, "{:?}", &lines[before..]);
    std::thread::sleep(Duration::from_millis(1_100));
    card.access_as(0);
    let lines = log_lines_for_tests();
    let last = lines.last().unwrap();
    assert!(last.contains("199 more refused"), "{last}");
}

#[test]
fn the_audio_path_obeys_the_lease() {
    let _turn = serial();
    let _spawns = Spawns;
    // The host clock stands still unless the test moves it, and no ticker
    // runs (IO would wake one): only this test's looks confirm the user at
    // the screen.
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    let m = card.shared();
    card.start_io();
    let r = m.region();
    // Fresh from the grant: audio passes both ways.
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 0.0, &mut buf);
    let head = r.output_head();
    assert!(head > 0, "the first frames did not reach the memory");
    let block: Vec<f32> = (0..1024).map(|i| 0.25 + i as f32 * 1e-4).collect();
    let gen = r.generation();
    r.put_input(gen, 512, &block).unwrap();
    r.put_input(gen, 1024, &block).unwrap();
    let mut heard = vec![0.0f32; 1024];
    card.io(OP_READ_INPUT, 512.0, &mut heard);
    assert_eq!(heard, block, "the input did not play inside the lease");

    // 30.1 s with no look that confirmed the user: past the 30 s lease.
    let tps = host_ticks_per_second();
    let lines_before = log_lines_for_tests().len();
    clock.set(t0 + (30.1 * tps) as u64);
    for k in 1..=4 {
        let mut buf = ramp(512);
        card.io(OP_WRITE_MIX, 512.0 * k as f64, &mut buf);
    }
    assert_eq!(
        r.output_head(),
        head,
        "output reached the memory past the lease"
    );
    let mut heard = vec![1.0f32; 1024];
    card.io(OP_READ_INPUT, 1024.0, &mut heard);
    assert!(
        heard.iter().all(|&x| x == 0.0),
        "input came from the memory past the lease"
    );
    // Nothing was logged from the audio path.
    assert_eq!(log_lines_for_tests().len(), lines_before);

    // A look confirms the same user: the lease is fresh, audio passes, and
    // the lapse was logged once, without the name.
    check_console_for_tests();
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 4096.0, &mut buf);
    assert!(r.output_head() > head, "output did not pass once confirmed");
    let mut heard = vec![0.0f32; 1024];
    r.put_input(gen, 4608, &block).unwrap();
    card.io(OP_READ_INPUT, 4608.0, &mut heard);
    assert_eq!(heard, block, "input did not pass once confirmed");
    let lines = log_lines_for_tests();
    let lapsed: Vec<&String> = lines[lines_before..]
        .iter()
        .filter(|l| l.contains("lease"))
        .collect();
    assert_eq!(lapsed.len(), 1, "{:?}", &lines[lines_before..]);
    assert!(
        !lapsed[0].contains(secret_of(&card.name())),
        "{}",
        lapsed[0]
    );
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn with_the_ticker_running_configds_notification_rotates_by_itself() {
    let _turn = serial();
    // The ticker does not wake on its own meanwhile.
    set_ticker_wake_for_tests(Some(Duration::from_secs(3_600)));
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 1);
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    let before = log_lines_for_tests().len();
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    console_notified_for_tests();
    set_ticker_wake_for_tests(None);
    assert!(r.revoked(), "the notification did not rotate");
    let lines = log_lines_for_tests();
    let told = format!(
        "configd's notification: the user at the screen is uid {}",
        my_uid() + 1
    );
    assert!(lines[before..].contains(&told), "{:?}", &lines[before..]);
    for l in &lines[before..] {
        assert!(!l.contains(secret_of(&card.name())), "{l}");
    }
}

#[test]
fn the_ticker_looks_at_every_usual_wake_with_no_notification() {
    let _turn = serial();
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    // Let the ticker settle into its usual wakes, then the console changes
    // with no notification.
    ticker_wakes(2);
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    // Within two wakes (about 171 ms); a generous margin for a busy machine.
    let deadline = Instant::now() + Duration::from_millis(1_000);
    while !r.revoked() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(r.revoked(), "the ticker did not look at its usual wakes");
}

#[test]
fn the_rightful_user_keeps_the_lease_past_its_length() {
    let _turn = serial();
    // 40 s of IO on a host clock that moves 0.5 s every 20 ms, the ticker
    // waking every 85 ms (of real time): never held.
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_millis(85));
    let tps = host_ticks_per_second();
    let card = Card::start();
    let m = card.shared();
    card.start_io();
    let mut at = 0.0;
    let mut head = 0;
    for k in 0..80u32 {
        clock.set(t0 + (0.5 * f64::from(k) * tps) as u64);
        let mut buf = ramp(512);
        card.io(OP_WRITE_MIX, at, &mut buf);
        let now = m.region().output_head();
        assert!(now > head, "output was held {} s in", 0.5 * f64::from(k));
        head = now;
        at += 512.0;
        std::thread::sleep(Duration::from_millis(20));
    }
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn without_a_ticker_the_card_goes_silent_after_the_lease_until_a_look_succeeds() {
    let _turn = serial();
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_millis(5));
    let tps = host_ticks_per_second();
    let at = |s: f64| t0 + (s * tps) as u64;
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 0);
    let m = card.shared();
    let r = m.region();
    card.start_io();
    let mut sample = 0.0;
    let mut write = |card: &Card| {
        let before = r.output_head();
        let mut buf = ramp(512);
        card.io(OP_WRITE_MIX, sample, &mut buf);
        sample += 512.0;
        r.output_head() > before
    };
    assert!(write(&card), "no audio inside the lease");
    let status = || card.get_text(2, &addr("pdSt", "glob", 0));

    // Past the lease with no ticker to look: silent, and the status says why.
    clock.set(at(30.1));
    assert!(!write(&card), "audio passed past the lease with no ticker");
    let s = status();
    assert!(s.contains("silent"), "{s}");

    // A request looks; a successful look renews the lease (the ticker
    // still cannot start).
    assert!(AccessName::parse(&card.access_as(my_pid())).is_some());
    assert!(
        write(&card),
        "audio did not come back after a request's look"
    );
    assert!(!status().contains("silent"), "{}", status());
    assert_eq!(ticker_threads_for_tests(), 0);

    // Silent again past the lease of that look.
    clock.set(at(60.3));
    assert!(!write(&card));

    // The ticker may start again: the next request (after the restart's
    // back-off) starts it, and its looks keep the lease fresh.
    allow_ticker_spawn_for_tests();
    std::thread::sleep(Duration::from_millis(1_100));
    let before = log_lines_for_tests().len();
    let _ = card.access_as(my_pid());
    assert_eq!(
        ticker_threads_for_tests(),
        1,
        "the ticker was not started again"
    );
    let lines = log_lines_for_tests();
    assert!(
        lines[before..]
            .iter()
            .any(|l| l.contains("started the ticker thread again")),
        "{:?}",
        &lines[before..]
    );
    clock.set(at(90.5));
    ticker_wakes(3);
    assert!(write(&card), "audio did not come back with the ticker");
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn a_request_dates_its_look_from_before_the_lookup() {
    let _turn = serial();
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    let at = |s: f64| t0 + (s * tps) as u64;
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    card.start_io();
    // StartIO asked the ticker for a look: let it end before the test's own.
    let from = ticker_counts_for_tests().0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while ticker_counts_for_tests().0 == from && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(50));
    // At 1 s a request asks; configd takes 1.5 s to answer it.
    clock.set(at(1.0));
    set_console_lookup_delay_for_tests(Some(Duration::from_millis(1_500)));
    assert!(AccessName::parse(&card.access_as(my_pid())).is_some());
    set_console_lookup_delay_for_tests(None);
    // The look is dated 1 s, so the lease ends at 31 s, not 32.5 s.
    clock.set(at(31.1));
    let before = r.output_head();
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 0.0, &mut buf);
    assert_eq!(
        r.output_head(),
        before,
        "the late answer stretched the lease"
    );
    card.stop_io();
    drop(card);
    drop(clock);
}

/// Puts the ticker's wait back to the usual one when dropped.
struct UsualWake;
impl Drop for UsualWake {
    fn drop(&mut self) {
        set_ticker_wake_for_tests(None);
    }
}

#[test]
fn a_ticker_gap_of_4_5_s_loses_no_audio_for_the_rightful_user() {
    let _turn = serial();
    let _usual = UsualWake;
    // The retime saw gaps up to 4274 ms; this ticker wakes 4.5 s apart.
    set_ticker_wake_for_tests(Some(Duration::from_millis(4_500)));
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    card.start_io();
    let began = Instant::now();
    let mut at = 0.0;
    let mut head = r.output_head();
    while began.elapsed() < Duration::from_secs(7) {
        let mut buf = ramp(512);
        card.io(OP_WRITE_MIX, at, &mut buf);
        let now = r.output_head();
        assert!(now > head, "audio held {:?} into IO", began.elapsed());
        head = now;
        at += 512.0;
        std::thread::sleep(Duration::from_millis(10));
    }
    card.stop_io();
}

#[test]
fn without_a_ticker_a_user_who_left_is_silent_by_the_lease() {
    let _turn = serial();
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    let at = |s: f64| t0 + (s * tps) as u64;
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 0);
    let m = card.shared();
    let r = m.region();
    card.start_io();
    // The user leaves; no notification, no request, no ticker: only the
    // lease stands between the old engine and the card.
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    clock.set(at(30.1));
    let before = r.output_head();
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 0.0, &mut buf);
    assert_eq!(r.output_head(), before, "audio passed after the lease");
    let mut heard = vec![1.0f32; 1024];
    card.io(OP_READ_INPUT, 0.0, &mut heard);
    assert!(heard.iter().all(|&x| x == 0.0));
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn io_starting_takes_a_fresh_look() {
    let _turn = serial();
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    let at = |s: f64| t0 + (s * tps) as u64;
    // Granted at 0 s; IO starts at 29.9 s with the same user at the screen.
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    clock.set(at(29.9));
    let from = ticker_counts_for_tests().0;
    card.start_io();
    // StartIO asked the ticker for a look: wait for its wake, and its end.
    let deadline = Instant::now() + Duration::from_secs(2);
    while ticker_counts_for_tests().0 == from {
        assert!(Instant::now() < deadline, "StartIO did not wake the ticker");
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(50));
    // At 31 s the grant's lease is over, but not the one of the look IO's
    // start asked for; configd no longer answers, so nothing else renews it.
    set_console_uid_for_tests(Some(None));
    clock.set(at(31.0));
    let before = r.output_head();
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 0.0, &mut buf);
    assert!(
        r.output_head() > before,
        "IO began on the grant's old lease"
    );
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn the_strict_timer_wakes_the_ticker_at_its_rate() {
    let _turn = serial();
    let _usual = UsualWake;
    set_ticker_wake_for_tests(Some(Duration::from_millis(50)));
    let _card = Card::start();
    ticker_wakes(2);
    let from = ticker_counts_for_tests().0;
    std::thread::sleep(Duration::from_secs(1));
    let woke = ticker_counts_for_tests().0 - from;
    // 20 at the timer's rate; the ticker's own fallback (four times the
    // wait) alone would give 5.
    assert!(
        woke >= 12,
        "the ticker woke {woke} times in 1 s at a 50 ms timer"
    );
    // And it was the timer: it was made (without it the ticker keeps its
    // own time, at the same rate).
    assert!(!log_lines_for_tests()
        .iter()
        .any(|l| l.contains("strict timer could not be made")));
}

/// Clears the configd block when dropped (also if the test fails).
struct NoBlock;
impl Drop for NoBlock {
    fn drop(&mut self) {
        set_console_lookup_block_for_tests(None);
    }
}

/// The next sample time `reaches` writes at, so each block is new.
static REACH_AT: AtomicU64 = AtomicU64::new(0);

/// Writes one block of output, after the last one; true if it reached the memory.
fn reaches(card: &Card, r: &Region) -> bool {
    let before = r.output_head();
    let mut buf = ramp(512);
    let at = REACH_AT.fetch_add(512, Ordering::Relaxed) + before;
    card.io(OP_WRITE_MIX, at as f64, &mut buf);
    r.output_head() > before
}

#[test]
fn start_io_never_waits_for_configd_and_the_tickers_look_renews() {
    let _turn = serial();
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    // The grant's lease has run out; configd now takes 3 s to answer.
    clock.set(t0 + (30.5 * tps) as u64);
    let _unblock = NoBlock;
    set_console_lookup_block_for_tests(Some(Duration::from_secs(3)));
    let began = Instant::now();
    card.start_io();
    let took = began.elapsed();
    assert!(took < Duration::from_millis(200), "StartIO took {took:?}");
    // Nothing extends the run-out lease: silent until the ticker's look.
    assert!(!reaches(&card, &r), "StartIO extended the lease");
    let deadline = began + Duration::from_secs(8);
    while !reaches(&card, &r) {
        assert!(Instant::now() < deadline, "the ticker's look did not renew");
        std::thread::sleep(Duration::from_millis(5));
    }
    let renewed = began.elapsed();
    assert!(
        renewed >= Duration::from_millis(2_500),
        "renewed after {renewed:?}, before configd answered"
    );
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn start_io_never_waits_for_configd_and_the_tickers_look_rotates() {
    let _turn = serial();
    let clock = FakeClock::at(now_ticks(), Duration::from_secs(3_600));
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    // Another user is at the screen; configd takes 3 s to say so.
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    let _unblock = NoBlock;
    set_console_lookup_block_for_tests(Some(Duration::from_secs(3)));
    let began = Instant::now();
    card.start_io();
    let took = began.elapsed();
    assert!(took < Duration::from_millis(200), "StartIO took {took:?}");
    let deadline = began + Duration::from_secs(8);
    while !r.revoked() {
        assert!(
            Instant::now() < deadline,
            "the ticker's look did not rotate"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn start_io_returns_at_once_while_a_rotation_runs() {
    let _turn = serial();
    let _usual = UsualWake;
    set_ticker_wake_for_tests(Some(Duration::from_secs(3_600)));
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    // An IO call still holds the region, so the rotation drains for its
    // whole 100 ms, holding the plug-in's lock.
    let held = hold_region_for_tests();
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    let rotation = std::thread::spawn(check_console_for_tests);
    std::thread::sleep(Duration::from_millis(15));
    let began = Instant::now();
    card.start_io();
    let took = began.elapsed();
    rotation.join().unwrap();
    drop(held);
    assert!(r.revoked());
    assert!(
        took < Duration::from_millis(40),
        "StartIO waited {took:?} for the rotation"
    );
    card.stop_io();
}

#[test]
fn after_a_run_out_lease_io_waits_only_for_the_tickers_look() {
    // The worst case for a user who has just logged in: IO starts on a
    // run-out lease and is silent until the ticker, woken by StartIO, has
    // looked. Measured over 20 starts.
    let _turn = serial();
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    let mut worst = Duration::ZERO;
    for k in 1..=20u32 {
        clock.set(t0 + (30.5 * f64::from(k) * tps) as u64);
        let began = Instant::now();
        card.start_io();
        let deadline = began + Duration::from_secs(2);
        while !reaches(&card, &r) {
            assert!(Instant::now() < deadline, "start {k}: no look within 2 s");
            std::thread::yield_now();
        }
        worst = worst.max(began.elapsed());
        card.stop_io();
    }
    eprintln!("worst wait for the ticker's look after StartIO: {worst:?}");
    assert!(worst < Duration::from_millis(100), "worst {worst:?}");
    drop(card);
    drop(clock);
}

#[test]
fn a_slow_look_is_logged_apart_from_a_late_wake() {
    let _turn = serial();
    let _usual = UsualWake;
    set_ticker_wake_for_tests(Some(Duration::from_millis(20)));
    let card = Card::start();
    ticker_wakes(2);
    let before = log_lines_for_tests().len();
    let _unblock = NoBlock;
    set_console_lookup_block_for_tests(Some(Duration::from_millis(700)));
    std::thread::sleep(Duration::from_millis(1_000));
    set_console_lookup_block_for_tests(None);
    ticker_wakes(3);
    let lines = log_lines_for_tests();
    let new = &lines[before..];
    assert!(
        new.iter().any(|l| l.contains("look at the console took")),
        "{new:?}"
    );
    // The wake itself was not late: the time of the look is not counted.
    assert!(
        !new.iter().any(|l| l.contains("after it began to wait")),
        "{new:?}"
    );
    drop(card);
}

#[test]
fn signals_during_a_slow_look_give_one_look_not_many() {
    let _turn = serial();
    let _usual = UsualWake;
    set_ticker_wake_for_tests(Some(Duration::from_secs(3_600)));
    let card = Card::start();
    std::thread::sleep(Duration::from_millis(50));
    let _unblock = NoBlock;
    set_console_lookup_block_for_tests(Some(Duration::from_millis(300)));
    // One look, slow; while it runs, 50 requests for a look pile up.
    card.start_io();
    std::thread::sleep(Duration::from_millis(50));
    for _ in 0..50 {
        card.stop_io();
        card.start_io();
    }
    set_console_lookup_block_for_tests(None);
    let from = ticker_counts_for_tests().0;
    std::thread::sleep(Duration::from_millis(600));
    let woke = ticker_counts_for_tests().0 - from;
    assert!(woke <= 3, "the ticker ran {woke} looks back to back");
    card.stop_io();
    drop(card);
}

/// Brings the strict timer back to life when dropped.
struct LiveTimer;
impl Drop for LiveTimer {
    fn drop(&mut self) {
        set_dead_timer_for_tests(false);
    }
}

#[test]
fn a_dead_strict_timer_is_logged_when_the_fallback_wakes_the_ticker() {
    let _turn = serial();
    let _usual = UsualWake;
    let _live = LiveTimer;
    // The timer is never armed; the ticker's own wait (four wakes, 80 ms)
    // then wakes it, under the 500 ms late-wake line.
    set_dead_timer_for_tests(true);
    set_ticker_wake_for_tests(Some(Duration::from_millis(20)));
    let before = log_lines_for_tests().len();
    let card = Card::start();
    std::thread::sleep(Duration::from_millis(1_500));
    let lines = log_lines_for_tests();
    let fell = lines[before..]
        .iter()
        .filter(|l| l.contains("the strict timer did not wake the ticker"))
        .count();
    // About 18 fallback wakes in 1.5 s, at most one line a second.
    assert!((1..=2).contains(&fell), "{:?}", &lines[before..]);
    assert!(!lines[before..]
        .iter()
        .any(|l| l.contains("after it began to wait")));
    drop(card);
}

#[test]
fn a_live_strict_timer_leaves_no_fallback_line() {
    let _turn = serial();
    let _usual = UsualWake;
    set_ticker_wake_for_tests(Some(Duration::from_millis(20)));
    let before = log_lines_for_tests().len();
    let card = Card::start();
    std::thread::sleep(Duration::from_millis(500));
    let lines = log_lines_for_tests();
    assert!(
        !lines[before..]
            .iter()
            .any(|l| l.contains("the strict timer did not wake the ticker")),
        "{:?}",
        &lines[before..]
    );
    drop(card);
}

/// Ticker threads can start again when dropped.
struct Spawns;
impl Drop for Spawns {
    fn drop(&mut self) {
        allow_ticker_spawn_for_tests();
    }
}

/// Reads one block of input; true if it came from the memory (not silence).
fn hears(card: &Card, r: &Region, at: u64) -> bool {
    let block: Vec<f32> = (0..1024).map(|i| 0.25 + i as f32 * 1e-4).collect();
    if r.put_input(r.generation(), at, &block).is_err() {
        return false;
    }
    let mut heard = vec![0.0f32; 1024];
    card.io(OP_READ_INPUT, at as f64, &mut heard);
    heard == block
}

#[test]
fn a_ticker_12_s_or_29_s_late_holds_no_cycle_for_the_user_at_the_screen() {
    let _turn = serial();
    let _spawns = Spawns;
    // No ticker at all: the latest a ticker can be. Only the lease decides.
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    assert_eq!(ticker_threads_for_tests(), 0);
    let m = card.shared();
    let r = m.region();
    card.start_io();
    let mut at = 512u64;
    for late in [12.0, 29.0, 29.9] {
        clock.set(t0 + (late * tps) as u64);
        assert!(reaches(&card, &r), "output held {late} s after the grant");
        at += 1024;
        assert!(hears(&card, &r, at), "input held {late} s after the grant");
    }
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn with_every_look_failing_the_card_closes_at_30_s() {
    let _turn = serial();
    let _spawns = Spawns;
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    card.start_io();
    clock.set(t0 + (30.1 * tps) as u64);
    assert!(!reaches(&card, &r), "output passed 30.1 s with no look");
    assert!(!hears(&card, &r, 4096), "input passed 30.1 s with no look");
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn a_departure_still_closes_at_once() {
    let _turn = serial();
    // Another uid: at the next usual wake.
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    ticker_wakes(2);
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    let began = Instant::now();
    while !r.revoked() {
        assert!(
            began.elapsed() < Duration::from_secs(1),
            "another uid did not close"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(card);
}

#[test]
fn a_dead_timer_with_io_running_keeps_looking() {
    let _turn = serial();
    let _usual = UsualWake;
    let _live = LiveTimer;
    // The timer never fires and the ticker's own wait is 40 s: only the
    // IO cycle can wake it.
    set_dead_timer_for_tests(true);
    set_ticker_wake_for_tests(Some(Duration::from_secs(10)));
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    card.start_io();
    std::thread::sleep(Duration::from_millis(100));
    let from = ticker_counts_for_tests().0;
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(1) {
        let _ = reaches(&card, &r);
        std::thread::sleep(Duration::from_millis(5));
    }
    let woke = ticker_counts_for_tests().0 - from;
    // About one look every 100 ms of IO.
    assert!(woke >= 5, "the ticker woke {woke} times in 1 s of IO");
    card.stop_io();
    drop(card);
}

#[test]
fn the_next_look_logs_held_cycles_and_io_starts_and_stops() {
    let _turn = serial();
    let _spawns = Spawns;
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    card.start_io();
    card.stop_io();
    card.start_io();
    clock.set(t0 + (30.5 * tps) as u64);
    for _ in 0..3 {
        assert!(!reaches(&card, &r));
    }
    assert!(!hears(&card, &r, 8192));
    let before = log_lines_for_tests().len();
    check_console_for_tests();
    let lines = log_lines_for_tests();
    let new = &lines[before..];
    assert!(
        new.iter()
            .any(|l| l.contains("4 held") && l.contains("2 starts") && l.contains("1 stop")),
        "{new:?}"
    );
    // The counts start again from the look.
    let before = log_lines_for_tests().len();
    check_console_for_tests();
    let lines = log_lines_for_tests();
    assert!(
        !lines[before..].iter().any(|l| l.contains("held")),
        "{:?}",
        &lines[before..]
    );
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn a_request_logs_the_lapse_it_renews() {
    let _turn = serial();
    let _spawns = Spawns;
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    card.start_io();
    clock.set(t0 + (30.5 * tps) as u64);
    assert!(!reaches(&card, &r));
    let before = log_lines_for_tests().len();
    assert!(AccessName::parse(&card.access_as(my_pid())).is_some());
    assert!(reaches(&card, &r), "the request's look did not renew");
    let lines = log_lines_for_tests();
    let new = &lines[before..];
    assert!(
        new.iter()
            .any(|l| l.contains("lease on the audio path ran out")),
        "{new:?}"
    );
    assert!(new.iter().any(|l| l.contains("1 held")), "{new:?}");
    card.stop_io();
    drop(card);
    drop(clock);
}

#[test]
fn sound_starting_after_a_long_silence_loses_nothing() {
    // One user, nobody else: the card sat idle with no look for 29 s (a
    // ticker the system kept asleep), then a program starts playing.
    let _turn = serial();
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    std::thread::sleep(Duration::from_millis(50));
    clock.set(t0 + (29.0 * tps) as u64);
    // The look StartIO asks for cannot answer in time: the first cycle
    // rests on the lease alone.
    let _unblock = NoBlock;
    set_console_lookup_block_for_tests(Some(Duration::from_millis(500)));
    card.start_io();
    assert!(reaches(&card, &r), "the first cycle of playback was held");
    card.stop_io();
    drop(card);
    drop(clock);
}

/// Lets the ticker go on when dropped.
struct Unstall;
impl Drop for Unstall {
    fn drop(&mut self) {
        stall_ticker_for_tests(false);
    }
}

#[test]
fn a_request_that_sees_another_uid_closes_the_audio_path_at_once() {
    let _turn = serial();
    let _unstall = Unstall;
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    card.start_io();
    assert!(reaches(&card, &r), "no audio from the grant");
    // The ticker runs but neither looks nor rotates: only the request's
    // own look can close the audio path.
    stall_ticker_for_tests(true);
    std::thread::sleep(Duration::from_millis(20));
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    assert!(card.access_as(my_pid()).is_empty());
    assert!(!r.revoked(), "the stalled ticker rotated");
    assert!(
        !reaches(&card, &r),
        "audio passed after a request saw another uid"
    );
    let mut heard = vec![1.0f32; 1024];
    card.io(OP_READ_INPUT, 0.0, &mut heard);
    assert!(heard.iter().all(|&x| x == 0.0), "input passed");
    stall_ticker_for_tests(false);
    card.stop_io();
    drop(card);
}

#[test]
fn unknown_answers_with_no_ticker_leave_only_the_lease() {
    let _turn = serial();
    let _spawns = Spawns;
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    let tps = host_ticks_per_second();
    let at = |s: f64| t0 + (s * tps) as u64;
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    let m = card.shared();
    let r = m.region();
    card.start_io();
    // Requests get unknown answers: no news.
    set_console_uid_for_tests(Some(None));
    clock.set(at(0.5));
    let _ = card.access_as(my_pid());
    assert!(!r.revoked());
    clock.set(at(1.6));
    let _ = card.access_as(my_pid());
    assert!(!r.revoked());
    assert!(reaches(&card, &r), "closed 1.1 s after an unknown answer");
    clock.set(at(29.9));
    assert!(reaches(&card, &r), "closed before the lease");
    clock.set(at(30.1));
    assert!(!reaches(&card, &r), "audio passed the lease");
    card.stop_io();
    drop(card);
    drop(clock);
}

/// Whether shared memory called `name` can be opened.
fn opens(name: &str) -> bool {
    let c = CString::new(name).unwrap();
    unsafe {
        let fd = libc::shm_open(c.as_ptr(), libc::O_RDONLY, 0);
        if fd >= 0 {
            libc::close(fd);
        }
        fd >= 0
    }
}

#[test]
fn a_core_audio_restart_withdraws_and_removes_the_memory_left_behind() {
    let _turn = serial();
    let card = Card::start();
    let old_name = card.name();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    // The plug-in's process ends with nothing withdrawn or unlinked; Core
    // Audio starts it again.
    forget_state_for_tests();
    assert!(!r.revoked());
    card.initialize_again();
    assert!(r.revoked(), "the memory left behind was not withdrawn");
    assert!(!opens(&old_name), "the name left behind was not removed");
    let new_name = card.access_as(my_pid());
    assert!(AccessName::parse(&new_name).is_some() || new_name.starts_with('/'));
    assert_ne!(new_name, old_name);
    assert!(opens(&new_name));
    drop(old);
    drop(card);
}

#[test]
fn after_a_core_audio_restart_the_engine_finds_the_card_again() {
    let _turn = serial();
    let card = Card::start();
    let at = &card as *const Card as usize;
    // The engine asks for the name as it asks Core Audio (pdAc).
    let ask: anyway_card::Ask = std::sync::Arc::new(move || {
        // SAFETY: the card outlives the engine (dropped first below).
        let name = unsafe { &*(at as *const Card) }.access_as(my_pid());
        (!name.is_empty()).then_some(name)
    });
    let mut engine =
        anyway_card::Card::own_asking(ask, my_pid() as u32).expect("the engine attached");
    card.start_io();
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 0.0, &mut buf);
    let mut out = vec![0.0f32; 1024];
    assert!(
        matches!(engine.read_output(0, &mut out), Ok(n) if n > 0),
        "no audio before"
    );
    // Core Audio restarts under the running engine.
    forget_state_for_tests();
    card.initialize_again();
    card.start_io();
    // The engine sees its memory is dead, asks again and hears the card.
    assert!(
        engine.read_output(0, &mut out).is_err(),
        "the engine still reads the memory left behind"
    );
    engine
        .reattach()
        .expect("the engine did not find the card again");
    let mut buf = ramp(512);
    card.io(OP_WRITE_MIX, 0.0, &mut buf);
    let got = engine.read_output(0, &mut out);
    assert!(
        matches!(got, Ok(n) if n > 0),
        "no audio after the restart: {got:?}"
    );
    card.stop_io();
    drop(engine);
    drop(card);
}

#[test]
fn the_uninstaller_removes_what_the_plug_in_left() {
    let _turn = serial();
    let card = Card::start();
    let old_name = card.name();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    // The plug-in is gone (removed, then Core Audio restarted).
    forget_state_for_tests();
    let held = legacy_name();
    assert!(opens(&held));
    let me = unsafe { libc::geteuid() };
    let removed = anyway_card::remove_left_memory_at(&held, me, |_| true).unwrap();
    assert!(removed, "nothing was found to remove");
    assert!(r.revoked());
    assert!(!opens(&old_name));
    assert!(!opens(&held));
    drop(old);
    drop(card);
}

#[test]
fn unknown_answers_close_nothing_before_the_lease() {
    let _turn = serial();
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    card.start_io();
    ticker_wakes(2);
    // configd answers nothing known for 2 s, every wake looking.
    set_console_uid_for_tests(Some(None));
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(2) {
        assert!(!r.revoked(), "rotated on unknown answers");
        assert!(reaches(&card, &r), "held on unknown answers");
        std::thread::sleep(Duration::from_millis(20));
    }
    card.stop_io();
    drop(old);
    drop(card);
}

#[test]
fn the_login_window_at_the_screen_closes_the_card_at_once() {
    let _turn = serial();
    let _spawns = Spawns;
    // No ticker: only the request's own look can close it.
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    card.start_io();
    assert!(reaches(&card, &r));
    // configd answers the login window (uid 0): a departure, not no news.
    set_console_uid_for_tests(Some(Some(0)));
    assert!(card.access_as(my_pid()).is_empty());
    assert!(r.revoked(), "the login window did not rotate the memory");
    let mut heard = vec![1.0f32; 1024];
    card.io(OP_READ_INPUT, 0.0, &mut heard);
    assert!(heard.iter().all(|&x| x == 0.0));
    card.stop_io();
    drop(old);
    drop(card);
    drop(clock);
}

#[test]
fn a_name_that_cannot_be_recorded_says_route_must_be_restarted() {
    let _turn = serial();
    let _spawns = Spawns;
    // No ticker: the request's own look rotates.
    let t0 = now_ticks();
    let clock = FakeClock::at(t0, Duration::from_secs(3_600));
    refuse_ticker_spawn_for_tests();
    let card = Card::start();
    let old = card.shared();
    let r = unsafe { Region::from_init(old.ptr) };
    card.start_io();
    assert!(reaches(&card, &r));
    // The object holding the old fixed name is gone, so the next memory's
    // name cannot be recorded there.
    drop(Unlink(legacy_name()));
    let before = log_lines_for_tests().len();
    set_console_uid_for_tests(Some(Some(my_uid() + 1)));
    assert!(card.access_as(my_pid()).is_empty());
    assert!(r.revoked(), "did not rotate");
    let lines = log_lines_for_tests()[before..].to_vec();
    assert!(
        lines.iter().any(|l| l.contains("could not record")
            && l.contains("it is not there")
            && l.contains("after a Core Audio restart, Route must be restarted")),
        "{lines:?}"
    );
    card.stop_io();
    drop(old);
    drop(card);
    drop(clock);
}

#[test]
fn the_bundle_version_is_the_plug_ins() {
    let plist = include_str!("../../Info.plist");
    let want = format!(
        "<key>CFBundleShortVersionString</key><string>{}</string>",
        env!("CARGO_PKG_VERSION")
    );
    assert!(plist.contains(&want), "Info.plist does not say {want}");
}
