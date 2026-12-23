// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The record the plug-in keeps in the object that holds the old fixed name
//! ([`crate::LEGACY_SHM_NAME`], one page, mode 0600, only the plug-in's
//! user can open it): the name of the memory it shares now, written before
//! that name is given to anyone. A plug-in that starts again (Core Audio
//! restarted, or crashed) reads it, withdraws that memory and removes its
//! name, so an engine still mapping it sees the card changed and asks again,
//! and the memory does not stay until the Mac restarts. The uninstaller
//! reads it too.
//!
//! The record: [`RECORD_MAGIC`], one byte of length, then the name. The
//! name is written first and the magic last, so a record cut short by a
//! crash reads as none.

/// The first bytes of a record.
pub const RECORD_MAGIC: [u8; 8] = *b"AWCNAME1";

/// The longest name a record holds (as `SHM_NAME_MAX`).
const MOST: usize = crate::SHM_NAME_MAX;

/// Bytes a record takes at most.
pub const RECORD_BYTES: usize = RECORD_MAGIC.len() + 1 + MOST;

/// Writes the record of `name` at the start of `buf`: false (nothing
/// written) when `name` is not one a record holds or `buf` is too short.
/// The name and its length first, the magic last.
pub fn write_record(buf: &mut [u8], name: &str) -> bool {
    if !well_formed(name) || buf.len() < RECORD_BYTES {
        return false;
    }
    let m = RECORD_MAGIC.len();
    buf[..m].fill(0);
    buf[m] = name.len() as u8;
    buf[m + 1..m + 1 + name.len()].copy_from_slice(name.as_bytes());
    buf[m + 1 + name.len()..RECORD_BYTES].fill(0);
    buf[..m].copy_from_slice(&RECORD_MAGIC);
    true
}

/// Clears the record at the start of `buf` (the magic first).
pub fn clear_record(buf: &mut [u8]) {
    let n = buf.len().min(RECORD_BYTES);
    buf[..n].fill(0);
}

/// The name the record at the start of `buf` holds, if it holds one.
pub fn read_record(buf: &[u8]) -> Option<&str> {
    let m = RECORD_MAGIC.len();
    if buf.len() < RECORD_BYTES || buf[..m] != RECORD_MAGIC {
        return None;
    }
    let len = usize::from(buf[m]);
    if len > MOST {
        return None;
    }
    let name = std::str::from_utf8(&buf[m + 1..m + 1 + len]).ok()?;
    well_formed(name).then_some(name)
}

/// A shared memory name a record may hold: "/", then ASCII letters, digits
/// and "._-" only, no longer than the system allows.
fn well_formed(name: &str) -> bool {
    let Some(tail) = name.strip_prefix('/') else {
        return false;
    };
    !tail.is_empty()
        && name.len() <= MOST
        && tail
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back() {
        let mut page = vec![0xa5u8; 16_384];
        assert!(write_record(&mut page, "/anyway-card.abc-_DEF"));
        assert_eq!(read_record(&page), Some("/anyway-card.abc-_DEF"));
        clear_record(&mut page);
        assert_eq!(read_record(&page), None);
    }

    #[test]
    fn an_empty_or_cut_record_reads_as_none() {
        let page = vec![0u8; 16_384];
        assert_eq!(read_record(&page), None);
        let mut cut = vec![0u8; 16_384];
        assert!(write_record(&mut cut, "/anyway-card.x"));
        cut[0] = 0; // the magic never came
        assert_eq!(read_record(&cut), None);
        assert_eq!(read_record(&[0u8; 4]), None);
    }

    #[test]
    fn only_well_formed_names_are_held() {
        let mut page = vec![0u8; 16_384];
        for bad in ["", "/", "anyway", "/a b", "/a/b", "/\u{e9}"] {
            assert!(!write_record(&mut page, bad), "{bad}");
        }
        let long = format!("/{}", "a".repeat(MOST));
        assert!(!write_record(&mut page, &long));
        // A length past the most is refused on reading too.
        assert!(write_record(&mut page, "/ok"));
        page[RECORD_MAGIC.len()] = (MOST + 1) as u8;
        assert_eq!(read_record(&page), None);
    }
}
