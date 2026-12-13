// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The bridge between the Paradiso sound card for macOS and AES67 streams:
//! the line that keeps the network's media clock a fixed whole number of
//! frames from the card's frame count ([`line`](mod@line)), the decisions about
//! clocks and streams ([`rules`]), the real-time thread that drives the card
//! and the sends ([`rt`]), and the main thread that looks after the receives
//! and the clock ([`main_thread`]), and on macOS the handle a host drives it
//! by (`bridge::Bridge`, with the types of [`state`]).

#[cfg(target_os = "macos")]
pub mod bridge;
pub mod line;
pub mod main_thread;
pub mod rt;
pub mod rules;
pub mod state;

/// Channels on the card: `size` of them from channel `first`, counting
/// from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub first: u32,
    pub size: u32,
}
