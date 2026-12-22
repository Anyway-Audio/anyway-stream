// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The C layouts from CoreAudio/AudioServerPlugIn.h that the plug-in and its
//! tests share, and the few CoreFoundation and Mach calls they need.
use anyway_card_layout::names::MAX_TEXT_UNITS;
use libc::{c_char, c_int};
use std::ffi::{c_void, CStr, CString};

pub type OSStatus = i32;
pub type Bool = u8;
pub type Drv = *mut c_void;
pub type Host = *const HostInterface;

/// A four-character code as Core Audio spells it.
pub const fn fcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

/// AudioObjectPropertyAddress.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Addr {
    pub sel: u32,
    pub scope: u32,
    pub elem: u32,
}

/// CFUUIDBytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UuidBytes(pub [u8; 16]);

/// kAudioServerPlugInTypeUUID.
pub const TYPE_UUID: UuidBytes = UuidBytes([
    0x44, 0x3A, 0xBA, 0xB8, 0xE7, 0xB3, 0x49, 0x1A, 0xB9, 0x85, 0xBE, 0xB9, 0x18, 0x70, 0x30, 0xDB,
]);
/// kAudioServerPlugInDriverInterfaceUUID.
pub const DRIVER_IID: UuidBytes = UuidBytes([
    0xEE, 0xA5, 0x77, 0x3D, 0xCC, 0x43, 0x49, 0xF1, 0x8E, 0x00, 0x8F, 0x96, 0xE7, 0xD2, 0x3B, 0x17,
]);
/// IUnknownUUID.
pub const IUNKNOWN_IID: UuidBytes =
    UuidBytes([0, 0, 0, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46]);

/// AudioTimeStamp.
#[repr(C)]
pub struct TimeStamp {
    pub sample: f64,
    pub host: u64,
    pub rate: f64,
    pub word: u64,
    pub smpte: [u8; 24],
    pub flags: u32,
    pub reserved: u32,
}

/// AudioServerPlugInIOCycleInfo.
#[repr(C)]
pub struct CycleInfo {
    pub counter: u64,
    pub nominal: u32,
    pub current: TimeStamp,
    pub input: TimeStamp,
    pub output: TimeStamp,
    pub main_tpf: f64,
    pub dev_tpf: f64,
}

const _: () = assert!(std::mem::size_of::<TimeStamp>() == 64);
const _: () = assert!(std::mem::size_of::<CycleInfo>() == 224);
const _: () = assert!(std::mem::size_of::<Interface>() == 184);
const _: () = assert!(std::mem::size_of::<HostInterface>() == 40);

type A = *const Addr;
type V = *const c_void;

/// AudioServerPlugInDriverInterface.
#[repr(C)]
pub struct Interface {
    pub reserved: *mut c_void,
    pub query: unsafe extern "C" fn(Drv, UuidBytes, *mut *mut c_void) -> i32,
    pub addref: unsafe extern "C" fn(Drv) -> u32,
    pub release: unsafe extern "C" fn(Drv) -> u32,
    pub initialize: unsafe extern "C" fn(Drv, Host) -> OSStatus,
    pub create_device: unsafe extern "C" fn(Drv, V, V, *mut u32) -> OSStatus,
    pub destroy_device: unsafe extern "C" fn(Drv, u32) -> OSStatus,
    pub add_client: unsafe extern "C" fn(Drv, u32, V) -> OSStatus,
    pub remove_client: unsafe extern "C" fn(Drv, u32, V) -> OSStatus,
    pub perform_change: unsafe extern "C" fn(Drv, u32, u64, *mut c_void) -> OSStatus,
    pub abort_change: unsafe extern "C" fn(Drv, u32, u64, *mut c_void) -> OSStatus,
    pub has_property: unsafe extern "C" fn(Drv, u32, i32, A) -> Bool,
    pub is_settable: unsafe extern "C" fn(Drv, u32, i32, A, *mut Bool) -> OSStatus,
    pub get_size: unsafe extern "C" fn(Drv, u32, i32, A, u32, V, *mut u32) -> OSStatus,
    pub get_data:
        unsafe extern "C" fn(Drv, u32, i32, A, u32, V, u32, *mut u32, *mut c_void) -> OSStatus,
    pub set_data: unsafe extern "C" fn(Drv, u32, i32, A, u32, V, u32, V) -> OSStatus,
    pub start_io: unsafe extern "C" fn(Drv, u32, u32) -> OSStatus,
    pub stop_io: unsafe extern "C" fn(Drv, u32, u32) -> OSStatus,
    pub get_zero: unsafe extern "C" fn(Drv, u32, u32, *mut f64, *mut u64, *mut u64) -> OSStatus,
    pub will_do: unsafe extern "C" fn(Drv, u32, u32, u32, *mut Bool, *mut Bool) -> OSStatus,
    pub begin_io: unsafe extern "C" fn(Drv, u32, u32, u32, u32, *const CycleInfo) -> OSStatus,
    pub do_io: unsafe extern "C" fn(
        Drv,
        u32,
        u32,
        u32,
        u32,
        u32,
        *const CycleInfo,
        *mut c_void,
        *mut c_void,
    ) -> OSStatus,
    pub end_io: unsafe extern "C" fn(Drv, u32, u32, u32, u32, *const CycleInfo) -> OSStatus,
}
unsafe impl Sync for Interface {}

