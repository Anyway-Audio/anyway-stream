//! Layout of the memory region shared by the Paradiso Core Audio plug-in and
//! an ordinary program. Plain numbers only; no dependency on the paradiso crates.

mod clock;
mod region;
mod ring;

pub use clock::{CardClock, CardTime, ClockTarget, MAX_PPM, STALE_TICKS_SECS, ZERO_PERIOD};
pub use region::{
    valid_channels, OpenError, Region, LAYOUT_VERSION, MAX_CHANNELS, MIN_CHANNELS, REGION_BYTES,
    RING_FRAMES, SAMPLE_RATE, SHM_NAME,
};
pub use ring::Reconfigured;
