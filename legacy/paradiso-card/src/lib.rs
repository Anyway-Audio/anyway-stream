// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! DEPRECATED: renamed to [`anyway-card`](https://crates.io/crates/anyway-card).
//!
//! This crate is the last release of the old name. It holds no code of its own: it re-exports everything
//! from `anyway-card` 0.1.0-alpha.6, which it pins exactly, so the old and the new names are
//! the same types. Switch the dependency to `anyway-card` and the paths from
//! `paradiso_card::` to `anyway_card::`; see
//! <https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/migrating-to-1.0.md>.

// anyway-card is macOS only; elsewhere this crate is empty, as it would
// otherwise fail to build where the new crate cannot.
#![cfg(target_os = "macos")]

pub use anyway_card::*;
