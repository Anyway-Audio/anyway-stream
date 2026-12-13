// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! DNS messages for service discovery: the wire format of RFC 1035 as
//! multicast DNS (RFC 6762) and DNS-SD (RFC 6763) use it. No I/O and no
//! dependencies; `no_std` with `alloc`.
//!
//! * [`wire`]: questions and the pointer, service, text and address
//!   records, as `paradiso-proto` has always offered them (it re-exports
//!   this module as `paradiso_proto::dns`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod wire;
