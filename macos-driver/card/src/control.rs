// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Talks to the installed card through Core Audio: is it there, change its
//! channel counts, read what the plug-in says it is doing.
//!
//! Each call finds the card by its UID and gets or sets one text property of
//! the device. Changing the channels makes Core Audio stop the card's IO,
//! apply the counts and start it again; an owner then sees `Reconfigured`.
//! Not for a real-time thread.

use anyway_card_layout::names::{self, parse_line, MAX_LINES, MAX_NAMED_CHANNEL, MAX_NAME_BYTES};
use anyway_card_layout::{
    unwrap_name, valid_channels, AccessName, MAX_CHANNELS, MIN_CHANNELS, NONCE_BYTES,
};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};

/// The card's device UID.
// Kept from before the rename, on purpose: Core Audio, DAWs and aggregate
// devices remember a device by this identifier, so changing it would drop
// every user's selection. It is opaque (nobody sees it) and is renamed in
// the release after the first one under the new name.
pub const DEVICE_UID: &str = "ParadisoCard_UID";

/// Why a control call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlError {
    /// Core Audio lists no device with the card's UID.
    NotInstalled,
    /// A channel count outside 2 to 256; Core Audio was not asked.
    BadChannels { inputs: u32, outputs: u32 },
    /// A channel name or number the card would refuse, or names it sent
    /// that do not read; Core Audio was not asked, or the text is shown.
    BadNames(String),
    /// The plug-in sent a version text that does not read.
    BadVersion(String),
    /// The card takes changes only from programs of the user at the Mac's
    /// screen, and this program's user is not.
    NotConsoleUser,
    /// Core Audio answered with this OSStatus.
    CoreAudio(i32),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ControlError::NotInstalled => {
                f.write_str("The Anyway Card is not installed (run macos-driver/install.sh).")
            }
            ControlError::BadChannels { inputs, outputs } => write!(
                f,
                "{inputs} in and {outputs} out: each count must be {MIN_CHANNELS} to {MAX_CHANNELS}."
            ),
            ControlError::BadNames(why) => f.write_str(why),
            ControlError::BadVersion(text) => write!(f, "the card sent a version that does not read: {text:?}"),
            ControlError::NotConsoleUser => f.write_str(
                "Another user is at the Mac's screen; only that user's programs can change the card.",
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

/// Channel names as (channel from 1, name): the inputs, then the outputs.
pub type NameLists = (Vec<(u32, String)>, Vec<(u32, String)>);

/// The text the card's names property takes: one line "i<N>=<name>" or
/// "o<N>=<name>" per entry, inputs first, channels from 1; names are trimmed
/// and an empty name clears the channel. Each line goes through the rules
/// the plug-in uses (anyway_card_layout::names), so nothing is built that
/// the card would refuse.
pub fn names_text(
    inputs: &[(u32, String)],
    outputs: &[(u32, String)],
) -> Result<String, ControlError> {
    let mut lines = Vec::new();
    for (side, list) in [('i', inputs), ('o', outputs)] {
        for (n, name) in list {
            let line = format!("{side}{n}={name}");
            let Some((_, _, name)) = parse_line(&line) else {
                return Err(ControlError::BadNames(format!(
                    "channel {n}: channels run from 1 to {MAX_NAMED_CHANNEL}, and a name is at most \
                     {MAX_NAME_BYTES} bytes on one line with no control characters."
                )));
            };
            lines.push(format!("{side}{n}={name}"));
        }
    }
    if lines.len() > MAX_LINES {
        return Err(ControlError::BadNames(format!(
            "at most {MAX_LINES} names at once."
        )));
    }
    Ok(lines.join("\n"))
}

/// The names list as (input channel, name) and (output channel, name), from
/// the card's text.
pub fn parse_names(text: &str) -> Result<NameLists, ControlError> {
    names::parse_list(text).ok_or_else(|| {
        ControlError::BadNames(format!("the card sent names that do not read: {text:?}"))
    })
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

/// Gives channels names (channels from 1; an empty name clears one). The
/// names apply at once and are kept across Core Audio restarts; Core Audio's
/// element names for the card change with them. Refused before Core Audio
/// is asked: a name over 63 bytes or with a line break, a channel outside
/// 1 to 256. Nothing to set asks nothing. A card without the names
/// property gives `CoreAudio(status)`.
pub fn set_names(inputs: &[(u32, String)], outputs: &[(u32, String)]) -> Result<(), ControlError> {
    let text = names_text(inputs, outputs)?;
    if text.is_empty() {
        return Ok(());
    }
    let dev = device()?;
    unsafe { set_text(dev, SEL_NAMES, &text) }
}

/// Takes every channel name away.
pub fn clear_names() -> Result<(), ControlError> {
    let dev = device()?;
    unsafe { set_text(dev, SEL_NAMES, "clear") }
}

/// The names the card holds, as (input channel, name) and (output channel,
/// name), in channel order. Names for channels above the current count are
/// listed too.
pub fn names() -> Result<NameLists, ControlError> {
    parse_names(&names_raw()?)
}

/// The card's names text exactly as the plug-in gives it: lines
/// "i<N>=<name>" then "o<N>=<name>", empty when there are none.
pub fn names_raw() -> Result<String, ControlError> {
    let dev = device()?;
    unsafe { get_text(dev, SEL_NAMES) }
}

/// What the plug-in says it is doing ("ready", or why it is not sharing).
pub fn plugin_status() -> Result<String, ControlError> {
    let dev = device()?;
    unsafe { get_text(dev, SEL_STATUS) }
}

/// What `pdVr` says: the plug-in's crate version and the lowest and highest
/// layout of the shared memory it serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginVersion {
    pub version: String,
    pub layouts: (u32, u32),
}

/// Reads "<version> layout <lowest>-<highest>"; None for any other text.
pub fn parse_plugin_version(text: &str) -> Option<PluginVersion> {
    let (version, layouts) = text.split_once(" layout ")?;
    let (low, high) = layouts.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if version.is_empty() || version.contains(char::is_whitespace) || !digits(low) || !digits(high)
    {
        return None;
    }
    let (low, high) = (low.parse().ok()?, high.parse().ok()?);
    (low <= high).then(|| PluginVersion {
        version: version.to_string(),
        layouts: (low, high),
    })
}

/// The plug-in's version. `Ok(None)` when the card is there and a build
/// before the property does not know it; Err when the card is not there,
/// Core Audio refuses, or the text does not read (the text is in the error).
pub fn plugin_version() -> Result<Option<PluginVersion>, ControlError> {
    let dev = device()?;
    version_from(unsafe { get_text(dev, SEL_VERSION) })
}

/// The answer of the version read: 'who?' (unknown property) is a build
/// without the property.
fn version_from(got: Result<String, ControlError>) -> Result<Option<PluginVersion>, ControlError> {
    match got {
        Ok(text) => parse_plugin_version(&text)
            .map(Some)
            .ok_or(ControlError::BadVersion(text)),
        Err(ControlError::CoreAudio(st)) if st == fcc(b"who?") as i32 => Ok(None),
        Err(e) => Err(e),
    }
}

/// Why the card's memory name was not given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccessError {
    NotInstalled,
    /// The plug-in answered, and not to this program's user: another user
    /// is at the Mac's screen (or nobody is).
    NotConsoleUser,
    /// A plug-in from before private access (no `pdAc`), serving layouts
    /// up to `layout` (0 when it does not say).
    OldPlugin {
        layout: u32,
    },
    /// The plug-in sent something that is not a padded memory name. Not shown.
    BadName,
    /// Each of [`NONCE_TRIES`] answers, padded for another request's
    /// nonce, unpadded to no name: Core Audio answered with a value meant
    /// for another request (a caching problem in Core Audio).
    AnswerNotForUs,
    /// The system's random source failed (errno).
    NoRandom(i32),
    /// Core Audio answered with this OSStatus.
    Refused(i32),
}

