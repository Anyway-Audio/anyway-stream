// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The named shared memory that holds the card's region.
//!
//! Each time the plug-in makes the region it makes a new object under a
//! new secret name (`access::new_name`), exclusively (`O_CREAT | O_EXCL`),
//! so nobody can have made it first, and checks what it made: its own,
//! mode 0666, the region's size. It never opens an object somebody else
//! made. Mode 0666 because the plug-in runs as `_coreaudiod` and the
//! console user's program has to open it; the name is the barrier (see
//! `docs/design/card-access.md`).
//!
//! Not for the audio thread: everything here makes system calls. No
//! error text here carries the name.
use crate::access;
use anyway_card_layout::{AccessName, OpenError, Region, REGION_BYTES};
use std::ffi::CString;

// The size check compares sizes, and macOS reports a shared memory object's
// size rounded up to whole 16 KiB pages.
const _: () = assert!(REGION_BYTES.is_multiple_of(16_384));

/// The mode the memory has: read and write for every uid.
pub const MODE: u32 = 0o666;
/// Names tried before giving up (a clash of 96 random bits does not happen;
/// a failed check might).
const TRIES: usize = 4;

fn os_error(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

/// Memory made by `create`: where it is mapped, and its name.
pub struct Made {
    pub ptr: *mut u8,
    pub name: AccessName,
}

/// What `fstat` says of an object, as the checks need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub uid: u32,
    pub mode: u32,
    pub size: usize,
}

/// Whether an object is the one the plug-in means to share: made by this
/// process's user (`euid`), mode exactly 0666, exactly the region's size.
pub fn check(seen: Seen, euid: u32) -> Result<(), &'static str> {
    if seen.uid != euid {
        return Err("it belongs to another user");
    }
    if seen.mode & 0o7777 != MODE {
        return Err("its mode is not 0666");
    }
    if seen.size != REGION_BYTES {
        return Err("it is not the region's size");
    }
    Ok(())
}

unsafe fn seen(fd: i32) -> Result<Seen, String> {
    let mut st: libc::stat = std::mem::zeroed();
    if libc::fstat(fd, &mut st) != 0 {
        return Err(os_error("fstat"));
    }
    Ok(Seen {
        uid: st.st_uid,
        mode: st.st_mode as u32,
        size: st.st_size as usize,
    })
}

/// Makes new memory under a new name from `prefix`, sized, checked and
/// mapped shared. The caller writes the header (`Region::init`), then
/// checks it with `check_header`.
pub fn create(prefix: &str) -> Result<Made, String> {
    let mut why = String::from("no name tried");
    for _ in 0..TRIES {
        let name = access::new_name(prefix);
        match unsafe { create_named(&name) } {
            Ok(ptr) => return Ok(Made { ptr, name }),
            Err(Retry::Again(e)) => why = e,
            Err(Retry::Stop(e)) => return Err(e),
        }
    }
    Err(why)
}

enum Retry {
    /// Try another name.
    Again(String),
    /// No other name will do better.
    Stop(String),
}

unsafe fn create_named(name: &AccessName) -> Result<*mut u8, Retry> {
    let c = CString::new(name.as_str()).map_err(|_| Retry::Stop("the name holds a NUL".into()))?;
    let fd = libc::shm_open(
        c.as_ptr(),
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
        MODE as libc::c_uint,
    );
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(libc::EEXIST) {
            Retry::Again("shm_open: the name was taken".into())
        } else {
            Retry::Stop(format!("shm_open: {e}"))
        });
    }
    let fail = |e: String| {
        libc::close(fd);
        libc::shm_unlink(c.as_ptr());
        e
    };
    // macOS gives shared memory the mode asked for, whatever the umask,
    // and has no fchmod for it (EINVAL): the check below is what holds.
    if libc::ftruncate(fd, REGION_BYTES as libc::off_t) != 0 {
        return Err(Retry::Stop(fail(os_error("ftruncate"))));
    }
    match seen(fd) {
        Ok(s) => {
            if let Err(why) = check(s, libc::geteuid()) {
                return Err(Retry::Again(fail(format!(
                    "refused the memory made: {why}"
                ))));
            }
        }
        Err(e) => return Err(Retry::Stop(fail(e))),
    }
    let p = libc::mmap(
        std::ptr::null_mut(),
        REGION_BYTES,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_SHARED,
        fd,
        0,
    );
    if p == libc::MAP_FAILED {
        return Err(Retry::Stop(fail(os_error("mmap"))));
    }
    libc::close(fd);
    Ok(p as *mut u8)
}

