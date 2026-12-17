// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! [`CardHost`]: a system's sound card as the bridge's threads that are
//! not real time use it (taking it, sizing it, naming its channels,
//! keeping the claim alive), beside its real-time side, [`CardIo`].

use std::fmt;
use std::task::Poll;

use crate::line::{CardIo, Reattach};
use crate::rules::{MatchRefusal, CARD_RATE};
use crate::state::BridgeError;

/// A system's sound card, as the bridge's threads that are not real time use it.
///
/// What an implementation must keep to:
///
/// - **Threads.** Before start every method is called on the host's thread
///   (through [`Owned`](crate::Owned)). At start the value moves to the
///   bridge's main thread, which keeps it until the bridge stops (hence
///   `Send`): a system whose objects cannot move between threads keeps
///   them on a thread of its own and makes this a handle to it. After start
///   [`CardHost::set_channels`] and [`CardHost::set_names`] are called on
///   that main thread, which makes no pass while they run: they must return
///   quickly, once the request is accepted, and never wait for the change
///   to land (the bridge waits for it, see below).
/// - **The real-time side** ([`CardHost::io`], called once, at start)
///   goes to the real-time thread. A card whose size changed, or whose
///   names changed if that remakes its channels, must from then on answer
///   [`Stale`](crate::line::Stale) to that side's
///   [`CardIo::write_input`]/[`CardIo::read_output`]; it then attaches
///   again ([`Reattach`]) and reports the new counts, which the bridge
///   waits for after a resize.
/// - **Stop.** The sends are withdrawn and the real-time side dropped
///   first, then this. Whether the claim on the card is held by this or by
///   the real-time side is the implementation's business.
pub trait CardHost: Sized + Send + 'static {
    /// The real-time side of the same card.
    type Io: CardIo + Reattach + Send + 'static;

    /// Takes the card for this process. (A card that must be told
    /// something first is built by the host and given to
    /// [`Owned::new`](crate::Owned::new).)
    fn own() -> Result<Self, OwnError>;
    /// Channels now: (inputs, outputs). After [`CardHost::io`] it may give
    /// the counts at hand-over: the bridge reads the real-time side's then.
    fn channels(&self) -> (usize, usize);
    /// The most channels a side can have (Mac: 256).
    fn most_channels(&self) -> usize;
    /// Asks for a new size. The real-time side sees the card go stale and
    /// attaches again.
    ///
    /// Before start (`io` not yet called) it returns when the card has the
    /// new size, or [`CardError::TimedOut`] after its own time limit. After
    /// start it returns as soon as the request is accepted.
    fn set_channels(&mut self, inputs: usize, outputs: usize) -> Result<(), CardError>;
    /// Names the channels given, (channel, name) with channels counted from
    /// 1 as the bridge's host counts them, on each side; an empty name
    /// clears that channel's. Every other channel keeps its name. An
    /// implementation whose channels must be remade to be renamed keeps
    /// its own table of names and remakes them from it (and may make the
    /// card stale, as a resize does).
    fn set_names(
        &mut self,
        inputs: &[(u32, String)],
        outputs: &[(u32, String)],
    ) -> Result<(), CardError>;
    /// Clears every channel's name.
    fn clear_names(&mut self) -> Result<(), CardError>;
    /// The rate the card runs at now, in Hz. By default [`CARD_RATE`]
    /// (48 kHz).
    fn rate(&self) -> u32 {
        CARD_RATE
    }
    /// Asks the card to run at `rate` Hz (one of the rates a stream is
    /// sent at). Called before start: the bridge asks it, on the host's
    /// thread, when [`BridgeConfig::rate`](crate::BridgeConfig::rate) is
    /// not [`CardHost::rate`], and does not start if it is refused (the
    /// bridge converts no rate). `set_rate` is also called while the
    /// bridge is stopped for a re-rate: under
    /// [`RateMismatch::Match`](crate::RateMismatch::Match), on the
    /// bridge's main thread, with the real-time thread stopped (nothing
    /// reads or writes the real-time side meanwhile) and no send running;
    /// the real-time side, handed over at start, is run again afterwards,
    /// and an error keeps the card at its rate: [`CardError::Refused`] as
    /// [`MatchRefusal::NotOffered`](crate::MatchRefusal::NotOffered) (the
    /// card does not run at that rate), any other as
    /// [`MatchRefusal::Failed`](crate::MatchRefusal::Failed), with its
    /// words (the card could not be moved: a node that could not be made
    /// again, say).
    /// It returns when the card runs at `rate` (from then on
    /// [`CardHost::rate`] gives it, and the real-time side's frames count
    /// at it), or with why not. By default only the rate the card has is
    /// taken ([`CardError::Refused`] otherwise).
    fn set_rate(&mut self, rate: u32) -> Result<(), CardError> {
        match rate == self.rate() {
            true => Ok(()),
            false => Err(CardError::refused(format!(
                "this card runs at {} Hz only, not {rate} Hz",
                self.rate()
            ))),
        }
    }

    /// Whether the card offers `rate` Hz: asked, under
    /// [`RateMismatch::Match`](crate::RateMismatch::Match), before the
    /// bridge stops its real-time thread to ask [`CardHost::set_rate`]. A
    /// rate it does not offer is refused
    /// ([`MatchRefusal::NotOffered`](crate::MatchRefusal::NotOffered))
    /// with the real-time thread left running. Saying yes is not a
    /// promise: `set_rate` may still refuse. By default only the rate the
    /// card has, as `set_rate`'s default takes. A host that overrides
    /// `set_rate` must override `offers` too, with the rates its card
    /// really takes: by default match never moves it.
    fn offers(&self, rate: u32) -> bool {
        rate == self.rate()
    }
    /// Whether the card's sound server lets the card move to `rate` now:
    /// asked under [`RateMismatch::Match`](crate::RateMismatch::Match)
    /// once [`CardHost::offers`] said yes, before the bridge stops its
    /// real-time thread. A host whose card shares a graph with other
    /// programs (a PipeWire node) surveys it here, at each re-rate
    /// (resampler-design §4.2, §5.2), and refuses with why
    /// ([`MatchRefusal::shared_graph`], [`MatchRefusal::forced_by_user`],
    /// or [`MatchRefusal::failed`] when the survey itself failed): the card
    /// keeps its rate, the real-time thread left running.
    ///
    /// It must return at once: the bridge's passes wait. A survey that
    /// takes longer (a sound server's round trips, up to its own time
    /// limit) runs elsewhere and answers [`Poll::Pending`] until it is
    /// done: the bridge moves nothing then, and asks again on a later pass
    /// for as long as the feed still asks for the rate (its stream heard,
    /// no send started meanwhile: a send started while the survey runs
    /// refuses the move, [`MatchRefusal::Sends`]). An answer is for one
    /// move: the next move is surveyed again. By default yes, at once.
    fn may_move(&mut self, rate: u32) -> Poll<Result<(), MatchRefusal>> {
        let _ = rate;
        Poll::Ready(Ok(()))
    }
    /// Whether the host must make its card again now, with the bridge's
    /// real-time thread kept off the card while it does
    /// ([`CardHost::remake`]): asked by the bridge's main thread once a
    /// pass after start, before [`CardHost::news`], so it must return at
    /// once. For a card whose sound server did not take a move (a
    /// PipeWire node made with a forced rate the graph did not take, made
    /// again without the force). By default no.
    fn remake_due(&mut self) -> bool {
        false
    }
    /// Makes the card again, once [`CardHost::remake_due`] said so: called
    /// on the bridge's main thread with the real-time thread **parked**,
    /// calling nothing of the real-time side ([`CardIo`]) until this
    /// returns, and then going on with the same real-time side (its sends
    /// and feeds kept; to them it is a stall). So the host may free and
    /// remake what that side uses, as long as that side finds the new
    /// objects when it runs again. Should the real-time thread not park
    /// in time (it is attaching the card again, say), the bridge does not
    /// call this, and asks [`CardHost::remake_due`] again on the next pass.
    /// A host that remakes counts it ([`CardHost::remakes`]). An error is
    /// the host's to show ([`CardHost::trouble`]); the bridge runs on. By
    /// default nothing.
    fn remake(&mut self) -> Result<(), CardError> {
        Ok(())
    }
    /// Times the host made its card again since it was owned: to move it
    /// ([`CardHost::set_rate`] on a host whose card is made again at
    /// another rate, which disconnects the programs using it), or after a
    /// move its sound server did not take ([`CardNews::NotTaken`]). Read
    /// by the bridge once a pass after start, into
    /// [`BridgeState::remakes`](crate::BridgeState::remakes); a count
    /// higher after `set_rate` than before says the move made the card
    /// again ([`Told::Matched`](crate::Told::Matched)`::remade`). By
    /// default 0.
    fn remakes(&self) -> u64 {
        0
    }
    /// What the card's sound server did since this was last asked, one
    /// piece at a time, oldest first: asked by the bridge's main thread
    /// after start, once a pass and up to a few times in it, so it must
    /// return at once. Each is told
    /// ([`Told::GraphStayed`](crate::Told::GraphStayed),
    /// [`Told::MatchLost`](crate::Told::MatchLost),
    /// [`Told::MatchRegained`](crate::Told::MatchRegained),
    /// [`Told::NotDriving`](crate::Told::NotDriving)); the bridge runs on.
    /// By default nothing.
    fn news(&mut self) -> Option<CardNews> {
        None
    }
    /// Called by the bridge between its calls and during its waits before
    /// start (every 100 ms today), for cards whose claim can go stale. Once
    /// started, the real-time side keeps the claim alive. By default nothing.
    fn beat(&self) {}
    /// Hands the real-time side to the engine's thread. Called once, at
    /// start. (A card whose system objects can be made again while it runs
    /// hands it no raw handle to them without a fence: see [`CardIo`].)
    fn io(&mut self) -> Result<Self::Io, CardError>;
    /// What is wrong with the card now, if anything, in its words: a
    /// trouble the real-time side cannot say (its server gone, a format
    /// refused, its node removed by a user). Called by the bridge's main
    /// thread once a pass of its own after start (every 50 ms), so it must
    /// return at once. A trouble is shown in the state
    /// ([`BridgeState::card_trouble`](crate::BridgeState::card_trouble),
    /// cleared when this next gives `None`) and told as an event
    /// ([`Told::CardTrouble`](crate::Told::CardTrouble)) when it is not
    /// what was shown already, never once a pass; the bridge runs on. Keep
    /// the words stable while the trouble is the same: words with a count
    /// or a time in them change every pass and are told every pass (20
    /// events a second). By default none.
    fn trouble(&mut self) -> Option<CardError> {
        None
    }
}