/// Requests made, each with a new nonce, before answers that do not
/// unpad are put down to Core Audio answering with a value meant for
/// another request.
pub(crate) const NONCE_TRIES: u32 = 3;

/// One `pdAc` request's one-time pad, sent as the qualifier. From the
/// system's random source, made for one request and dropped after it;
/// never logged or shown (`Debug` withholds it), zeroed when dropped.
pub(crate) struct Nonce([u8; NONCE_BYTES]);

impl Nonce {
    /// A new nonce from the system's random source (`getentropy`).
    pub(crate) fn fresh() -> Result<Nonce, i32> {
        let mut n = Nonce([0; NONCE_BYTES]);
        // SAFETY: NONCE_BYTES (at most getentropy's 256) writable bytes.
        let r = unsafe { libc::getentropy(n.0.as_mut_ptr() as *mut c_void, NONCE_BYTES) };
        if r != 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(n)
    }

    pub(crate) fn bytes(&self) -> &[u8; NONCE_BYTES] {
        &self.0
    }
}

impl Drop for Nonce {
    fn drop(&mut self) {
        for b in self.0.iter_mut() {
            // SAFETY: a byte of this nonce; volatile, so the zeroing stays.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

impl std::fmt::Debug for Nonce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Nonce(withheld)")
    }
}

/// What the plug-in sent for one `pdAc` request.
pub(crate) enum Answer {
    /// An empty CFData: refused (this program's user is not at the screen,
    /// or the request was not one it takes).
    Empty,
    /// A CFData of up to [`NONCE_BYTES`]: the name padded with a nonce.
    Wrapped(Vec<u8>),
    /// Anything else (another type, a longer CFData, nothing).
    Other,
}

/// The name of the card's memory, as the plug-in gives it to this
/// program's user alone (`pdAc`), padded with a nonce of this request's.
/// A secret: never log or show it.
pub(crate) fn access_name() -> Result<AccessName, AccessError> {
    let dev = device().map_err(|e| match e {
        ControlError::NotInstalled => AccessError::NotInstalled,
        ControlError::CoreAudio(st) => AccessError::Refused(st),
        _ => AccessError::Refused(-1),
    })?;
    access_with(
        |nonce| unsafe { ask_wrapped(dev, nonce) },
        || plugin_version().ok().flatten().map(|v| v.layouts.1),
    )
}

/// Asks (`ask`) with a new nonce each time, and unpads the answer with
/// that request's own nonce, checking it is a well-formed name before
/// anything is opened. An answer that does not unpad was meant for another
/// request: asked again, up to [`NONCE_TRIES`] in all, then
/// `AnswerNotForUs` (said once on stderr, so a Core Audio cache shows).
/// An empty answer or 'nope' is a refusal; 'who?' (no such property) is an
/// older plug-in, whose highest layout `old_layout` reads.
fn access_with(
    mut ask: impl FnMut(&Nonce) -> Result<Answer, ControlError>,
    old_layout: impl FnOnce() -> Option<u32>,
) -> Result<AccessName, AccessError> {
    let mut old_layout = Some(old_layout);
    for _ in 0..NONCE_TRIES {
        let nonce = Nonce::fresh().map_err(AccessError::NoRandom)?;
        let failed = match ask(&nonce) {
            Ok(Answer::Wrapped(padded)) => match unwrap_name(&padded, nonce.bytes()) {
                Some(name) => return Ok(name),
                // Padded for another request's nonce: ask again, anew.
                None => continue,
            },
            Ok(Answer::Empty) => AccessError::NotConsoleUser,
            Ok(Answer::Other) => AccessError::BadName,
            Err(ControlError::CoreAudio(st)) if st == fcc(b"nope") as i32 => {
                AccessError::NotConsoleUser
            }
            Err(ControlError::CoreAudio(st)) if st == fcc(b"who?") as i32 => {
                AccessError::OldPlugin {
                    layout: old_layout.take().and_then(|f| f()).unwrap_or(0),
                }
            }
            Err(ControlError::NotInstalled) => AccessError::NotInstalled,
            Err(ControlError::CoreAudio(st)) => AccessError::Refused(st),
            Err(_) => AccessError::Refused(-1),
        };
        return Err(failed);
    }
    tell_not_for_us();
    Err(AccessError::AnswerNotForUs)
}

/// Whether Core Audio's answers meant for other requests were already
/// reported in this process.
static TOLD_NOT_FOR_US: AtomicBool = AtomicBool::new(false);

/// Says once per process that Core Audio answered with values meant for
/// other requests; true the first time.
fn tell_not_for_us() -> bool {
    let first = !TOLD_NOT_FOR_US.swap(true, Ordering::Relaxed);
    if first {
        eprintln!(
            "anyway-card: Core Audio answered {NONCE_TRIES} requests for the card's memory with \
             values meant for other requests (a Core Audio caching problem); nothing was opened."
        );
    }
    first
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
const SEL_NAMES: u32 = fcc(b"pdNm");
const SEL_VERSION: u32 = fcc(b"pdVr");
const SEL_ACCESS: u32 = fcc(b"pdAc");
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
    fn CFStringGetLength(s: Cf) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, enc: u32) -> isize;
    fn CFDataCreate(alloc: Cf, bytes: *const u8, len: isize) -> Cf;
    fn CFDataGetTypeID() -> usize;
    fn CFDataGetLength(d: Cf) -> isize;
    fn CFDataGetBytePtr(d: Cf) -> *const u8;
}

