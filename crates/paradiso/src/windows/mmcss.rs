// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Real-time scheduling on Windows: the Multimedia Class Scheduler
//! Service (MMCSS), whose "Pro Audio" task runs a thread in its "High"
//! category, priority 23 to 26, "designed for Pro Audio tasks"
//! (Microsoft's page on MMCSS). A thread joins it with
//! `AvSetMmThreadCharacteristicsW` and leaves it with
//! `AvRevertMmThreadCharacteristics`, which is done here when the thread
//! ends.
//!
//! UNTESTED ON A REAL MACHINE: built and linted for Windows, and its tests
//! run on CI's Windows runner, which says only whether the call was
//! granted there. Whether a standard user is granted it, and how much it
//! helps a packet's timing, are unknown until a Windows machine is tried.

use std::cell::Cell;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};

/// ASCII as UTF-16, ended by a NUL, at compile time.
const fn utf16z<const N: usize>(ascii: &[u8]) -> [u16; N] {
    assert!(ascii.len() + 1 == N);
    let mut wide = [0u16; N];
    let mut i = 0;
    while i < ascii.len() {
        assert!(ascii[i].is_ascii());
        wide[i] = ascii[i] as u16;
        i += 1;
    }
    wide
}

/// The task, one of those Windows lists under
/// `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile\Tasks`.
const PRO_AUDIO: [u16; 10] = utf16z(b"Pro Audio");

/// The calling thread's membership of the task, left when the thread ends.
struct Joined(HANDLE);

impl Drop for Joined {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by AvSetMmThreadCharacteristicsW
        // on this thread (a thread-local holds it), and is given back
        // once.
        unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

std::thread_local! {
    static JOINED: Cell<Option<Joined>> = const { Cell::new(None) };
}

/// Asks MMCSS to run the calling thread as its "Pro Audio" task; returns
/// whether it agreed. Asked again on a thread that has joined, it says
/// so without asking again.
pub(crate) fn join_pro_audio() -> bool {
    JOINED.with(|joined| {
        if let Some(held) = joined.take() {
            joined.set(Some(held));
            return true;
        }
        let mut index = 0u32;
        // SAFETY: PRO_AUDIO is a NUL-ended UTF-16 string that lives for
        // the whole program, and `index` a u32 the call writes; the call
        // concerns the calling thread only.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(PRO_AUDIO.as_ptr(), &mut index) };
        if handle.is_null() {
            return false;
        }
        joined.set(Some(Joined(handle)));
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_task_is_pro_audio_ended_by_a_nul() {
        assert_eq!(String::from_utf16(&PRO_AUDIO[..9]).unwrap(), "Pro Audio");
        assert_eq!(PRO_AUDIO[9], 0);
    }

    /// Granted or refused (the runner decides), a thread is told the same
    /// when it asks again, and it ends cleanly having asked.
    #[test]
    fn a_thread_is_told_the_same_each_time_it_asks() {
        let granted = std::thread::spawn(|| {
            let first = join_pro_audio();
            let refusal = std::io::Error::last_os_error();
            assert_eq!(join_pro_audio(), first);
            assert_eq!(
                crate::realtime::promote_current_thread(1_000_000, 100_000),
                first
            );
            if !first {
                eprintln!("MMCSS refused \"Pro Audio\" here: {refusal}");
            }
            first
        })
        .join()
        .unwrap();
        eprintln!("MMCSS \"Pro Audio\" granted here: {granted}");
    }
}