/// What a card's sound server did, as the host saw it
/// ([`CardHost::news`]): for a card in a graph shared with other programs
/// (a PipeWire node), whose rate the server, not the card, chooses
/// (resampler-design §5.3 to §5.5).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CardNews {
    /// After a move, the server's graph did not come to the card's rate
    /// within the host's probe and stays at `graph` Hz: the host made the
    /// card again at its new rate without forcing the graph (counted in
    /// [`CardHost::remakes`]), and the server converts between them.
    NotTaken {
        /// The graph's rate, in Hz.
        graph: u32,
    },
    /// After the graph came to the card's rate, something moved it to
    /// `graph` Hz (another program's force, or the user's): the server
    /// converts. The card keeps its rate.
    MatchLost {
        /// The graph's rate now, in Hz.
        graph: u32,
    },
    /// The graph is back at the card's rate.
    MatchRegained,
    /// The card has not driven its graph for a run of cycles: another
    /// device's clock times it, and its drift against the network shows
    /// as dropped and padded blocks.
    NotDriving,
    /// After a move, the card made with the forced rate did not start
    /// within the host's deadline, so the force is taken as not taken:
    /// the host made it again at its new rate without forcing the graph
    /// (counted in [`CardHost::remakes`]), and the server converts
    /// between them if their rates differ.
    NotStarted,
    /// The card moved although other programs were using its sound server,
    /// because the host was told to go ahead regardless (`paradiso`'s
    /// `--force-shared-rate`): `programs` names what was running, as the
    /// host's survey found it. Told after the move.
    SharedGraphOverridden {
        /// What was running, in the survey's words.
        programs: Vec<String>,
    },
}

