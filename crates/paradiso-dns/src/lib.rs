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
//! * [`wire`], legacy: questions and the pointer, service, text and
//!   address records, as `paradiso-proto` has always offered them (it
//!   re-exports this module as `paradiso_proto::dns`).
//!
//! Reading takes bytes from the network: every length, count and
//! pointer is checked, a pointer may only lead back to an earlier name,
//! nothing recurses, a record that cannot be read costs only itself, and
//! what is set aside is bounded ([`MAX_MESSAGE_LEN`], [`MAX_ENTRIES`];
//! see [`Message::parse`]).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod browser;
mod message;
mod name;
pub mod responder;
pub mod sd;
pub mod wire;

pub use message::{
    tiebreak, Edns, Error, Message, Question, Record, RecordData, Txt, CLASS_ANY, CLASS_IN,
    MAX_ENTRIES, MAX_MESSAGE_LEN, TYPE_A, TYPE_AAAA, TYPE_ANY, TYPE_NSEC, TYPE_OPT, TYPE_PTR,
    TYPE_SRV, TYPE_TXT,
};
pub use name::Name;
pub use wire::{MULTICAST, PORT, SERVER_PORT};
