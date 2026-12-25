// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The host's sound outputs, for a program that plays on several or lets a person choose:
//! [`outputs`], [`default_output`], and [`Output::open_id`](crate::Output::open_id).
//!
//! Each call asks the system. On Windows and with ALSA that opens every device for a moment, so
//! ask from a thread of your own, and not many times a second.

use std::panic::{catch_unwind, AssertUnwindSafe};

use cpal::traits::{DeviceTrait, HostTrait};

use crate::{device_name, Result};

/// The longest name [`outputs`] gives, in characters.
const NAME_LIMIT: usize = 128;

/// One of the host's sound outputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OutputInfo {
    /// The system's ID of it: what [`Output::open_id`](crate::Output::open_id) takes. A name
    /// the program keeps and uses again later.
    ///
    /// What holds: an output has the same ID each time it is there, and the ID names that
    /// device and no other. What does not (both UNVERIFIED, not tried on hardware): a USB
    /// device without a serial number may get a new ID when it is plugged into another port,
    /// and two identical such devices may swap IDs. Renaming a device in the system does not
    /// change its ID on macOS and Windows. On iOS there is one output, which follows the
    /// system's choice (the speaker, headphones, a Bluetooth device). Not yet tried on a real
    /// Mac or Windows computer.
    ///
    /// With ALSA (Linux and the BSDs) there are no such IDs: [`outputs`] lists nothing and
    /// [`Output::open_id`](crate::Output::open_id) refuses, because an ALSA card's name comes
    /// from the product's name, so another product can take it, and the aliases ("default",
    /// "pipewire") and card numbers may mean another device later. If two devices have one ID,
    /// both are listed and neither is opened by it.
    pub id: String,
    /// The system's name of it, with control characters taken out and at most 128
    /// characters. Two devices may have one name.
    pub name: String,
    /// Its channels; 0 if the system doesn't say, as while another program has it alone.
    pub channels: usize,
    /// Its sample rate; 0 if the system doesn't say.
    pub rate: u32,
    /// Several devices made to look like one (an aggregate or multi-output device, macOS): see
    /// [`output_holds`].
    pub combined: bool,
}

/// Whether the sound system is ALSA, which gives no IDs that keep to one device.
const ALSA: bool = cfg!(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd"
));

/// What `open_id` says with ALSA.
const NOT_WITH_ALSA: &str =
    "choosing an output by ID isn't possible with ALSA: its names follow whichever card has them";

/// A name for showing: no control characters, at most [`NAME_LIMIT`] characters.
fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(NAME_LIMIT)
        .collect::<String>()
        .trim()
        .to_string()
}

/// What a panic said.
fn said(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".into())
}

/// Runs `f` and turns a panic inside it (cpal's, when a device goes while it lists, on
/// Windows) into an error, so that the caller's thread goes on.
pub(crate) fn at_the_edge<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) => Err(format!(
            "the sound system failed while asking for its devices: {}",
            said(&*payload)
        )
        .into()),
    }
}

/// The outputs `info` makes of `devices`, a panic taken per device: a device whose `info`
/// panics is left out, and one the iterator panics on ends the list there (what was listed
/// stays). An error only when a panic left nothing.
fn list_of<D>(
    mut devices: impl Iterator<Item = D>,
    info: impl Fn(D) -> Option<OutputInfo>,
) -> Result<Vec<OutputInfo>> {
    let mut list = Vec::new();
    let mut panicked: Option<String> = None;
    loop {
        let device = match catch_unwind(AssertUnwindSafe(|| devices.next())) {
            Ok(Some(device)) => device,
            Ok(None) => break,
            Err(payload) => {
                panicked.get_or_insert_with(|| said(&*payload));
                break;
            }
        };
        match catch_unwind(AssertUnwindSafe(|| info(device))) {
            Ok(Some(output)) => list.push(output),
            Ok(None) => {}
            Err(payload) => {
                panicked.get_or_insert_with(|| said(&*payload));
            }
        }
    }
    match panicked {
        Some(what) if list.is_empty() => {
            Err(format!("the sound system failed while asking for its devices: {what}").into())
        }
        _ => Ok(list),
    }
}

