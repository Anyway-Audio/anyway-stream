// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The conformance statements in docs/conformance are made, not written:
//! from the facts in conformance/ and the departure registry
//! (`anyway-conformance`). This fails when a committed one is stale, when
//! a fact contradicts the registry, or when a test, CI step or file named
//! as evidence is gone. To make them again:
//!
//! ```sh
//! UPDATE_STATEMENTS=1 cargo test -p anyway-stream --test conformance_statement
//! ```

use std::path::Path;

use anyway_conformance::statement::Job;

#[test]
fn the_committed_statements_are_current() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let job = Job {
        facts: root.join("conformance"),
        out: root.join("docs/conformance"),
        source: root,
    };
    if std::env::var_os("UPDATE_STATEMENTS").is_some() {
        job.write().unwrap_or_else(|why| panic!("{why}"));
    }
    if let Err(why) = job.check() {
        panic!(
            "{why}\n\nIf the change is meant, make them again: UPDATE_STATEMENTS=1 \
             cargo test -p anyway-stream --test conformance_statement"
        );
    }
}
