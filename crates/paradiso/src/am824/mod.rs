// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! SMPTE ST 2110-31 AM824: AES3 carried transparently over RTP, and what
//! its bits mean.
//!
//! `paradiso_proto::am824::Subframe` holds the word layout of ST 2110-31
//! 5.4 and nothing else. This module adds what AES3 says of those bits:
//! channel status ([`ChannelStatus`], AES3-2), parity ([`parity_ok`],
//! AES3-3 4.9), [`Am824Writer`], which makes a stream from PCM with
//! valid AES3 framing, and [`Am824Reader`], which plays a received stream
//! as PCM only while its AES3 signals say they carry PCM, failing closed.
//! The reader publishes each subframe sequence's channel status and each
//! signal's mute state on a [`StatusBoard`], read from any thread through a
//! [`StatusReader`].
//!
//! Clause numbers are of SMPTE ST 2110-31:2022, AES3-1-2009, AES3-2-2009
//! and AES3-3-2009 (all r2019), and SMPTE ST 337:2015.

mod board;
mod reader;
mod st337;
mod status;
mod writer;

pub use board::{FallbackReason, PairReason, PairState, SequenceStatus, StatusBoard, StatusReader};
pub use reader::{Am824Counts, Am824Reader, DECAY_FRAMES, FALLBACK_FRAMES, ST337_HOLD_FRAMES};
pub use status::{crcc, parity_ok, ChannelStatus};
pub use writer::Am824Writer;

/// Frames in an AES3 block: one channel-status bit each (AES3-2 5.2).
pub const BLOCK_FRAMES: usize = 192;