/// The host's sound outputs, in the system's order. What the IDs promise: see
/// [`OutputInfo::id`]. With ALSA the list is empty, and nothing is opened to make it.
///
/// A panic in the system's listing, one device at a time, leaves that device out (or ends the
/// list there); the list is an error only if nothing was listed.
///
/// # Errors
///
/// The system's error if it cannot list them, also when it panics and nothing was listed.
pub fn outputs() -> Result<Vec<OutputInfo>> {
    if ALSA {
        return Ok(Vec::new());
    }
    let devices = at_the_edge(|| Ok(cpal::default_host().output_devices()?))?;
    list_of(devices, |device| {
        // One without an ID could not be opened by it.
        let id = device.id().ok()?.to_string();
        let config = device.default_output_config().ok();
        let combined = device
            .description()
            .is_ok_and(|d| d.interface_type() == cpal::InterfaceType::Aggregate);
        Some(OutputInfo {
            id,
            name: clean_name(&device_name(&device)),
            channels: config.as_ref().map_or(0, |c| usize::from(c.channels())),
            rate: config.as_ref().map_or(0, |c| c.sample_rate()),
            combined,
        })
    })
}

/// The ID of the output the system uses for programs that don't choose one, now; `None` when
/// there is none, or none that can be named: always with ALSA.
pub fn default_output() -> Option<String> {
    if ALSA {
        return None;
    }
    at_the_edge(|| {
        Ok(cpal::default_host()
            .default_output_device()
            .and_then(|device| device.id().ok())
            .map(|id| id.to_string()))
    })
    .ok()?
}

/// Whether `id` is in the list once only.
#[cfg(any(target_os = "macos", test))]
fn once_in(list: &[OutputInfo], id: &str) -> bool {
    list.iter().filter(|o| bare(&o.id) == bare(id)).count() == 1
}

/// Whether the combined output `id` plays on the device `inner` among others (both are IDs of
/// [`outputs`]): sound given to such an output goes to `inner` too. `None`: the system doesn't
/// say, or does not know `id`; only macOS has combined outputs, so elsewhere always.
pub fn output_holds(id: &str, inner: &str) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        // An ID that two devices have says nothing of either.
        let list = outputs().ok()?;
        if !once_in(&list, id) || !once_in(&list, inner) {
            return None;
        }
        macos::parts(bare(id)).map(|parts| parts.iter().any(|part| part.as_str() == bare(inner)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (id, inner);
        None
    }
}

/// An ID without the sound system it is of ("coreaudio:").
#[cfg(any(target_os = "macos", test))]
fn bare(id: &str) -> &str {
    id.split_once(':').map_or(id, |(_, uid)| uid)
}

/// The index among `ids` of the device with the ID `id`: one only.
fn the_one(ids: &[Option<String>], id: &str) -> Result<usize> {
    let mut found = ids
        .iter()
        .enumerate()
        .filter(|(_, d)| d.as_deref() == Some(id))
        .map(|(i, _)| i);
    let first = found
        .next()
        .ok_or_else(|| format!("no sound output with the ID \"{id}\""))?;
    if found.next().is_some() {
        return Err(format!(
            "more than one sound output has the ID \"{id}\", so it is not clear which is meant; \
             none is opened"
        )
        .into());
    }
    Ok(first)
}

