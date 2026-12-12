//! Wire formats used by AES67, with no I/O and no dependencies.
//!
//! * [`rtp`]: the RTP fixed header (RFC 3550)
//! * [`pcm`]: L16 and L24 linear PCM payloads (RFC 3551, RFC 3190)
//! * [`sdp`]: session descriptions, with the AES67 clock attributes (RFC 4566, RFC 7273)
//! * [`sap`]: session announcements (RFC 2974)
//! * [`ptp`]: IEEE 1588-2008 (PTPv2) messages

pub mod pcm;
pub mod ptp;
pub mod rtp;
pub mod sap;
pub mod sdp;
