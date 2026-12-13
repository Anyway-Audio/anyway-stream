// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Talks to the installed card through Core Audio: is it there, change its
//! channel counts, read what the plug-in says it is doing.
//!
//! Each call finds the card by its UID and gets or sets one text property of
//! the device. Changing the channels makes Core Audio stop the card's IO,
//! apply the counts and start it again; an owner then sees `Reconfigured`.
//! Not for a real-time thread.

use paradiso_card_layout::{valid_channels, MAX_CHANNELS, MIN_CHANNELS};
use std::ffi::{c_char, c_void, CStr, CString};

/// The card's device UID.
pub const DEVICE_UID: &str = "ParadisoCard_UID";

/// Why a control call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlError {
    /// Core Audio lists no device with the card's UID.
    NotInstalled,
    /// A channel count outside 2 to 256; Core Audio was not asked.
    BadChannels { inputs: u32, outputs: u32 },
    /// Core Audio answered with this OSStatus.
    CoreAudio(i32),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ControlError::NotInstalled => {
                f.write_str("The Paradiso sound card is not installed (run macos-driver/install.sh).")
            }
            ControlError::BadChannels { inputs, outputs } => write!(
                f,
                "{inputs} in and {outputs} out: each count must be {MIN_CHANNELS} to {MAX_CHANNELS}."
            ),
            ControlError::CoreAudio(st) => write!(f, "Core Audio refused: {}", status_text(*st)),
        }
    }
}

impl std::error::Error for ControlError {}

/// An OSStatus as Core Audio's four-character code when it is one, else the number.
pub(crate) fn status_text(st: i32) -> String {
    let b = (st as u32).to_be_bytes();
    if b.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
        format!("'{}' ({st})", String::from_utf8_lossy(&b))
    } else {
        st.to_string()
    }
}

/// The text the card's channel property takes: "in,out".
pub(crate) fn channels_text(inputs: u32, outputs: u32) -> Result<String, ControlError> {
    if !(valid_channels(inputs) && valid_channels(outputs)) {
        return Err(ControlError::BadChannels { inputs, outputs });
    }
    Ok(format!("{inputs},{outputs}"))
}

/// True when Core Audio lists the card.
pub fn installed() -> bool {
    device().is_ok()
}

/// Asks the card for `inputs` and `outputs` channels (each 2 to 256).
/// Counts out of range are refused here, before Core Audio is asked. The
/// change happens a moment later, once Core Audio lets the card stop.
pub fn set_channels(inputs: u32, outputs: u32) -> Result<(), ControlError> {
    let text = channels_text(inputs, outputs)?;
    let dev = device()?;
    unsafe { set_text(dev, SEL_CHANNELS, &text) }
}

/// What the plug-in says it is doing ("ready", or why it is not sharing).
pub fn plugin_status() -> Result<String, ControlError> {
    let dev = device()?;
    unsafe { get_text(dev, SEL_STATUS) }
}

// ---- Core Audio and Core Foundation, as few calls as the job needs ---------

const fn fcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const SYSTEM_OBJECT: u32 = 1;
const GLOBAL: u32 = fcc(b"glob");
/// kAudioHardwarePropertyTranslateUIDToDevice.
const SEL_DEVICE_FOR_UID: u32 = fcc(b"uidd");
const SEL_CHANNELS: u32 = fcc(b"pdCh");
const SEL_STATUS: u32 = fcc(b"pdSt");
const UTF8: u32 = 0x0800_0100;

/// AudioObjectPropertyAddress.
#[repr(C)]
struct Addr {
    sel: u32,
    scope: u32,
    elem: u32,
}

type Cf = *const c_void;

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyData(
        obj: u32,
        addr: *const Addr,
        qsize: u32,
        qual: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        obj: u32,
        addr: *const Addr,
        qsize: u32,
        qual: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(alloc: Cf, s: *const c_char, enc: u32) -> Cf;
    fn CFStringGetCString(s: Cf, buf: *mut c_char, size: isize, enc: u32) -> u8;
    fn CFRelease(p: Cf);
    fn CFGetTypeID(p: Cf) -> usize;
    fn CFStringGetTypeID() -> usize;
}

