// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A sound card and a network in memory, for a host's own tests (feature
//! `test-support`): a bridge is owned on the card ([`FakeHost`],
//! steered and watched through its [`FakeCardHandle`]), sized, named,
//! started on the network ([`FakeNet`], with
//! [`Owned::start_in_memory`](crate::Owned::start_in_memory)), given feeds
//! and sends, and stopped, on every system, with no sound device and no
//! socket. The bridge's own threads run as they do on a real card.
//!
//! **Outside the crate's stability promise**, as all of the feature
//! `test-support`: what is here may change in any release. Not real-time
//! safe either (the card's real-time side takes a lock): test doubles, not
//! models for a card or a network.
//!
//! ```
//! use std::net::Ipv4Addr;
//!
//! use paradiso_card_bridge::fake::{FakeHost, FakeNet};
//! use paradiso_card_bridge::{Bridge, BridgeConfig, Capacity, ClockPolicy, SendSpec};
//!
//! let card = FakeHost::prepare();
//! card.set_most_channels(8);
//! let mut owned = Bridge::<FakeHost>::own().unwrap();
//! owned.set_channels(4, 6).unwrap();
//! assert_eq!(card.channels(), (4, 6));
//!
//! let net = FakeNet::new(&card);
//! let config = BridgeConfig::new(Ipv4Addr::new(192, 0, 2, 1), ClockPolicy::Mac, Capacity::new(1, 1).unwrap());
//! let bridge = owned.start_in_memory(config, net.clone()).unwrap();
//! bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
//! bridge.stop().unwrap();
//! assert_eq!(card.release_order(), ["withdrawn Desk", "io", "host"]);
//! assert_eq!(net.sends(), ["opened Desk", "withdrawn Desk"]);
//! ```

mod card;
mod net;

pub use card::{FakeCardHandle, FakeHost, FakeIo};
pub use net::FakeNet;
#[cfg(test)]
pub(crate) use net::{stream, FakeSend};
