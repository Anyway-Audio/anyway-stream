// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The bridge between a sound card and AES67 streams: a host program puts
//! streams from the network on the card's inputs and sends the card's
//! outputs as streams, with the card following the network's clock. The
//! card is a system's, through [`CardHost`] (its owner side) and
//! [`line::CardIo`] (its real-time side); on macOS the crate has the
//! Anyway Card, `MacCard`, driven by `MacBridge`, and on Windows the
//! Anyway Card for Windows (the kernel driver of `windows-driver/`),
//! `WinCard`, driven by `WinBridge`.
//!
//! What a host does, in order:
//!
//! 1. Owns the card: [`Bridge::own`] (on macOS `MacBridge::own`) gives
//!    an [`Owned`] card, which it may
//!    size ([`Owned::set_channels`]) and name ([`Owned::set_names`]) first.
//! 2. Starts the bridge with a [`BridgeConfig`] ([`Owned::start`]): the
//!    interface, the [`ClockPolicy`], and the room ([`Capacity`]) for the
//!    feeds and sends of the whole run.
//! 3. Adds sends ([`Bridge::add_send`], a [`SendSpec`] of card outputs)
//!    and feeds ([`Bridge::add_feed`], a [`FeedSpec`] mapping a stream's
//!    channels onto card inputs), and removes them, while audio runs. The
//!    bridge finds no streams itself: the host describes each feed's stream
//!    ([`Bridge::describe_feed`], [`Bridge::remember_description`]), from
//!    a browser such as [`Browser`].
//! 4. Reads the [`BridgeState`] ([`Bridge::state`]) and drains the
//!    [`Event`]s ([`Bridge::events`]), each [`Told`] the data behind a
//!    line a program would print: the words are the host's.
//! 5. Stops it ([`Bridge::stop`], or by dropping it): the sends withdrawn,
//!    the streams left, the card released.
//!
//! ```no_run
//! # #[cfg(target_os = "macos")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use std::net::Ipv4Addr;
//!
//! use anyway_card_bridge::{
//!     BridgeConfig, Browser, Capacity, ClockPolicy, Event, FeedSpec, Lookup, MacBridge,
//!     SendSpec,
//! };
//!
//! let interface = Ipv4Addr::new(192, 0, 2, 10);
//! let mut owned = MacBridge::own()?;
//! owned.set_channels(8, 8)?;
//! let policy = ClockPolicy::ptp_or_mac(None);
//! let bridge = owned.start(BridgeConfig::new(interface, policy, Capacity::new(4, 4)?))?;
//!
//! // Card outputs 1-2 as the stream "Desk"; the stream "Stage" onto inputs 1-2,
//! // described as the browser finds it.
//! let desk = bridge.add_send(SendSpec::new("Desk", vec![0, 1]))?;
//! let stage = bridge.add_feed(FeedSpec::new("Stage", vec![Some(0), Some(1)]))?;
//! let mut browser = Browser::start(interface, &Lookup::Multicast)?;
//! let mut heard = Vec::new();
//! let found = loop {
//!     browser.poll(&mut heard)?;
//!     heard.clear();
//!     if let Some(found) = browser.find("Stage") {
//!         break found;
//!     }
//! };
//! bridge.describe_feed(stage, Some(found))?;
//!
//! for _ in 0..60 {
//!     for event in bridge.events() {
//!         if let Event::Stopped(why) = event {
//!             eprintln!("stopped: {why:?}");
//!         }
//!     }
//!     let state = bridge.state();
//!     println!("{:?} {:?}", state.clock, bridge.send_description(desk));
//!     std::thread::sleep(std::time::Duration::from_secs(1));
//! }
//! bridge.stop()?;
//! # Ok(())
//! # }
//! # #[cfg(not(target_os = "macos"))]
//! # fn main() {}
//! ```
//!
//! [`Bridge`] and [`Owned`] are built on every system, for any card that
//! implements [`CardHost`]; the Mac's card (`MacCard`, and the names
//! `MacBridge` and `MacOwned`) is macOS only, and the Windows card's
//! (`WinCard`, `WinIo`, `WinBridge`, `WinOwned`) Windows only: the
//! documentation built for each system has them (plain names here, so
//! that it builds for every system).
//!
//! The types of the `anyway-stream` library this crate's own types carry are
//! re-exported here ([`StreamInfo`], [`ClockStatus`], [`Why`]), and so is
//! its browser, to find a stream by name ([`Browser`], [`Lookup`]). Nothing
//! else of `anyway-stream` is: a host that needs more of it (the types inside
//! those, say), and a card implementer (only for the local clock,
//! `anyway_stream::net::local_now_ns`), depends on `anyway-stream` itself, pinned
//! at the version this crate pins (see the README).
//!
//! Variants with one payload, of this crate's own non-exhaustive type or of
//! words, are tuples (`Event::Told(told)`, `BridgeError::Card(words)`);
//! anything that may grow is a struct variant with named fields, marked
//! non-exhaustive (`Stopped::Busy { pid, .. }`).
//!
//! ```
//! use anyway_card_bridge::{Browser, ClockStatus, Lookup, StreamInfo, Why};
//!
//! fn _described(_: Option<StreamInfo>, _: Option<ClockStatus>, _: Why) {}
//! let _: Option<Browser> = None;
//! let _: Option<Lookup> = None;
//! ```
//!
//! Feature `test-support`, for a host's own tests (a host's code never
//! needs it), and **outside the crate's stability promise**: anything it
//! adds may change in any release. It adds constructors of the values the
//! bridge gives a host (`FeedId::for_tests`, `Told::silent` and the like,
//! one for each variant with fields), and the module `fake`: a sound card
//! and a network in memory, to own, size, name, start, feed and stop a
//! bridge on, on every system (`Owned::start_in_memory`).
//!
//! Module [`pipewire`]: the survey and the probe of PipeWire's graph, for
//! cards that live in it. Feature `pipewire` (Linux only) adds what talks
//! to PipeWire itself.