/// After `Region::init` on memory `create` made: the header reads back as
/// this layout's.
///
/// # Safety
/// `ptr` came from `create` and is still mapped.
pub unsafe fn check_header(ptr: *mut u8) -> Result<(), OpenError> {
    Region::open(ptr).map(|_| ())
}

/// Removes `name`, so nobody can open it again. Mappings already made stay.
pub fn unlink(name: &AccessName) {
    if let Ok(c) = CString::new(name.as_str()) {
        unsafe { libc::shm_unlink(c.as_ptr()) };
    }
}

/// Memory an earlier plug-in left under its one fixed name `name`: if it
/// is this user's and a card region's size, its header is revoked, so a
/// program still mapping it sees the card changed; then the name is
/// removed. Nothing else is done with it, and nobody's object is trusted.
/// Then the name is made again, one page long and mode 0600, and kept: older
/// engines open that name without checking its owner, so nobody else may
/// make it for them to map. What was made is checked (macOS gives the mode
/// asked for, and `fchmod` does nothing); anything else is removed again.
pub fn retire_legacy(name: &str) {
    retire_old(name);
    hold(name);
}

fn hold(name: &str) {
    let Ok(c) = CString::new(name) else {
        return;
    };
    unsafe {
        let fd = libc::shm_open(
            c.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            HELD_MODE as libc::c_uint,
        );
        if fd < 0 {
            access::log(&format!(
                "cannot hold the old fixed name {name}: {}",
                std::io::Error::last_os_error()
            ));
            return;
        }
        let checked = if libc::ftruncate(fd, HELD_BYTES as libc::off_t) != 0 {
            Err(os_error("ftruncate"))
        } else {
            seen(fd).and_then(|s| check_held(s, libc::geteuid()).map_err(str::to_string))
        };
        libc::close(fd);
        if let Err(why) = checked {
            libc::shm_unlink(c.as_ptr());
            access::log(&format!(
                "removed what was made to hold the old fixed name {name}: {why}"
            ));
        }
    }
}

/// Withdraws and removes the memory called `name` if it is this user's
/// and a card region's size (as for the old fixed name).
pub fn retire(name: &str) {
    retire_old(name);
}

