// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! DEPRECATED: renamed to [`anyway-card-bridge`](https://crates.io/crates/anyway-card-bridge).
//!
//! This crate is the last release of the old name. It holds no code of its own: it re-exports everything
//! from `anyway-card-bridge` 0.1.0-beta.3, which it pins exactly, so the old and the new names are
//! the same types. Switch the dependency to `anyway-card-bridge` and the paths from
//! `paradiso_card_bridge::` to `anyway_card_bridge::`; see
//! <https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/migrating-to-1.0.md>.

pub use anyway_card_bridge::*;
