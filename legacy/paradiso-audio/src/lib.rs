// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! DEPRECATED: renamed to [`anyway-stream-audio`](https://crates.io/crates/anyway-stream-audio).
//!
//! This crate is the last release of the old name. It holds no code of its own: it re-exports everything
//! from `anyway-stream-audio` 0.1.0-beta.3, which it pins exactly, so the old and the new names are
//! the same types. Switch the dependency to `anyway-stream-audio` and the paths from
//! `paradiso_audio::` to `anyway_stream_audio::`; see
//! <https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/migrating-to-1.0.md>.

pub use anyway_stream_audio::*;
