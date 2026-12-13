// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Layout of the memory region shared by the Paradiso Core Audio plug-in and
//! an ordinary program. Plain numbers only; no dependency on the paradiso crates.

mod clock;
pub mod names;
mod owner;
mod region;
mod ring;

pub use clock::{
    CardClock, CardTime, ClockTarget, HEARTBEAT_AHEAD_SECS, MAX_CORRECTION_PPM, MAX_PPM, SLEW_PPM,
    STALE_TICKS_SECS, ZERO_PERIOD,
};
pub use owner::{Busy, OWNER_SILENT_SECS};
pub use region::{
    valid_channels, OpenError, Region, LAYOUT_VERSION, MAX_CHANNELS, MIN_CHANNELS, REGION_BYTES,
    RING_FRAMES, SAMPLE_RATE, SHM_NAME,
};
pub use ring::Reconfigured;