#![warn(missing_docs)]

#[cfg(test)]
mod alloc_count;
mod bridge;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
#[cfg(any(test, feature = "test-support"))]
mod for_tests;
#[cfg(any(test, feature = "test-support"))]
pub use for_tests::on_real_time_thread;
mod host;
pub mod line;
#[cfg(target_os = "macos")]
mod mac;
mod main_thread;
pub mod pipewire;
mod rt;
mod rules;
mod state;
#[cfg(windows)]
mod win;

pub use bridge::{Bridge, Owned};
pub use host::{CardError, CardHost, CardNews, OwnError};
#[cfg(target_os = "macos")]
pub use mac::MacCard;
pub use main_thread::Told;
pub use rt::Capacity;
pub use rules::{
    CardClock, CardFormat, MatchRefusal, RateMismatch, SettleWhy, Silence, Stopped, CARD_RATE,
};
pub use state::{
    BridgeConfig, BridgeError, BridgeState, BridgeThread, ClockPolicy, ClockState, Event, FeedId,
    FeedSpec, FeedState, SendId, SendSpec, SendState, Waiting,
};
#[cfg(windows)]
pub use win::{
    win_card_stats, WinCard, WinCardStats, WinIo, WIN_INPUT_LEAD, WIN_OUTPUT_LAG, WIN_OUTPUT_REACH,
};

/// The bridge on the Anyway Card for macOS.
#[cfg(target_os = "macos")]
pub type MacBridge = Bridge<MacCard>;
/// The Anyway Card for macOS, owned and not yet bridged.
#[cfg(target_os = "macos")]
pub type MacOwned = Owned<MacCard>;
/// The bridge on the Anyway Card for Windows.
#[cfg(windows)]
pub type WinBridge = Bridge<WinCard>;
/// The Anyway Card for Windows, owned and not yet bridged.
#[cfg(windows)]
pub type WinOwned = Owned<WinCard>;

/// The browser that finds streams on the network by name (from
/// `anyway_stream::browse`), for a feed's description
/// ([`Bridge::describe_feed`]), and how it looks ([`Lookup`]).
pub use anyway_stream::browse::{Browser, Lookup};
/// The PTP service's status (from `anyway_stream::ordinary_clock`), as
/// `Bridge::ptp_status` gives it.
pub use anyway_stream::ordinary_clock::ClockStatus;
/// A stream's description (from `anyway_stream::proto::sdp`): what a feed is
/// described by and a send is described as.
pub use anyway_stream::proto::sdp::StreamInfo;
/// Why the library would time a stream by its own packets (from
/// `anyway_stream::receive_session`), as [`Silence::OffClock`] carries it.
pub use anyway_stream::receive_session::Why;

/// Channels on the card: `size` of them from channel `first`, counting
/// from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    /// The first channel, from 1.
    pub first: u32,
    /// How many channels.
    pub size: u32,
}

#[cfg(test)]
mod env_alias;