/// Why [`CardHost::own`] could not take the card.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OwnError {
    /// There is no such card here (on the Mac: the driver is not
    /// installed; elsewhere, no sound server reachable, say). The bridge
    /// gives [`BridgeError::NotInstalled`].
    Missing,
    /// Another program owns the card: this process, if the card knows it
    /// ([`OwnError::owned`] builds it). The bridge gives
    /// [`BridgeError::Owned`].
    #[non_exhaustive]
    Owned {
        /// The process that owns it, if known.
        pid: Option<u32>,
    },
    /// Anything else, in the system's words. The bridge gives
    /// [`BridgeError::Card`].
    Other(String),
}

impl OwnError {
    /// [`OwnError::Owned`]: another program (`pid`, if known) owns the card.
    pub fn owned(pid: Option<u32>) -> OwnError {
        OwnError::Owned { pid }
    }
}

impl fmt::Display for OwnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OwnError::Missing => f.write_str("there is no such card here"),
            OwnError::Owned { pid: Some(pid) } => {
                write!(f, "another program (pid {pid}) has the card")
            }
            OwnError::Owned { pid: None } => f.write_str("another program has the card"),
            OwnError::Other(words) => f.write_str(words),
        }
    }
}

impl std::error::Error for OwnError {}

impl From<OwnError> for BridgeError {
    fn from(error: OwnError) -> BridgeError {
        match error {
            OwnError::Missing => BridgeError::NotInstalled,
            OwnError::Owned { pid } => BridgeError::Owned { pid },
            OwnError::Other(words) => BridgeError::Card(words),
        }
    }
}

