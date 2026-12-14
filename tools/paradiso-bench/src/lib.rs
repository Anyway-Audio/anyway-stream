// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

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
