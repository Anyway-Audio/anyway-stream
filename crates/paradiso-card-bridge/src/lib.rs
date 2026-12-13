// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The bridge between the Paradiso sound card for macOS and AES67 streams:
//! the line that keeps the network's media clock a fixed whole number of
//! frames from the card's frame count ([`line`]), and the decisions about
//! clocks and streams ([`rules`]).

pub mod line;
pub mod rules;
