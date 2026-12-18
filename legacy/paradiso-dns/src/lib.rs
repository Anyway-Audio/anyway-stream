// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! DEPRECATED: renamed to [`anyway-dns`](https://crates.io/crates/anyway-dns).
//!
//! This crate is the last release of the old name. It holds no code of its own: it re-exports everything
//! from `anyway-dns` 0.1.0-beta.2, which it pins exactly, so the old and the new names are
//! the same types. Switch the dependency to `anyway-dns` and the paths from
//! `paradiso_dns::` to `anyway_dns::`; see
//! <https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/migrating-to-1.0.md>.

#![no_std]

pub use anyway_dns::*;
