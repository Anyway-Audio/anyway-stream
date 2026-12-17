// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `paradiso-bench`: two machines on one network test each other, and one
//! report says how it went. See this tool's README.

pub mod clock;
pub mod control;
pub mod figures;
pub mod heard;
pub mod listen;
pub mod pattern;
pub mod plan;
// Windows's versions of what Unix calls do elsewhere (#25).
#[cfg(any(not(unix), test))]
mod portable;
pub mod report;
pub mod run;
pub mod stream;
pub mod subnet;
pub mod wire;