/// Maps the object holding the old fixed name `held` (one page, mode 0600,
/// this user's: `check_held`) and gives the page to `f`. None if it cannot
/// be opened, checked or mapped.
fn with_held<T>(held: &str, write: bool, f: impl FnOnce(&mut [u8]) -> T) -> Result<T, String> {
    let c = CString::new(held).map_err(|_| "its name is not valid".to_string())?;
    unsafe {
        let flags = if write { libc::O_RDWR } else { libc::O_RDONLY };
        let fd = libc::shm_open(c.as_ptr(), flags, 0);
        let opened = if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            seen(fd).map_err(std::io::Error::other)
        };
        if let Some(why) = held_problem(opened, libc::geteuid()) {
            if fd >= 0 {
                libc::close(fd);
            }
            return Err(why);
        }
        let prot = if write {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        let p = libc::mmap(
            std::ptr::null_mut(),
            HELD_BYTES,
            prot,
            libc::MAP_SHARED,
            fd,
            0,
        );
        let mapped = if p == libc::MAP_FAILED {
            Err(format!(
                "it could not be mapped: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(())
        };
        libc::close(fd);
        mapped?;
        let page = std::slice::from_raw_parts_mut(p as *mut u8, HELD_BYTES);
        let out = f(page);
        libc::munmap(p, HELD_BYTES);
        Ok(out)
    }
}

/// The name of the memory an earlier start of the plug-in shared, as its
/// record in `held` says (see `anyway_card_layout::held`).
pub fn recorded(held: &str) -> Option<String> {
    with_held(held, false, |page| {
        anyway_card_layout::held::read_record(page).map(str::to_string)
    })
    .ok()
    .flatten()
}

/// Records `name` in `held` as the memory shared now: before the name is
/// given to anyone. Err says why it could not be.
pub fn record(held: &str, name: &str) -> Result<(), String> {
    let written = with_held(held, true, |page| {
        anyway_card_layout::held::write_record(page, name)
    })?;
    if written {
        Ok(())
    } else {
        Err("the name does not fit the record".to_string())
    }
}

fn retire_old(name: &str) {
    let Ok(c) = CString::new(name) else {
        return;
    };
    unsafe {
        let fd = libc::shm_open(c.as_ptr(), libc::O_RDWR, 0);
        if fd >= 0 {
            let ours =
                matches!(seen(fd), Ok(s) if s.uid == libc::geteuid() && s.size == REGION_BYTES);
            if ours {
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    REGION_BYTES,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
                if p != libc::MAP_FAILED {
                    let ptr = p as *mut u8;
                    let card = matches!(Region::open(ptr), Ok(_) | Err(OpenError::Version { .. }));
                    if card {
                        Region::from_init(ptr).revoke();
                    }
                    libc::munmap(p, REGION_BYTES);
                }
            }
            libc::close(fd);
        }
        libc::shm_unlink(c.as_ptr());
    }
}

/// Why the object holding the old fixed name, as opened (or the error
/// opening it gave), is not one the plug-in can use; None if it is.
pub fn held_problem(opened: Result<Seen, std::io::Error>, euid: u32) -> Option<String> {
    match opened {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some("it is not there".to_string()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES)) => Some(format!(
            "opening it was refused (by Core Audio's sandbox, or it is another account's): {e}"
        )),
        Err(e) => Some(format!("it could not be opened: {e}")),
        Ok(s) if s.uid != euid => Some(
            "another account made it first (as after an uninstall): it is not the plug-in's"
                .to_string(),
        ),
        Ok(s) => check_held(s, euid).err().map(str::to_string),
    }
}

/// Whether the object holding the old fixed name is the one the plug-in
/// made to keep it: its own, mode exactly 0600, HELD_BYTES long.
pub fn check_held(seen: Seen, euid: u32) -> Result<(), &'static str> {
    if seen.uid != euid {
        return Err("it belongs to another user");
    }
    if seen.mode & 0o7777 != HELD_MODE {
        return Err("its mode is not 0600");
    }
    if seen.size != HELD_BYTES {
        return Err("it is not one page long");
    }
    Ok(())
}

/// The mode of the object that holds the old fixed name.
const HELD_MODE: u32 = 0o600;
/// Its size: one page. Not 0, which a plug-in from before layout 3 would
/// size in place (keeping mode 0600, so its engines could not open it);
/// not a region's, which it would reuse. Any other size it unlinks and
/// makes again at 0666.
pub const HELD_BYTES: usize = 16_384;

