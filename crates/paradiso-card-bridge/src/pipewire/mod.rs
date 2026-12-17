// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! PipeWire, for the cards that live in its graph: the survey of the
//! graph before a card moves it to its rate ([`evaluate`], [`judge`]),
//! and the probe of the move and the watch that follows it
//! ([`MatchProbe`], [`NotDriving`]).
//!
//! What is pure here (the rules, the readers' state machines, the probe)
//! is built on every system, so that its tests run everywhere. What talks
//! to PipeWire (`read`, [`judge`]'s survey) needs Linux and the crate's
//! `pipewire` feature (PipeWire's development files and libclang to
//! build); elsewhere [`judge`] says there is no PipeWire.
//!
//! The `paradiso` command's PipeWire cards (`receive --card`, `send
//! --card`) use the same code.
//!
//! With the feature, on Linux, it also has the Linux bridge host:
//! `PwCard` (a [`CardHost`](crate::CardHost)) and its real-time side
//! `PwIo`, a sound card that exists only in PipeWire, timed by the
//! bridge.

#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod card;
// The host's pure parts: built and tested everywhere, used by the host.
#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
mod pacing;
mod probe;
mod survey;
#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
mod watch;

#[cfg(all(target_os = "linux", feature = "pipewire", feature = "test-support"))]
pub use card::PwCardHooks;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub use card::{PwCard, PwCardConfig, PwIo, MATCH_DISCONNECTS};

pub use probe::{
    MatchProbe, NotDriving, ProbeEvent, MATCH_PROBE_NS, NOT_DRIVING_RUN, START_DEADLINE_NS,
};
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub use survey::read;
pub use survey::{
    evaluate, judge, Next, NodeSeen, NodeState, Own, Survey, SurveyReader, FORCE_RATE, SURVEY_WAIT,
};
