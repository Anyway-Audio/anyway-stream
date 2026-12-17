// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Reads a test setting by its `ANYWAY_STREAM_*` name and, if only the old
//! `PARADISO_*` name is set, by that, saying so once on stderr. Shared by the
//! tests of several crates (each includes this file with `#[path]`); it is
//! not part of any published crate's API. The old names are read for one
//! release.

#![allow(dead_code)]

use std::env::VarError;
use std::ffi::OsString;
use std::sync::Mutex;

static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn old_name(new: &str) -> Option<String> {
    new.strip_prefix("ANYWAY_STREAM_")
        .map(|rest| format!("PARADISO_{rest}"))
}

fn note(new: &str, old: &str) {
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.iter().any(|n| n == old) {
        said.push(old.to_string());
        eprintln!("note: {old} is the old name of {new}; set {new} instead (the old name is read for one release)");
    }
}

/// `std::env::var(new)`, then the old name if `new` is not set.
pub fn var(new: &str) -> Result<String, VarError> {
    match std::env::var(new) {
        Err(VarError::NotPresent) => match old_name(new) {
            Some(old) => {
                let got = std::env::var(&old);
                if got.is_ok() {
                    note(new, &old);
                }
                got
            }
            None => Err(VarError::NotPresent),
        },
        other => other,
    }
}

/// `std::env::var_os(new)`, then the old name if `new` is not set.
pub fn var_os(new: &str) -> Option<OsString> {
    std::env::var_os(new).or_else(|| {
        let old = old_name(new)?;
        let got = std::env::var_os(&old)?;
        note(new, &old);
        Some(got)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_new_name_wins_and_the_old_is_the_fallback() {
        // Names made for this test only, so no other test reads them.
        std::env::remove_var("ANYWAY_STREAM_ALIAS_CHECK_A");
        std::env::remove_var("PARADISO_ALIAS_CHECK_A");
        assert_eq!(
            var("ANYWAY_STREAM_ALIAS_CHECK_A"),
            Err(VarError::NotPresent)
        );
        std::env::set_var("PARADISO_ALIAS_CHECK_A", "old");
        assert_eq!(var("ANYWAY_STREAM_ALIAS_CHECK_A").as_deref(), Ok("old"));
        assert_eq!(
            var_os("ANYWAY_STREAM_ALIAS_CHECK_A"),
            Some(OsString::from("old"))
        );
        std::env::set_var("ANYWAY_STREAM_ALIAS_CHECK_A", "new");
        assert_eq!(var("ANYWAY_STREAM_ALIAS_CHECK_A").as_deref(), Ok("new"));
        std::env::remove_var("ANYWAY_STREAM_ALIAS_CHECK_A");
        std::env::remove_var("PARADISO_ALIAS_CHECK_A");
    }
}