/// A new CFString the caller releases, or null.
unsafe fn cfstr(s: &str) -> Cf {
    match CString::new(s) {
        Ok(c) => CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8),
        Err(_) => std::ptr::null(),
    }
}

/// The bytes to read a CFString of `units` UTF-16 units into, given Core
/// Audio's largest UTF-8 size for it (`most`), with its terminating zero.
/// None for a string longer than any the card gives (the names run to tens
/// of kilobytes, under [`names::MAX_TEXT_UNITS`]) or a size that cannot be
/// right, so no answer sizes an allocation without bound.
fn text_room(units: isize, most: isize) -> Option<usize> {
    // UTF-8 takes at most three bytes for a UTF-16 unit.
    let most_ever = 3 * names::MAX_TEXT_UNITS;
    if units < 0 || units as usize > names::MAX_TEXT_UNITS || most < 0 || most as usize > most_ever
    {
        return None;
    }
    Some(most as usize + 1)
}

/// The text of `p` if it is a CFString; does not release it.
unsafe fn text_of(p: Cf) -> Option<String> {
    if p.is_null() || CFGetTypeID(p) != CFStringGetTypeID() {
        return None;
    }
    let units = CFStringGetLength(p);
    let room = text_room(units, CFStringGetMaximumSizeForEncoding(units, UTF8))?;
    let mut buf = vec![0 as c_char; room];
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
        let a = Addr {
            sel: SEL_DEVICE_FOR_UID,
            scope: GLOBAL,
            elem: 0,
        };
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
    let a = Addr {
        sel,
        scope: GLOBAL,
        elem: 0,
    };
    let mut p: Cf = std::ptr::null();
    let mut size = std::mem::size_of::<Cf>() as u32;
    let st = AudioObjectGetPropertyData(
        dev,
        &a,
        0,
        std::ptr::null(),
        &mut size,
        &mut p as *mut Cf as *mut c_void,
    );
    if st != 0 {
        return Err(ControlError::CoreAudio(st));
    }
    let text = text_of(p).unwrap_or_default();
    if !p.is_null() {
        CFRelease(p);
    }
    Ok(text)
}

