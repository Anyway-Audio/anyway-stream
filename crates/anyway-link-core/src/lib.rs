// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The logic of an audio link between two sites, with no I/O: no sockets,
//! no clock reads, no threads. The caller hands in datagrams and the time
//! (nanoseconds on any clock that only goes forward) and takes out
//! datagrams to send.
//!
//! * [`address`]: which addresses a link may use: private and VPN ones only
//! * [`session`]: calling, answering, keeping and ending a link
//! * [`wire`]: the link's own messages
//! * [`rtcp`]: sender and receiver reports, and requests for lost packets
//!   (RFC 3550, RFC 4585)
//! * [`history`]: the packets sent, kept to be sent again, and the cap on
//!   how much is sent again
//! * [`timeline`]: RTP sequence numbers and timestamps as packet numbers
//! * [`repair`]: which packets are missing, when to ask for them again, and
//!   which were never heard
//! * [`delay`]: the delay, measured at the start and then held
//! * [`breaker`]: stopping a stream the line cannot carry
//! * [`status`]: the link's state in words
//!
//! Every buffer is allocated when it is made, and its size follows from the
//! caller's own settings, never from what the network sends.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod address;
pub mod breaker;
pub mod delay;
pub mod history;
mod proof;
pub mod repair;
pub mod rtcp;
pub mod session;
pub mod status;
pub mod timeline;
pub mod wire;

/// Nanoseconds in a millisecond.
pub const MS: i64 = 1_000_000;
/// Nanoseconds in a second.
pub const SECOND: i64 = 1_000 * MS;