/// Why a card refused a call of [`CardHost`]. Each kind has a
/// constructor, for a card outside this crate.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CardError {
    /// The card said no, in its words. The bridge gives
    /// [`BridgeError::Card`].
    Refused(String),
    /// The change did not land within the card's own time limit (a resize
    /// before start). The bridge gives [`BridgeError::ResizeTimedOut`].
    TimedOut,
    /// Another program has the card (`pid`, if known). The bridge gives
    /// [`BridgeError::Owned`].
    #[non_exhaustive]
    Owned {
        /// The process that has it, if known.
        pid: Option<u32>,
    },
    /// Anything else, in the system's words. The bridge gives
    /// [`BridgeError::Card`].
    Other(String),
}

impl CardError {
    /// [`CardError::Refused`].
    pub fn refused(words: impl Into<String>) -> CardError {
        CardError::Refused(words.into())
    }

    /// [`CardError::TimedOut`].
    pub fn timed_out() -> CardError {
        CardError::TimedOut
    }

    /// [`CardError::Owned`].
    pub fn owned(pid: Option<u32>) -> CardError {
        CardError::Owned { pid }
    }

    /// [`CardError::Other`].
    pub fn other(words: impl Into<String>) -> CardError {
        CardError::Other(words.into())
    }

    /// The bridge's error for this, for a call asking for (inputs,
    /// outputs) `asked` where it is a resize (`grow`: asked by the bridge
    /// itself, for a feed or a send): [`BridgeError::ResizeTimedOut`] for a
    /// time-out there, [`BridgeError::Owned`], else [`BridgeError::Card`].
    pub(crate) fn into_bridge(self, resize: Option<((u32, u32), bool)>) -> BridgeError {
        match (self, resize) {
            (CardError::TimedOut, Some((asked, grow))) => {
                BridgeError::ResizeTimedOut { asked, grow }
            }
            (CardError::Owned { pid }, _) => BridgeError::Owned { pid },
            (CardError::Refused(words) | CardError::Other(words), _) => BridgeError::Card(words),
            (error, None) => BridgeError::Card(error.to_string()),
        }
    }
}

impl fmt::Display for CardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CardError::Refused(words) | CardError::Other(words) => f.write_str(words),
            CardError::TimedOut => f.write_str("the change did not land in the card's time"),
            CardError::Owned { pid: Some(pid) } => {
                write!(f, "another program (pid {pid}) has the card")
            }
            CardError::Owned { pid: None } => f.write_str("another program has the card"),
        }
    }
}

impl std::error::Error for CardError {}

impl From<CardError> for BridgeError {
    /// A card's refusal of a call that is not a resize.
    fn from(error: CardError) -> BridgeError {
        error.into_bridge(None)
    }
}