/// Unmaps what `create` mapped.
///
/// # Safety
/// `ptr` came from `create` and nothing uses it any more.
pub unsafe fn unmap(ptr: *mut u8) {
    libc::munmap(ptr as *mut libc::c_void, REGION_BYTES);
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 501;

    #[test]
    fn why_the_name_cannot_be_recorded_is_said() {
        let held = |uid, mode| Seen {
            uid,
            mode,
            size: HELD_BYTES,
        };
        assert_eq!(held_problem(Ok(held(ME, 0o100_600)), ME), None);
        let other = held_problem(Ok(held(ME + 1, 0o100_600)), ME).unwrap();
        assert!(other.contains("another account made it first"), "{other}");
        let gone = std::io::Error::from_raw_os_error(libc::ENOENT);
        assert_eq!(held_problem(Err(gone), ME).unwrap(), "it is not there");
        let refused =
            held_problem(Err(std::io::Error::from_raw_os_error(libc::EPERM)), ME).unwrap();
        assert!(refused.contains("refused"), "{refused}");
        let mode = held_problem(Ok(held(ME, 0o100_666)), ME).unwrap();
        assert!(mode.contains("0600"), "{mode}");
    }

    fn good() -> Seen {
        Seen {
            uid: ME,
            mode: 0o100_666,
            size: REGION_BYTES,
        }
    }

    #[test]
    fn the_memory_made_passes() {
        assert_eq!(check(good(), ME), Ok(()));
    }

    #[test]
    fn another_users_object_is_refused() {
        assert!(check(Seen { uid: 502, ..good() }, ME).is_err());
        assert!(check(Seen { uid: 0, ..good() }, ME).is_err());
    }

    #[test]
    fn another_mode_is_refused() {
        for mode in [0o600, 0o644, 0o660, 0o777, 0o4666, 0o1666] {
            assert!(check(Seen { mode, ..good() }, ME).is_err(), "{mode:o}");
        }
    }

    #[test]
    fn another_size_is_refused() {
        for size in [0, 16_384, REGION_BYTES - 16_384, REGION_BYTES + 16_384] {
            assert!(check(Seen { size, ..good() }, ME).is_err(), "{size}");
        }
    }

    #[test]
    fn the_old_name_is_held_only_by_a_one_page_0600_object_of_ours() {
        let held = Seen {
            uid: ME,
            mode: 0o100_600,
            size: HELD_BYTES,
        };
        assert_eq!(check_held(held, ME), Ok(()));
        assert!(check_held(Seen { uid: 502, ..held }, ME).is_err());
        assert!(check_held(Seen { uid: 0, ..held }, ME).is_err());
        for mode in [0o666, 0o644, 0o640, 0o700, 0o4600] {
            assert!(check_held(Seen { mode, ..held }, ME).is_err(), "{mode:o}");
        }
        for size in [0, 2 * HELD_BYTES, REGION_BYTES] {
            assert!(check_held(Seen { size, ..held }, ME).is_err(), "{size}");
        }
        // Not empty, and not a region's size: a plug-in from before layout
        // 3, put back, unlinks it and makes its own (see the in-process test).
        const { assert!(HELD_BYTES != 0 && HELD_BYTES != REGION_BYTES) };
    }

    #[test]
    fn made_memory_is_this_users_mode_0666_and_sized() {
        let made = create(anyway_card_layout::ACCESS_PREFIX).unwrap();
        let c = CString::new(made.name.as_str()).unwrap();
        unsafe {
            let fd = libc::shm_open(c.as_ptr(), libc::O_RDONLY, 0);
            assert!(fd >= 0);
            let s = seen(fd).unwrap();
            libc::close(fd);
            assert_eq!(check(s, libc::geteuid()), Ok(()), "{s:?}");
            // An exclusive create of the same name fails.
            let again = libc::shm_open(
                c.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o666,
            );
            assert!(again < 0);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EEXIST)
            );
            unmap(made.ptr);
        }
        unlink(&made.name);
    }

    #[test]
    fn the_mode_is_the_one_asked_for_whatever_the_umask_and_fchmod_does_nothing() {
        // What fstat shows right after shm_open under a umask of 022, and
        // after an fchmod, which macOS does not do for shared memory.
        let name = crate::access::new_name(anyway_card_layout::ACCESS_PREFIX);
        let c = CString::new(name.as_str()).unwrap();
        unsafe {
            let old = libc::umask(0o022);
            let fd = libc::shm_open(
                c.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o666,
            );
            libc::umask(old);
            assert!(fd >= 0);
            let created = seen(fd).unwrap().mode & 0o7777;
            let chmod = libc::fchmod(fd, 0o600);
            let errno = std::io::Error::last_os_error().raw_os_error();
            let after = seen(fd).unwrap().mode & 0o7777;
            libc::close(fd);
            libc::shm_unlink(c.as_ptr());
            assert_eq!(created, 0o666, "{created:o}");
            assert_eq!((chmod, errno), (-1, Some(libc::EINVAL)));
            assert_eq!(after, 0o666, "{after:o}");
        }
    }
}
