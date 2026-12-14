// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What the tool reads and writes through Unix calls elsewhere, for
//! systems that have none (Windows, where support is in flight: #25):
//! the report file and an interface's subnet mask. Built on Unix too for
//! its tests, which then run on every system.
//!
//! UNTESTED ON A REAL MACHINE: on Windows only CI's build, lints and these
//! tests have run; the tool itself has not.

use std::net::Ipv4Addr;
use std::path::Path;

/// Writes the report file, and never through a link: a new file is made
/// (not over one made meanwhile); an existing one is taken only if it is a
/// regular file, and then emptied before anything is written. Anything
/// else is refused.
///
/// Unlike the Unix version, the file is not made private: on Windows it
/// takes the permissions of the folder it is in, which in the user's own
/// folders are the user's.
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path);
    let mut file = match created {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let refused = || {
                std::io::Error::other(
                    "it exists and is not a regular file: give another --report name",
                )
            };
            if !std::fs::symlink_metadata(path)?.file_type().is_file() {
                return Err(refused());
            }
            let mut options = std::fs::OpenOptions::new();
            options.write(true);
            // Opens a link itself, not what it names (winbase.h's
            // FILE_FLAG_OPEN_REPARSE_POINT), so that one put there since
            // the check above is refused below, not followed.
            #[cfg(windows)]
            std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000);
            let file = options.open(path)?;
            if !file.metadata()?.file_type().is_file() {
                return Err(refused());
            }
            file.set_len(0)?;
            file
        }
        Err(error) => return Err(error),
    };
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// The mask of the interface that holds `address`, if one does, from the
/// system's list of interfaces (`if-addrs`: `GetAdaptersAddresses` on
/// Windows).
pub fn netmask(address: Ipv4Addr) -> Option<Ipv4Addr> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    mask_in(
        interfaces
            .iter()
            .filter_map(|interface| match &interface.addr {
                if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.netmask)),
                if_addrs::IfAddr::V6(_) => None,
            }),
        address,
    )
}

/// The mask listed with `address`.
fn mask_in(
    mut listed: impl Iterator<Item = (Ipv4Addr, Ipv4Addr)>,
    address: Ipv4Addr,
) -> Option<Ipv4Addr> {
    listed.find_map(|(own, mask)| (own == address).then_some(mask))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "benchtool-portable-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_report_file_is_made_or_emptied_and_never_a_folder() {
        let dir = scratch("write");
        let path = dir.join("report.txt");
        write_private(&path, "one\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
        std::fs::write(&path, "a much longer old report\n").unwrap();
        write_private(&path, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        let error = write_private(&dir, "x").unwrap_err();
        assert!(!error.to_string().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Where the system lets this user make one (on Windows that takes a
    /// privilege or Developer Mode): a link is refused, its target kept.
    #[test]
    fn a_link_is_not_followed() {
        let dir = scratch("link");
        let target = dir.join("target.txt");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.join("link.txt");
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&target, &link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&target, &link);
        if made.is_ok() {
            assert!(write_private(&link, "three\n").is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        } else {
            eprintln!("no link could be made here: {made:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_mask_is_the_one_listed_with_the_address() {
        let listed = [
            (Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(255, 0, 0, 0)),
            (Ipv4Addr::new(192, 0, 2, 7), Ipv4Addr::new(255, 255, 255, 0)),
        ];
        let mask = |address| mask_in(listed.into_iter(), address);
        assert_eq!(
            mask(Ipv4Addr::new(192, 0, 2, 7)),
            Some(Ipv4Addr::new(255, 255, 255, 0))
        );
        assert_eq!(mask(Ipv4Addr::new(192, 0, 2, 8)), None);
        // An address documentation keeps for examples, held by no machine.
        assert_eq!(netmask(Ipv4Addr::new(203, 0, 113, 77)), None);
    }
}
