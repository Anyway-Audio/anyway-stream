// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Layout of the memory region shared by the Anyway Stream Core Audio plug-in and
//! an ordinary program. Plain numbers only; no dependency on the anyway-stream crates.

mod access;
mod clock;
mod guard;
pub mod names;
mod owner;
mod region;
mod ring;

pub use access::{
    may_access, unwrap_name, wrap_name, AccessName, ACCESS_NAME_LEN, ACCESS_PREFIX,
    ACCESS_RANDOM_BITS, ACCESS_RANDOM_BYTES, LEGACY_SHM_NAME, NONCE_BYTES, SHM_NAME_MAX,
};
pub use clock::{
    CardClock, CardTime, ClockTarget, HEARTBEAT_AHEAD_SECS, MAX_CORRECTION_PPM, MAX_PPM, SLEW_PPM,
    STALE_TICKS_SECS, ZERO_PERIOD,
};
pub use guard::{ConsoleGuard, ConsoleWatch, Look, LEASE_NS, UNKNOWN_FOR_A_CHANGE_NS};
pub use owner::{Busy, OWNER_SILENT_SECS};
pub use region::{
    valid_channels, OpenError, Region, LAYOUT_VERSION, MAX_CHANNELS, MIN_CHANNELS, REGION_BYTES,
    RING_FRAMES, SAMPLE_RATE,
};
pub use ring::Reconfigured;
