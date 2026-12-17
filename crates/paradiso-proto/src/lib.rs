// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Wire formats used by AES67, with no I/O. Its one dependency is
//! `paradiso-dns`, which holds the DNS messages.
//!
//! * [`rtp`]: the RTP fixed header (RFC 3550)
//! * [`pcm`]: L16, L20 and L24 linear PCM payloads (RFC 3551, RFC 3190), and Paradiso's 32-bit float
//! * [`am824`]: the SMPTE ST 2110-31 AM824 subframe layout (clause 5.4)
//! * [`sdp`]: session descriptions, with the AES67 clock attributes (RFC 4566, RFC 7273)
//! * [`sap`]: session announcements (RFC 2974)
//! * [`ptp`]: IEEE 1588-2008 (PTPv2) messages
//! * [`dns`]: multicast DNS messages, for finding RAVENNA sessions (RFC 6762, RFC 6763);
//!   `paradiso_dns::wire`, re-exported
//! * [`rtsp`]: fetching a session description over RTSP (RFC 2326)

#![deny(missing_docs)]

/// The module moved to the crate `paradiso-dns`; it is the same module,
/// so its types are the same types.
pub use paradiso_dns::wire as dns;
pub mod am824;
pub mod pcm;
pub mod ptp;
pub mod rtp;
pub mod rtsp;
pub mod sap;
pub mod sdp;
pub use paradiso_dns::text;