/// The device with the ID `id`, taken from the list: the one a host gives as its default is, on
/// macOS and Windows, not that device but whichever the default is at each moment.
pub(crate) fn device_by_id(id: &str) -> Result<cpal::Device> {
    if ALSA {
        return Err(NOT_WITH_ALSA.into());
    }
    let devices: Vec<cpal::Device> =
        at_the_edge(|| Ok(cpal::default_host().output_devices()?.collect()))?;
    let ids: Vec<Option<String>> = devices
        .iter()
        .map(|d| {
            catch_unwind(AssertUnwindSafe(|| d.id().ok().map(|i| i.to_string()))).unwrap_or(None)
        })
        .collect();
    let at = the_one(&ids, id)?;
    Ok(devices.into_iter().nth(at).expect("index from the list"))
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::{null, null_mut, NonNull};

    use objc2_core_audio::{
        kAudioAggregateDevicePropertyFullSubDeviceList, kAudioHardwarePropertyTranslateUIDToDevice,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
        kAudioObjectUnknown, AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
        AudioObjectPropertySelector,
    };
    use objc2_core_foundation::{CFArray, CFRetained, CFString};

    fn global(selector: AudioObjectPropertySelector) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    /// The UIDs of the devices the combined one with the UID `uid` is made of.
    pub(super) fn parts(uid: &str) -> Option<Vec<String>> {
        let uid = CFString::from_str(uid);
        let mut qualifier: *const CFString = &*uid;
        let mut device: AudioObjectID = kAudioObjectUnknown;
        let mut size = size_of::<AudioObjectID>() as u32;
        let address = global(kAudioHardwarePropertyTranslateUIDToDevice);
        // SAFETY: the property takes a CFString by pointer as its qualifier and writes an
        // AudioObjectID; both live through the call, with their sizes given.
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&address),
                size_of::<*const CFString>() as u32,
                (&raw mut qualifier).cast::<c_void>(),
                NonNull::from(&mut size),
                NonNull::from(&mut device).cast(),
            )
        };
        if status != 0 || device == kAudioObjectUnknown {
            return None;
        }
        let mut list: *mut CFArray<CFString> = null_mut();
        let mut size = size_of::<*mut CFArray<CFString>>() as u32;
        let address = global(kAudioAggregateDevicePropertyFullSubDeviceList);
        // SAFETY: the property has no qualifier and writes a pointer to a CFArray of the
        // devices' UIDs, CFStrings.
        let status = unsafe {
            AudioObjectGetPropertyData(
                device,
                NonNull::from(&address),
                0,
                null(),
                NonNull::from(&mut size),
                NonNull::from(&mut list).cast(),
            )
        };
        if status != 0 {
            return None;
        }
        // SAFETY: the caller of this property releases what it gets.
        let list = unsafe { CFRetained::from_raw(NonNull::new(list)?) };
        Some(list.iter().map(|part| part.to_string()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(ids: &[&str]) -> Vec<Option<String>> {
        ids.iter().map(|s| Some((*s).to_string())).collect()
    }

    #[test]
    fn an_id_is_compared_without_its_sound_system() {
        assert_eq!(bare("coreaudio:AppleUSB:1:2"), "AppleUSB:1:2");
        assert_eq!(bare("uid"), "uid");
    }

    #[test]
    fn with_alsa_nothing_is_listed_and_nothing_opened_by_id() {
        if !ALSA {
            return;
        }
        // No device is opened for any of these.
        assert!(outputs().unwrap().is_empty());
        assert_eq!(default_output(), None);
        for id in ["alsa:default", "alsa:hw:CARD=PCH,DEV=0", ""] {
            let error = crate::Output::open_id(id).err().unwrap().to_string();
            assert!(error.contains("isn't possible with ALSA"), "{error}");
        }
    }

    #[test]
    fn a_name_has_no_control_characters_and_a_limit() {
        assert_eq!(clean_name("Line\u{1b}[31m out\n\t\u{7f}"), "Line[31m out");
        assert_eq!(clean_name("  "), "");
        // Characters, not bytes: no cut inside one.
        let long = "\u{e9}\u{1f50a}".repeat(100);
        let cut = clean_name(&long);
        assert_eq!(cut.chars().count(), NAME_LIMIT);
        assert!(long.starts_with(&cut));
        assert_eq!(clean_name(&"a".repeat(NAME_LIMIT)).len(), NAME_LIMIT);
    }

    #[test]
    fn an_id_found_twice_is_not_opened_and_the_error_says_why() {
        let ids = some(&["a", "b", "a"]);
        let error = the_one(&ids, "a").unwrap_err().to_string();
        assert!(error.contains("more than one"), "{error}");
        assert_eq!(the_one(&ids, "b").unwrap(), 1);
        let error = the_one(&ids, "c").unwrap_err().to_string();
        assert!(error.contains("no sound output with the ID"));
    }

    #[test]
    fn a_device_without_an_id_is_never_found_by_a_word() {
        let ids = vec![None, Some("x".to_string())];
        for word in ["unknown", ""] {
            let error = the_one(&ids, word).unwrap_err().to_string();
            assert!(error.contains("no sound output with the ID"), "{error}");
        }
        assert_eq!(the_one(&ids, "x").unwrap(), 1);
    }

    #[test]
    fn a_doubled_id_says_nothing_of_holding() {
        let of = |id: &str| OutputInfo {
            id: id.into(),
            ..OutputInfo::default()
        };
        let list = [of("coreaudio:a"), of("coreaudio:b"), of("coreaudio:a")];
        assert!(!once_in(&list, "coreaudio:a"));
        assert!(!once_in(&list, "a"));
        assert!(once_in(&list, "coreaudio:b"));
        assert!(!once_in(&list, "coreaudio:c"));
    }

    #[test]
    fn a_panic_on_one_device_leaves_the_rest_listed() {
        let of = |id: &str| OutputInfo {
            id: id.into(),
            ..OutputInfo::default()
        };
        let info = |n: u8| match n {
            1 => panic!("device 1 went"),
            2 => None,
            n => Some(of(&n.to_string())),
        };
        let list = list_of([0u8, 1, 2, 3].into_iter(), info).unwrap();
        assert_eq!(list, [of("0"), of("3")]);
        // Nothing but a panic: an error that says so.
        let error = list_of([1u8].into_iter(), info).unwrap_err().to_string();
        assert!(error.contains("device 1 went"), "{error}");
        // The iterator itself panics: what was listed stays.
        let mut n = 0;
        let flaky = std::iter::from_fn(|| {
            n += 1;
            if n == 3 {
                panic!("list went");
            }
            Some(n)
        });
        let list = list_of(flaky, |n: u8| Some(of(&n.to_string()))).unwrap();
        assert_eq!(list, [of("1"), of("2")]);
    }

    #[test]
    fn a_panic_in_the_system_listing_becomes_an_error() {
        let error = at_the_edge::<()>(|| panic!("device went at that moment"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("device went at that moment"), "{error}");
        let error = at_the_edge::<()>(|| {
            let none: Option<u8> = std::hint::black_box(None);
            none.expect("no device");
            Ok(())
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("no device"), "{error}");
        // The thread goes on, and what does not panic passes through.
        assert_eq!(at_the_edge(|| Ok(3)).unwrap(), 3);
    }

    /// Whatever this machine has, with real sound devices opened (ALSA does that for each
    /// listed one): so not run by default. `cargo test -p anyway-stream-audio -- --ignored`.
    #[test]
    #[ignore = "opens the machine's real sound devices"]
    fn outputs_are_found_by_their_ids_alone() {
        let Ok(list) = outputs() else {
            eprintln!("skipped: no sound system here");
            return;
        };
        for output in &list {
            if list.iter().filter(|o| o.id == output.id).count() == 1 {
                let found = device_by_id(&output.id).map(|d| d.id().map(|i| i.to_string()));
                assert_eq!(found.unwrap().unwrap(), output.id);
            }
        }
        let part = list.first().map_or("x", |o| o.name.as_str());
        for wrong in ["", "nothing:here", part] {
            let error = crate::Output::open_id(wrong).err().map(|e| e.to_string());
            assert!(error.is_some());
        }
        assert_eq!(output_holds("nothing:here", "nothing"), None);
    }
}
