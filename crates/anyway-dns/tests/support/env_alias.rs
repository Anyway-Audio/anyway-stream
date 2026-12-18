// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Reads a test setting by its `ANYWAY_STREAM_*` name and, if only the old
//! `PARADISO_*` name is set, by that, saying so once on stderr. Each crate
//! that needs this holds its own byte-identical copy (so that the file is
//! inside the published package); `scripts/check-env-alias-copies.sh` keeps
//! the copies equal. It is not part of any crate's API. The old names are
//! read for one release.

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

/// The value of `new` if `lookup` has one, else that of the old name, plus
/// the old name when it was the one used. `lookup` returns `None` for a name
/// that is not set. Pure, so the tests need not touch the environment.
fn resolve<T>(new: &str, lookup: impl Fn(&str) -> Option<T>) -> (Option<T>, Option<String>) {
    if let Some(v) = lookup(new) {
        return (Some(v), None);
    }
    match old_name(new) {
        Some(old) => match lookup(&old) {
            Some(v) => (Some(v), Some(old)),
            None => (None, None),
        },
        None => (None, None),
    }
}

/// `std::env::var(new)`, then the old name if `new` is not set.
pub fn var(new: &str) -> Result<String, VarError> {
    let (got, used_old) = resolve(new, |n| match std::env::var(n) {
        Err(VarError::NotPresent) => None,
        other => Some(other),
    });
    if let Some(old) = used_old {
        note(new, &old);
    }
    got.unwrap_or(Err(VarError::NotPresent))
}

/// `std::env::var_os(new)`, then the old name if `new` is not set.
pub fn var_os(new: &str) -> Option<OsString> {
    let (got, used_old) = resolve(new, |n| std::env::var_os(n));
    if let Some(old) = used_old {
        note(new, &old);
    }
    got
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn the_new_name_wins_and_the_old_is_the_fallback() {
        let mut env: HashMap<&str, &str> = HashMap::new();
        assert_eq!(
            resolve("ANYWAY_STREAM_X", |n| env.get(n).map(|v| v.to_string())),
            (None, None)
        );
        env.insert("PARADISO_X", "old");
        assert_eq!(
            resolve("ANYWAY_STREAM_X", |n| env.get(n).map(|v| v.to_string())),
            (Some("old".to_string()), Some("PARADISO_X".to_string()))
        );
        env.insert("ANYWAY_STREAM_X", "new");
        assert_eq!(
            resolve("ANYWAY_STREAM_X", |n| env.get(n).map(|v| v.to_string())),
            (Some("new".to_string()), None)
        );
    }

    #[test]
    fn a_name_without_the_prefix_has_no_old_name() {
        let mut env: HashMap<&str, &str> = HashMap::new();
        env.insert("PARADISO_X", "old");
        assert_eq!(
            resolve("OTHER_X", |n| env.get(n).map(|v| v.to_string())),
            (None, None)
        );
    }
}
