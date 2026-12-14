// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! [`CardHost`]: a system's sound card as the bridge's threads that are
//! not real time use it (taking it, sizing it, naming its channels,
//! keeping the claim alive), beside its real-time side, [`CardIo`].

use std::fmt;

use crate::line::{CardIo, Reattach};
use crate::state::BridgeError;

/// A system's sound card, as the bridge's threads that are not real time use it.
///
/// Before start the bridge calls it from the host's thread (through
/// [`Owned`](crate::Owned)); once started, from the bridge's main thread,
/// which keeps it until the bridge stops, while the real-time side
/// ([`CardHost::io`]) goes to the real-time thread. On stop the real-time
/// side is dropped first, after the sends are withdrawn, then this.
pub trait CardHost: Sized + Send + 'static {
    /// The real-time side of the same card.
    type Io: CardIo + Reattach + Send + 'static;

    /// Takes the card for this process.
    fn own() -> Result<Self, OwnError>;
    /// Channels now: (inputs, outputs).
    fn channels(&self) -> (usize, usize);
    /// The most channels a side can have (Mac: 256).
    fn most_channels(&self) -> usize;
    /// Asks for a new size. The real-time side sees the card go stale and
    /// attaches again.
    ///
    /// Before start ([`CardHost::io`] not yet called) it returns when the
    /// card has the new size, or an error after its own time limit. After
    /// start it returns when the request is accepted: a card whose size
    /// changed must answer [`Stale`](crate::line::Stale) to the real-time
    /// side, which attaches again and reports the new counts
    /// ([`Reattach`]); the bridge waits for those.
    fn set_channels(&mut self, inputs: usize, outputs: usize) -> Result<(), CardError>;
    /// Names the channels: `inputs[i]` names input `i + 1`, and so for the
    /// outputs; an empty name clears one. Channels past the lists keep
    /// theirs. An implementation may make the card stale, as a resize does.
    fn set_names(&mut self, inputs: &[String], outputs: &[String]) -> Result<(), CardError>;
    /// Clears every channel's name.
    fn clear_names(&mut self) -> Result<(), CardError>;
    /// Called by the bridge between its calls and during its waits before
    /// start (every 100 ms today), for cards whose claim can go stale. Once
    /// started, the real-time side keeps the claim alive. By default nothing.
    fn beat(&self) {}
    /// Hands the real-time side to the engine's thread. Called once, at start.
    fn io(&mut self) -> Result<Self::Io, CardError>;
}

/// Why [`CardHost::own`] could not take the card.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OwnError {
    /// There is no such card here (on the Mac: the driver is not
    /// installed; elsewhere, no sound server reachable, say). The bridge
    /// gives [`BridgeError::NotInstalled`].
    Missing,
    /// Another program owns the card: this process, if the card knows it.
    /// The bridge gives [`BridgeError::Owned`].
    #[non_exhaustive]
    Owned {
        /// The process that owns it, if known.
        pid: Option<u32>,
    },
    /// Anything else, in the system's words. The bridge gives
    /// [`BridgeError::Card`].
    Other(String),
}

impl From<OwnError> for BridgeError {
    fn from(error: OwnError) -> BridgeError {
        match error {
            OwnError::Missing => BridgeError::NotInstalled,
            OwnError::Owned { pid } => BridgeError::Owned { pid },
            OwnError::Other(words) => BridgeError::Card(words),
        }
    }
}

/// A card refused a call of [`CardHost`], in its own words. The bridge
/// gives it as [`BridgeError::Card`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardError(pub String);

impl fmt::Display for CardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CardError {}

impl From<CardError> for BridgeError {
    fn from(CardError(words): CardError) -> BridgeError {
        BridgeError::Card(words)
    }
}
