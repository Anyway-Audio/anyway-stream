// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The host's sound outputs, for a program that plays on several or lets a person choose:
//! [`outputs`], [`default_output`], and [`Output::open_id`](crate::Output::open_id).
//!
//! Each call asks the system. On Windows and with ALSA that opens every device for a moment, so
//! ask from a thread of your own, and not many times a second.

use cpal::traits::{DeviceTrait, HostTrait};

use crate::{device_id, device_name, Result};

/// One of the host's sound outputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OutputInfo {
    /// The system's ID of it, the same each time the device is there: what
    /// [`Output::open_id`](crate::Output::open_id) takes.
    pub id: String,
    /// The system's name of it. Two devices may have one name.
    pub name: String,
    /// Its channels; 0 if the system doesn't say, as while another program has it alone.
    pub channels: usize,
    /// Its sample rate; 0 if the system doesn't say.
    pub rate: u32,
    /// Several devices made to look like one (an aggregate or multi-output device, macOS): see
    /// [`output_holds`].
    pub combined: bool,
}

/// The host's sound outputs, in the system's order, each once.
///
/// # Errors
///
/// The system's error if it cannot list them.
pub fn outputs() -> Result<Vec<OutputInfo>> {
    let devices = cpal::default_host().output_devices()?;
    let info = |device: cpal::Device| {
        // One without an ID could not be opened by it.
        let id = device.id().ok()?.to_string();
        let config = device.default_output_config().ok();
        let combined = device
            .description()
            .is_ok_and(|d| d.interface_type() == cpal::InterfaceType::Aggregate);
        Some(OutputInfo {
            id,
            name: device_name(&device),
            channels: config.as_ref().map_or(0, |c| usize::from(c.channels())),
            rate: config.as_ref().map_or(0, |c| c.sample_rate()),
            combined,
        })
    };
    Ok(once_each(devices.filter_map(info)))
}

/// The first of those with one ID.
fn once_each(all: impl Iterator<Item = OutputInfo>) -> Vec<OutputInfo> {
    let mut list: Vec<OutputInfo> = Vec::new();
    for output in all {
        if list.iter().all(|o| o.id != output.id) {
            list.push(output);
        }
    }
    list
}

/// The ID of the output the system uses for programs that don't choose one, now; `None` when
/// there is none.
pub fn default_output() -> Option<String> {
    let device = cpal::default_host().default_output_device()?;
    device.id().ok().map(|id| id.to_string())
}

/// Whether the combined output `id` plays on the device `inner` among others (both are IDs of
/// [`outputs`]): sound given to such an output goes to `inner` too. `None`: the system doesn't
/// say, or does not know `id`; only macOS has combined outputs, so elsewhere always.
pub fn output_holds(id: &str, inner: &str) -> Option<bool> {
    #[cfg(target_os = "macos")]
    return macos::parts(bare(id))
        .map(|parts| parts.iter().any(|part| part.as_str() == bare(inner)));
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

/// The device with the ID `id`, taken from the list: the one a host gives as its default is, on
/// macOS and Windows, not that device but whichever the default is at each moment.
pub(crate) fn device_by_id(id: &str) -> Result<cpal::Device> {
    cpal::default_host()
        .output_devices()?
        .find(|device| device_id(device) == id)
        .ok_or_else(|| format!("no sound output with the ID \"{id}\"").into())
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

    #[test]
    fn an_output_is_listed_once() {
        let of = |id: &str, name: &str| OutputInfo {
            id: id.into(),
            name: name.into(),
            ..OutputInfo::default()
        };
        let all = [
            of("a", "USB"),
            of("b", "USB"),
            of("a", "again"),
            of("c", ""),
        ];
        let list = once_each(all.into_iter());
        assert_eq!(list, [of("a", "USB"), of("b", "USB"), of("c", "")]);
    }

    #[test]
    fn an_id_is_compared_without_its_sound_system() {
        assert_eq!(bare("coreaudio:AppleUSB:1:2"), "AppleUSB:1:2");
        assert_eq!(bare("uid"), "uid");
    }

    /// Whatever this machine has: each output by an ID of its own, the default one among them,
    /// and one that isn't there is not opened, nor another in its place.
    #[test]
    fn outputs_are_found_by_their_ids_alone() {
        let Ok(list) = outputs() else {
            eprintln!("skipped: no sound system here");
            return;
        };
        for output in &list {
            assert_eq!(list.iter().filter(|o| o.id == output.id).count(), 1);
            let found = device_by_id(&output.id).map(|d| device_id(&d));
            assert_eq!(found.unwrap(), output.id);
        }
        let part = list.first().map_or("x", |o| o.name.as_str());
        for wrong in ["", "nothing:here", part] {
            let error = crate::Output::open_id(wrong).err().map(|e| e.to_string());
            assert!(error.unwrap().contains("no sound output with the ID"));
        }
        assert_eq!(output_holds("nothing:here", "nothing"), None);
    }
}