/// One `pdAc` request with `nonce` as its qualifier (a CFData; the
/// property is declared a property list both ways).
unsafe fn ask_wrapped(dev: u32, nonce: &Nonce) -> Result<Answer, ControlError> {
    let a = Addr {
        sel: SEL_ACCESS,
        scope: GLOBAL,
        elem: 0,
    };
    let q = CFDataCreate(
        std::ptr::null(),
        nonce.bytes().as_ptr(),
        NONCE_BYTES as isize,
    );
    if q.is_null() {
        return Err(ControlError::CoreAudio(-1));
    }
    let mut p: Cf = std::ptr::null();
    let mut size = std::mem::size_of::<Cf>() as u32;
    let st = AudioObjectGetPropertyData(
        dev,
        &a,
        std::mem::size_of::<Cf>() as u32,
        &q as *const Cf as *const c_void,
        &mut size,
        &mut p as *mut Cf as *mut c_void,
    );
    CFRelease(q);
    let answer = if st == 0 {
        Ok(answer_of(p))
    } else {
        Err(ControlError::CoreAudio(st))
    };
    if !p.is_null() {
        CFRelease(p);
    }
    answer
}

/// What a `pdAc` answer is; does not release it.
unsafe fn answer_of(p: Cf) -> Answer {
    if p.is_null() || CFGetTypeID(p) != CFDataGetTypeID() {
        return Answer::Other;
    }
    let len = CFDataGetLength(p);
    let bytes = CFDataGetBytePtr(p);
    match usize::try_from(len) {
        Ok(0) => Answer::Empty,
        Ok(n) if n <= NONCE_BYTES && !bytes.is_null() => {
            Answer::Wrapped(std::slice::from_raw_parts(bytes, n).to_vec())
        }
        _ => Answer::Other,
    }
}

