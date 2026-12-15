// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The named shared memory that holds the card's region.
//!
//! Not for the audio thread: everything here makes system calls.
use paradiso_card_layout::REGION_BYTES;
use std::ffi::CString;

// The reuse check compares sizes, and macOS reports a shared memory object's
// size rounded up to whole 16 KiB pages.
const _: () = assert!(REGION_BYTES.is_multiple_of(16_384));

fn os_error(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

/// Opens (creating if need be) the POSIX shared memory `name`, readable and
/// writable by every user, at `REGION_BYTES`, and maps it shared. An object
/// of exactly that size is reused; one of any other size is unlinked and made
/// again, since macOS sizes shared memory only once.
pub fn open_or_create(name: &str) -> Result<*mut u8, String> {
    let c = CString::new(name).map_err(|_| "the name holds a NUL".to_string())?;
    unsafe {
        let mut fd = open(&c)?;
        let size = match size(fd) {
            Ok(s) => s,
            Err(e) => {
                libc::close(fd);
                return Err(e);
            }
        };
        if size != REGION_BYTES {
            if size != 0 {
                libc::close(fd);
                if libc::shm_unlink(c.as_ptr()) != 0 {
                    return Err(os_error("shm_unlink"));
                }
                fd = open(&c)?;
            }
            if libc::ftruncate(fd, REGION_BYTES as libc::off_t) != 0 {
                let e = os_error("ftruncate");
                libc::close(fd);
                return Err(e);
            }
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
            let e = os_error("mmap");
            libc::close(fd);
            return Err(e);
        }
        libc::close(fd);
        Ok(p as *mut u8)
    }
}

/// `shm_open` read-write, creating; then opens the permissions up past the
/// umask (failing that is not fatal: the object may be someone else's).
unsafe fn open(c: &CString) -> Result<i32, String> {
    let fd = libc::shm_open(
        c.as_ptr(),
        libc::O_RDWR | libc::O_CREAT,
        0o666 as libc::c_uint,
    );
    if fd < 0 {
        return Err(os_error("shm_open"));
    }
    libc::fchmod(fd, 0o666);
    Ok(fd)
}

unsafe fn size(fd: i32) -> Result<usize, String> {
    let mut st: libc::stat = std::mem::zeroed();
    if libc::fstat(fd, &mut st) != 0 {
        return Err(os_error("fstat"));
    }
    Ok(st.st_size as usize)
}

/// Unmaps what `open_or_create` mapped.
///
/// # Safety
/// `ptr` came from `open_or_create` and nothing uses it any more.
pub unsafe fn unmap(ptr: *mut u8) {
    libc::munmap(ptr as *mut libc::c_void, REGION_BYTES);
}