/// AudioServerPlugInHostInterface: what Core Audio hands the plug-in at Initialize.
#[repr(C)]
pub struct HostInterface {
    pub properties_changed: unsafe extern "C" fn(Host, u32, u32, A) -> OSStatus,
    /// The key is a CFString; the value comes back as a CFPropertyList the caller releases.
    pub copy_from_storage: unsafe extern "C" fn(Host, V, *mut V) -> OSStatus,
    pub write_to_storage: unsafe extern "C" fn(Host, V, V) -> OSStatus,
    pub delete_from_storage: unsafe extern "C" fn(Host, V) -> OSStatus,
    pub request_device_configuration_change:
        unsafe extern "C" fn(Host, u32, u64, *mut c_void) -> OSStatus,
}

/// kAudioServerPlugInIOOperationReadInput.
pub const OP_READ_INPUT: u32 = fcc(b"read");
/// kAudioServerPlugInIOOperationWriteMix.
pub const OP_WRITE_MIX: u32 = fcc(b"rite");

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub fn CFStringCreateWithCString(alloc: V, s: *const c_char, enc: u32) -> V;
    pub fn CFStringGetCString(s: V, buf: *mut c_char, size: isize, enc: u32) -> Bool;
    pub fn CFRelease(p: V);
    pub fn CFGetTypeID(p: V) -> usize;
    pub fn CFStringGetTypeID() -> usize;
    pub fn CFStringGetLength(s: V) -> isize;
    pub fn CFStringGetMaximumSizeForEncoding(length: isize, enc: u32) -> isize;
    pub fn CFUUIDGetUUIDBytes(u: V) -> UuidBytes;
    pub fn CFUUIDCreateFromUUIDBytes(alloc: V, b: UuidBytes) -> V;
    pub fn CFDataCreate(alloc: V, bytes: *const u8, len: isize) -> V;
    pub fn CFDataGetTypeID() -> usize;
    pub fn CFDataGetLength(d: V) -> isize;
    pub fn CFDataGetBytePtr(d: V) -> *const u8;
}
const UTF8: u32 = 0x0800_0100;

/// A new CFString the caller owns.
pub unsafe fn cfstr(s: &str) -> V {
    let c = CString::new(s.replace('\0', " ")).unwrap();
    CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8)
}

/// A new CFData of `bytes` the caller owns (null if CF cannot make it).
pub unsafe fn cfdata(bytes: &[u8]) -> V {
    CFDataCreate(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize)
}

/// The bytes of `p` if it is a CFData of at most `most` bytes (None for
/// null, any other type, or a longer one); does not release it. For values
/// from outside, which may be any CF type and any size.
pub unsafe fn data_of(p: V, most: usize) -> Option<Vec<u8>> {
    if p.is_null() || CFGetTypeID(p) != CFDataGetTypeID() {
        return None;
    }
    let n = usize::try_from(CFDataGetLength(p))
        .ok()
        .filter(|&n| n <= most)?;
    if n == 0 {
        return Some(Vec::new());
    }
    let b = CFDataGetBytePtr(p);
    (!b.is_null()).then(|| std::slice::from_raw_parts(b, n).to_vec())
}

/// The text of `p` if it is a CFString (None for null or anything else); does
/// not release it. For values from outside, which may be any CF type.
pub unsafe fn text_of(p: V) -> Option<String> {
    (!p.is_null() && CFGetTypeID(p) == CFStringGetTypeID()).then(|| from_cfstr(p))
}

/// The text of a CFString (empty for null or unreadable); does not release it.
pub unsafe fn from_cfstr(p: V) -> String {
    if p.is_null() {
        return String::new();
    }
    // Refused before anything is allocated: a value from outside may be any size.
    if CFStringGetLength(p) > MAX_TEXT_UNITS as isize {
        return String::new();
    }
    // Room for any text up to that: the channel names run to tens of kilobytes.
    let most = CFStringGetMaximumSizeForEncoding(CFStringGetLength(p), UTF8);
    if most < 0 {
        return String::new();
    }
    let mut buf = vec![0 as c_char; most as usize + 1];
    if CFStringGetCString(p, buf.as_mut_ptr(), buf.len() as isize, UTF8) == 0 {
        return String::new();
    }
    CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
}

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}
extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
}

/// Host clock ticks in one second.
pub fn host_ticks_per_second() -> f64 {
    let mut tb = Timebase { numer: 0, denom: 0 };
    unsafe { mach_timebase_info(&mut tb) };
    1e9 * tb.denom as f64 / tb.numer as f64
}

/// The host clock now, in ticks.
pub fn now_ticks() -> u64 {
    unsafe { mach_absolute_time() }
}
