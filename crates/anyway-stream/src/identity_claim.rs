// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A PTP clock's lasting identity, shared out between the programs on one
//! machine.
//!
//! A clock that may serve takes its identity from the network card's
//! hardware address, so that other devices see the same clock at every
//! start ([`ClockIdentity::from_mac`]). Two programs on one machine and
//! one card (`anyway card` and an Anyway Route engine, or two engines)
//! must not both announce that identity: the network would see one clock
//! with two minds. So the first takes the card's own identity and holds a
//! lock on a small file for as long as it runs; the next finds the lock
//! held and takes the identity of the next slot, which is also lasting
//! (the same each time, given the same order of starting), and so on.
//! The lock is the system's own (`flock` on Unix, a file opened with no
//! sharing on Windows), so a program that dies, however it dies, frees
//! its slot.
//!
//! Limits: the lock files live in the system's temporary directory, so
//! programs with different temporary directories (two users on Windows
//! or macOS, a service with a private `/tmp`, a container) do not see
//! each other and may share an identity: give `--clock-id` there. On
//! Linux with `fs.protected_regular` set (Fedora, systemd), a file made
//! by another user cannot be opened, so that slot reads as held: safe,
//! but the second user's identity is then not the same each run. A lock
//! file removed while its program runs (a cleaner of `/tmp`, after days
//! of age) frees its slot for the next program, which would then share
//! the identity: not guarded against. A slot that cannot be checked is
//! skipped; when none can be, the clock falls back to an
//! identity unique to its run, and says so.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use anyway_stream_proto::ptp::ClockIdentity;

/// How many programs on one card get a lasting identity; the 17th and
/// later get one unique to their run.
const SLOTS: u8 = 16;

/// A slot held for as long as this value lives (and, should the program
/// die, for as long as the system keeps its file open).
#[derive(Debug)]
pub(crate) struct Claim {
    _file: File,
}

/// The identity of slot `slot` on the card with hardware address `mac`.
/// Slot 0 is the card's own ([`ClockIdentity::from_mac`], FF-FE in the
/// middle). Every other has FF-(FE - slot) there, a filler
/// unlikely to collide with another card's.
pub(crate) fn identity_in_slot(mac: [u8; 6], slot: u8) -> ClockIdentity {
    let mut id = ClockIdentity::from_mac(mac).0;
    id[4] = 0xfe - slot;
    ClockIdentity(id)
}

/// The lasting identity for the card with hardware address `mac`: the
/// first slot nobody holds, with the claim on it. `dir` holds the lock
/// files. `None` when the slots are all held, or none can be checked.
pub(crate) fn claim_in(dir: &Path, mac: [u8; 6]) -> Option<(ClockIdentity, Claim)> {
    for slot in 0..SLOTS {
        let name = format!(
            "anyway-ptp-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}-{slot}.lock",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );
        match try_lock(&dir.join(name)) {
            Ok(Some(file)) => return Some((identity_in_slot(mac, slot), Claim { _file: file })),
            // Held, or a slot that cannot be used (a link or a directory
            // left in its place, a full disk): the next one, so that one
            // odd file does not take every lasting identity away.
            Ok(None) | Err(_) => continue,
        }
    }
    None
}

/// Opens `path` (made if need be) and locks it: `Ok(None)` when another
/// holds it, or it belongs to another user who does not let this one
/// open it.
#[cfg(unix)]
fn try_lock(path: &Path) -> io::Result<Option<File>> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;

    let file = match OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o666)
        // Never follow a link someone left in a shared directory.
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
        Err(error) => return Err(error),
    };
    // So that another user's program can lock it too (the umask took
    // bits off at creation); best effort, only the owner may change it.
    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o666));
    // SAFETY: flock on a descriptor `file` keeps open.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(windows)]
fn try_lock(path: &Path) -> io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;

    /// ERROR_SHARING_VIOLATION: another handle holds the file open.
    const SHARING_VIOLATION: i32 = 32;
    // A scanner or indexer may hold the file open for a moment: look a
    // few times before taking the slot to be held by another clock.
    for attempt in 0..5 {
        match OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            // No sharing: while this handle is open, no other can be.
            .share_mode(0)
            .open(path)
        {
            Ok(file) => return Ok(Some(file)),
            Err(error)
                if error.raw_os_error() == Some(SHARING_VIOLATION)
                    || error.kind() == io::ErrorKind::PermissionDenied =>
            {
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

#[cfg(not(any(unix, windows)))]
fn try_lock(_path: &Path) -> io::Result<Option<File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no file locks on this system",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x00, 0x1b, 0x21, 0xaa, 0xbb, 0xcc];

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("anyway-claim-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_first_program_takes_the_cards_own_identity() {
        let dir = scratch("first");
        let (id, _claim) = claim_in(&dir, MAC).unwrap();
        assert_eq!(id, ClockIdentity::from_mac(MAC));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_second_program_on_the_card_takes_another_lasting_identity() {
        let dir = scratch("second");
        let (first, one) = claim_in(&dir, MAC).unwrap();
        let (second, two) = claim_in(&dir, MAC).unwrap();
        assert_ne!(first, second);
        // Not the card's, yet made from it: the same card, the same slot.
        assert_eq!(second, identity_in_slot(MAC, 1));
        assert_eq!(&second.0[..3], &MAC[..3]);
        assert_eq!(&second.0[5..], &MAC[3..]);
        // A slot freed is the next one's again, so identities last.
        drop(one);
        let (again, _three) = claim_in(&dir, MAC).unwrap();
        assert_eq!(again, first);
        drop(two);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn another_card_has_its_own_slots() {
        let dir = scratch("cards");
        let (_a, _one) = claim_in(&dir, MAC).unwrap();
        let other = [0x00, 0x1b, 0x21, 0xaa, 0xbb, 0xcd];
        let (b, _two) = claim_in(&dir, other).unwrap();
        assert_eq!(b, ClockIdentity::from_mac(other));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn no_two_slots_share_an_identity_and_none_is_left_over() {
        let ids: std::collections::HashSet<_> =
            (0..SLOTS).map(|slot| identity_in_slot(MAC, slot)).collect();
        assert_eq!(ids.len(), usize::from(SLOTS));
        let dir = scratch("full");
        let held: Vec<_> = (0..SLOTS).map(|_| claim_in(&dir, MAC).unwrap()).collect();
        assert!(claim_in(&dir, MAC).is_none());
        drop(held);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_slot_with_a_directory_in_its_place_is_skipped() {
        let dir = scratch("odd");
        let name = format!(
            "anyway-ptp-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}-0.lock",
            MAC[0], MAC[1], MAC[2], MAC[3], MAC[4], MAC[5]
        );
        std::fs::create_dir(dir.join(name)).unwrap();
        let (id, _claim) = claim_in(&dir, MAC).unwrap();
        assert_eq!(id, identity_in_slot(MAC, 1));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_directory_that_cannot_be_used_gives_no_identity() {
        let dir = scratch("missing").join("not-there");
        assert!(claim_in(&dir, MAC).is_none());
        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }
}