unsafe fn set_text(dev: u32, sel: u32, text: &str) -> Result<(), ControlError> {
    let a = Addr {
        sel,
        scope: GLOBAL,
        elem: 0,
    };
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
    set_result(st)
}

/// What a set's status means: '!hog' (kAudioDevicePermissionsError) is the
/// card refusing a program not of the user at the screen.
fn set_result(st: i32) -> Result<(), ControlError> {
    match st {
        0 => Ok(()),
        st if st == fcc(b"!hog") as i32 => Err(ControlError::NotConsoleUser),
        st => Err(ControlError::CoreAudio(st)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_read_only_into_room_of_a_bounded_size() {
        assert_eq!(text_room(0, 0), Some(1));
        assert_eq!(text_room(10, 30), Some(31));
        let most = names::MAX_TEXT_UNITS as isize;
        assert_eq!(text_room(most, 3 * most), Some(3 * most as usize + 1));
        // Longer than any text the card has, or sizes that cannot be right.
        assert_eq!(text_room(most + 1, 3 * most + 3), None);
        assert_eq!(text_room(10, -1), None);
        assert_eq!(text_room(-1, 0), None);
        assert_eq!(text_room(10, isize::MAX), None);
    }

    #[test]
    fn a_version_text_parses() {
        assert_eq!(
            parse_plugin_version("0.1.0-alpha.2 layout 1-1"),
            Some(PluginVersion {
                version: "0.1.0-alpha.2".into(),
                layouts: (1, 1)
            })
        );
        assert_eq!(
            parse_plugin_version("1.0 layout 2-5").map(|v| v.layouts),
            Some((2, 5))
        );
    }

    #[test]
    fn a_version_text_that_is_not_one_is_refused() {
        for bad in [
            "",
            "1.0",
            "1.0 layout 2-1",
            "1.0 layout a-b",
            "1.0 layout 1",
            " layout 1-1",
        ] {
            assert_eq!(parse_plugin_version(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_version_read_tells_missing_from_absent_from_present() {
        let who = ControlError::CoreAudio(fcc(b"who?") as i32);
        assert_eq!(version_from(Err(who)), Ok(None));
        assert_eq!(
            version_from(Err(ControlError::NotInstalled)),
            Err(ControlError::NotInstalled)
        );
        assert_eq!(
            version_from(Err(ControlError::CoreAudio(-1))),
            Err(ControlError::CoreAudio(-1))
        );
        assert_eq!(
            version_from(Ok("2.0 layout 1-3".into())),
            Ok(Some(PluginVersion {
                version: "2.0".into(),
                layouts: (1, 3)
            }))
        );
        assert_eq!(
            version_from(Ok("junk".into())),
            Err(ControlError::BadVersion("junk".into()))
        );
    }

    fn real() -> AccessName {
        AccessName::from_random([7; 12])
    }

    /// The answer the plug-in gives this request.
    fn padded_for(n: &Nonce) -> Answer {
        Answer::Wrapped(
            anyway_card_layout::wrap_name(real().as_str().as_bytes(), n.bytes()).unwrap(),
        )
    }

    /// An answer padded for some other request's nonce, as a cache would give.
    fn stale() -> Answer {
        Answer::Wrapped(
            anyway_card_layout::wrap_name(real().as_str().as_bytes(), &[0x33; NONCE_BYTES])
                .unwrap(),
        )
    }

    #[test]
    fn the_answer_unpads_with_this_requests_nonce() {
        let mut asked = 0;
        let got = access_with(
            |n| {
                asked += 1;
                Ok(padded_for(n))
            },
            || None,
        );
        assert_eq!(got, Ok(real()));
        assert_eq!(asked, 1);
    }

    #[test]
    fn an_answer_meant_for_another_request_is_asked_again_with_a_new_nonce() {
        let mut seen: Vec<[u8; NONCE_BYTES]> = Vec::new();
        let got = access_with(
            |n| {
                seen.push(*n.bytes());
                Ok(if seen.len() < 3 {
                    stale()
                } else {
                    padded_for(n)
                })
            },
            || None,
        );
        assert_eq!(got, Ok(real()));
        assert_eq!(seen.len(), 3);
        let distinct: std::collections::HashSet<_> = seen.iter().collect();
        assert_eq!(distinct.len(), 3, "a nonce was used twice");
    }

    #[test]
    fn answers_that_never_unpad_are_put_down_to_core_audio_and_told_once() {
        for garbage in [
            stale as fn() -> Answer,
            || Answer::Wrapped(vec![0; 29]),
            || Answer::Wrapped(vec![0xff; 5]),
        ] {
            let mut seen: Vec<[u8; NONCE_BYTES]> = Vec::new();
            let got = access_with(
                |n| {
                    seen.push(*n.bytes());
                    Ok(garbage())
                },
                || None,
            );
            assert_eq!(got, Err(AccessError::AnswerNotForUs));
            assert_eq!(seen.len(), NONCE_TRIES as usize);
            let distinct: std::collections::HashSet<_> = seen.iter().collect();
            assert_eq!(distinct.len(), seen.len());
        }
        // Said once in this process, not at every failure.
        assert!(TOLD_NOT_FOR_US.load(Ordering::Relaxed));
        assert!(!tell_not_for_us());
    }

    #[test]
    fn a_refusal_or_an_error_is_not_asked_again() {
        let once = |answer: fn() -> Result<Answer, ControlError>, layout: Option<u32>| {
            let mut asked = 0;
            let got = access_with(
                |_| {
                    asked += 1;
                    answer()
                },
                || layout,
            );
            assert_eq!(asked, 1);
            got
        };
        assert_eq!(
            once(|| Ok(Answer::Empty), None),
            Err(AccessError::NotConsoleUser)
        );
        assert_eq!(once(|| Ok(Answer::Other), None), Err(AccessError::BadName));
        assert_eq!(
            once(|| Err(ControlError::CoreAudio(fcc(b"nope") as i32)), None),
            Err(AccessError::NotConsoleUser)
        );
        assert_eq!(
            once(
                || Err(ControlError::CoreAudio(fcc(b"who?") as i32)),
                Some(2)
            ),
            Err(AccessError::OldPlugin { layout: 2 })
        );
        assert_eq!(
            once(|| Err(ControlError::CoreAudio(fcc(b"who?") as i32)), None),
            Err(AccessError::OldPlugin { layout: 0 })
        );
        assert_eq!(
            once(|| Err(ControlError::NotInstalled), None),
            Err(AccessError::NotInstalled)
        );
        assert_eq!(
            once(|| Err(ControlError::CoreAudio(-50)), None),
            Err(AccessError::Refused(-50))
        );
    }

    #[test]
    fn nonces_are_fresh_and_never_shown() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1_000 {
            let n = Nonce::fresh().unwrap();
            assert_ne!(n.bytes(), &[0; NONCE_BYTES]);
            assert!(seen.insert(*n.bytes()), "a nonce came twice");
            let shown = format!("{n:?} {:?} {n:#?}", Some(&n));
            assert_eq!(
                shown,
                "Nonce(withheld) Some(Nonce(withheld)) Nonce(withheld)"
            );
        }
    }

    #[test]
    fn a_set_refused_to_another_user_says_so() {
        assert_eq!(set_result(0), Ok(()));
        assert_eq!(
            set_result(fcc(b"!hog") as i32),
            Err(ControlError::NotConsoleUser)
        );
        assert_eq!(set_result(-50), Err(ControlError::CoreAudio(-50)));
        assert!(ControlError::NotConsoleUser
            .to_string()
            .contains("Another user is at the Mac's screen"));
    }

    #[test]
    fn channel_text() {
        assert_eq!(channels_text(2, 2).unwrap(), "2,2");
        assert_eq!(channels_text(256, 64).unwrap(), "256,64");
        assert_eq!(
            channels_text(1, 2),
            Err(ControlError::BadChannels {
                inputs: 1,
                outputs: 2
            })
        );
        assert_eq!(
            channels_text(2, 257),
            Err(ControlError::BadChannels {
                inputs: 2,
                outputs: 257
            })
        );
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

    fn pairs(v: &[(u32, &str)]) -> Vec<(u32, String)> {
        v.iter().map(|(n, t)| (*n, t.to_string())).collect()
    }

    #[test]
    fn names_text_lists_inputs_then_outputs() {
        let t = names_text(
            &pairs(&[(1, "L"), (2, " R ")]),
            &pairs(&[(1, "Main"), (3, "")]),
        )
        .unwrap();
        assert_eq!(t, "i1=L\ni2=R\no1=Main\no3=");
        assert_eq!(names_text(&[], &[]).unwrap(), "");
    }

    #[test]
    fn names_text_refuses_what_the_card_would() {
        let bad = |i: &[(u32, &str)], o: &[(u32, &str)]| {
            matches!(
                names_text(&pairs(i), &pairs(o)),
                Err(ControlError::BadNames(_))
            )
        };
        assert!(bad(&[(0, "x")], &[]));
        assert!(bad(&[], &[(257, "x")]));
        assert!(bad(&[(1, "two\nlines")], &[]));
        assert!(bad(&[(1, &"é".repeat(32))], &[]));
        assert!(!bad(&[(256, &format!("{}a", "é".repeat(31)))], &[]));
    }

    #[test]
    fn names_read_back_in_channel_order() {
        let (i, o) = parse_names("i1=L\ni2=R\no1=Main").unwrap();
        assert_eq!(
            (i, o),
            (pairs(&[(1, "L"), (2, "R")]), pairs(&[(1, "Main")]))
        );
        assert_eq!(parse_names("").unwrap(), (vec![], vec![]));
        // A name may hold an equals sign.
        let (i, _) = parse_names("i4=a=b").unwrap();
        assert_eq!(i, pairs(&[(4, "a=b")]));
        for bad in names::BAD.iter().filter(|t| !t.is_empty()) {
            assert!(
                matches!(parse_names(bad), Err(ControlError::BadNames(_))),
                "{bad:?}"
            );
        }
        for (good, _) in names::GOOD {
            assert!(parse_names(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn the_shared_table_goes_through_names_text_alike() {
        // A single line "i<N>=<name>" or "o<N>=<name>" is accepted here exactly when the plug-in accepts it.
        for text in names::BAD.iter().chain(names::GOOD.iter().map(|(t, _)| t)) {
            let one_line = !text.contains('\n') && *text != "clear";
            let parsed = parse_line(text);
            let as_args = parsed.as_ref().map(|(i, n, name)| {
                let pairs = vec![(*n, name.clone())];
                if *i {
                    names_text(&pairs, &[])
                } else {
                    names_text(&[], &pairs)
                }
            });
            if one_line {
                assert_eq!(
                    parsed.is_some(),
                    as_args.is_some_and(|r| r.is_ok()),
                    "{text:?}"
                );
            }
        }
        for bad in ["a\rb", "a\tb", "a\u{0}b", "a\u{7f}b", "a\nb"] {
            assert!(names_text(&pairs(&[(1, bad)]), &[]).is_err(), "{bad:?}");
        }
        let many: Vec<(u32, String)> = (0..513).map(|i| (i % 256 + 1, "x".to_string())).collect();
        assert!(names_text(&many[..257], &many[257..]).is_err());
        assert!(names_text(&many[..256], &many[257..]).is_ok());
    }

    #[test]
    fn messages() {
        assert_eq!(
            ControlError::BadChannels {
                inputs: 0,
                outputs: 2
            }
            .to_string(),
            "0 in and 2 out: each count must be 2 to 256."
        );
        assert!(ControlError::NotInstalled
            .to_string()
            .contains("not installed"));
    }
}