/// A new CFString the caller releases, or null.
unsafe fn cfstr(s: &str) -> Cf {
    match CString::new(s) {
        Ok(c) => CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8),
        Err(_) => std::ptr::null(),
    }
}

/// The text of `p` if it is a CFString; does not release it.
unsafe fn text_of(p: Cf) -> Option<String> {
    if p.is_null() || CFGetTypeID(p) != CFStringGetTypeID() {
        return None;
    }
    let mut buf = vec![0 as c_char; 16_384];
    if CFStringGetCString(p, buf.as_mut_ptr(), buf.len() as isize, UTF8) == 0 {
        return None;
    }
    Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
}

/// The card's Core Audio object id.
fn device() -> Result<u32, ControlError> {
    unsafe {
        let uid = cfstr(DEVICE_UID);
        if uid.is_null() {
            return Err(ControlError::NotInstalled);
        }
        let a = Addr { sel: SEL_DEVICE_FOR_UID, scope: GLOBAL, elem: 0 };
        let mut dev = 0u32;
        let mut size = 4u32;
        let st = AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &a,
            std::mem::size_of::<Cf>() as u32,
            &uid as *const Cf as *const c_void,
            &mut size,
            &mut dev as *mut u32 as *mut c_void,
        );
        CFRelease(uid);
        device_from(st, dev)
    }
}

/// The answer of the UID lookup: a non-zero status is Core Audio's error;
/// a successful call that found no device (id 0) means not installed.
fn device_from(st: i32, dev: u32) -> Result<u32, ControlError> {
    if st != 0 {
        Err(ControlError::CoreAudio(st))
    } else if dev == 0 {
        Err(ControlError::NotInstalled)
    } else {
        Ok(dev)
    }
}

unsafe fn get_text(dev: u32, sel: u32) -> Result<String, ControlError> {
    let a = Addr { sel, scope: GLOBAL, elem: 0 };
    let mut p: Cf = std::ptr::null();
    let mut size = std::mem::size_of::<Cf>() as u32;
    let st = AudioObjectGetPropertyData(dev, &a, 0, std::ptr::null(), &mut size, &mut p as *mut Cf as *mut c_void);
    if st != 0 {
        return Err(ControlError::CoreAudio(st));
    }
    let text = text_of(p).unwrap_or_default();
    if !p.is_null() {
        CFRelease(p);
    }
    Ok(text)
}

unsafe fn set_text(dev: u32, sel: u32, text: &str) -> Result<(), ControlError> {
    let a = Addr { sel, scope: GLOBAL, elem: 0 };
    let value = cfstr(text);
    if value.is_null() {
        return Err(ControlError::CoreAudio(-1));
    }
    let st = AudioObjectSetPropertyData(
        dev,
        &a,
        0,
        std::ptr::null(),
        std::mem::size_of::<Cf>() as u32,
        &value as *const Cf as *const c_void,
    );
    CFRelease(value);
    if st != 0 {
        return Err(ControlError::CoreAudio(st));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_text() {
        assert_eq!(channels_text(2, 2).unwrap(), "2,2");
        assert_eq!(channels_text(256, 64).unwrap(), "256,64");
        assert_eq!(channels_text(1, 2), Err(ControlError::BadChannels { inputs: 1, outputs: 2 }));
        assert_eq!(channels_text(2, 257), Err(ControlError::BadChannels { inputs: 2, outputs: 257 }));
    }

    #[test]
    fn status_codes_read_as_four_characters() {
        assert_eq!(status_text(fcc(b"who?") as i32), "'who?' (2003332927)");
        assert_eq!(status_text(-50), "-50");
        assert_eq!(status_text(0), "0");
    }

    #[test]
    fn lookup_answers() {
        assert_eq!(device_from(0, 77), Ok(77));
        assert_eq!(device_from(0, 0), Err(ControlError::NotInstalled));
        assert_eq!(device_from(-50, 0), Err(ControlError::CoreAudio(-50)));
        assert_eq!(device_from(-50, 9), Err(ControlError::CoreAudio(-50)));
    }

    #[test]
    fn messages() {
        assert_eq!(
            ControlError::BadChannels { inputs: 0, outputs: 2 }.to_string(),
            "0 in and 2 out: each count must be 2 to 256."
        );
        assert!(ControlError::NotInstalled.to_string().contains("not installed"));
    }
}
