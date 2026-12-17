// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Layout of the memory region shared by the Paradiso sound card (the Core
//! Audio plug-in on macOS, the kernel driver on Windows) and an ordinary
//! program. Plain numbers only; no dependency on the paradiso crates.
//!
//! Without the default `std` feature the crate is `no_std`: the rings, the
//! clock and [`KernelView`] remain (the Windows driver links them);
//! `names` and the pid claim (`Region::claim`) need `std`.

#![cfg_attr(not(any(feature = "std", test)), no_std)]

// With `std` the clock's floor and sqrt are std's; without it they are
// libm's, behind the `libm` feature.
#[cfg(not(any(feature = "std", feature = "libm")))]
compile_error!("paradiso-card-layout needs the `std` feature or, without it, `libm`");
#[cfg(all(feature = "std", feature = "libm"))]
use libm as _;

mod clock;
mod kernel;
#[cfg(feature = "std")]
pub mod names;
#[cfg(feature = "std")]
mod owner;
mod region;
mod ring;

pub use clock::{
    CardClock, CardTime, ClockTarget, HEARTBEAT_AHEAD_SECS, MAX_CORRECTION_PPM, MAX_PPM, MAX_STEPS,
    SLEW_PPM, STALE_TICKS_SECS, ZERO_PERIOD,
};
pub use kernel::{KernelView, KERNEL_VIEW_BYTES};
#[cfg(feature = "std")]
pub use owner::{Busy, OWNER_SILENT_SECS};
pub use region::{
    offsets, valid_channels, Init, InitError, OpenError, Region, Timing, FLAG_KERNEL_CLAIM,
    HOST_CLOCK_MACH, HOST_CLOCK_QPC, LAYOUT_VERSION, MAC_INPUT_LEAD, MAC_OUTPUT_LAG, MAX_CHANNELS,
    MAX_TIMING_FRAMES, MIN_CHANNELS, REGION_BYTES, RING_FRAMES, SAMPLE_RATE, SHM_NAME,
};
pub use ring::Reconfigured;
