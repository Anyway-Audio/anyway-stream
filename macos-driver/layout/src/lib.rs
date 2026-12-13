//! Layout of the memory region shared by the Paradiso Core Audio plug-in and
//! an ordinary program. Plain numbers only; no dependency on the paradiso crates.

mod region;
mod ring;

pub use region::{
    valid_channels, OpenError, Region, LAYOUT_VERSION, MAX_CHANNELS, MIN_CHANNELS, REGION_BYTES,
    RING_FRAMES, SAMPLE_RATE, SHM_NAME,
};
pub use ring::Reconfigured;
