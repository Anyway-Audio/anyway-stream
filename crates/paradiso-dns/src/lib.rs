// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! DNS messages for service discovery: the wire format of RFC 1035 as
//! multicast DNS (RFC 6762) and DNS-SD (RFC 6763) use it. No I/O and no
//! dependencies; `no_std` with `alloc`.
//!
//! * At the root: [`Message`], with its four sections kept apart, and
//!   records of type A, AAAA, PTR, SRV, TXT (as bytes) and NSEC, any
//!   other kept as its bytes ([`RecordData::Other`]); names compressed on
//!   writing; [`Record::canonical_cmp`] and [`tiebreak`], the order
//!   simultaneous probes are settled by (RFC 6762 §8.2).
//! * [`wire`]: questions and the pointer, service, text and address
//!   records, as `paradiso-proto` has always offered them (it re-exports
//!   this module as `paradiso_proto::dns`).
//!
//! Reading takes bytes from the network: every length, count and
//! pointer is checked, a pointer may only lead back to an earlier name,
//! nothing recurses, and room is made only for what the bytes can hold.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod message;
mod name;
pub mod wire;

pub use message::{
    tiebreak, Error, Message, Question, Record, RecordData, Txt, CLASS_ANY, CLASS_IN, TYPE_A,
    TYPE_AAAA, TYPE_ANY, TYPE_NSEC, TYPE_PTR, TYPE_SRV, TYPE_TXT,
};
pub use name::Name;
pub use wire::{MULTICAST, PORT, SERVER_PORT};
