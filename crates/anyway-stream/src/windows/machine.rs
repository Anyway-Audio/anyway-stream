// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! This Windows installation's ID: `MachineGuid`, a random GUID that
//! Windows Setup writes to the registry and every account can read.
//!
//! UNTESTED ON A REAL MACHINE: built and linted for Windows, and its test
//! runs on CI's Windows runner.

use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
};

/// `MachineGuid` as text, or `None` when it cannot be read. From the
/// 64-bit view of the registry, so that a 32-bit program reads the same.
pub(crate) fn machine_guid() -> Option<String> {
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let (key, name) = (
        wide(r"SOFTWARE\Microsoft\Cryptography"),
        wide("MachineGuid"),
    );
    let mut text = [0u16; 64];
    let mut bytes = std::mem::size_of_val(&text) as u32;
    // SAFETY: both names end in a NUL, and `text` is `bytes` bytes long and
    // lives through the call; the type pointer may be null.
    let error = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    let units = text.get(..bytes as usize / 2)?;
    (error == 0).then(|| {
        String::from_utf16_lossy(units)
            .trim_end_matches('\0')
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_machine_guid_reads_as_a_guid() {
        let guid = super::machine_guid().expect("Windows Setup writes one");
        assert_eq!(guid.len(), 36, "a GUID with its dashes");
    }
}
