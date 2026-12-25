// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! AES67 audio over IP.
//!
//! The protocol logic is plain state machines with no I/O, so it can be
//! tested without a network and driven from any runtime:
//!
//! * [`follower`]: follows a PTP grandmaster, on timestamps taken in software
//!   or by the network card
//! * [`timestamping`]: whether a network card can stamp PTP messages in
//!   hardware, bringing its stamps onto the local clock, and steering its clock
//! * [`ordinary_clock`]: follows the best clock, or serves as grandmaster
//! * [`clock`]: maps local time to PTP time, and PTP time to RTP timestamps
//! * [`receiver`]: reorders packets and plays them out against the media clock
//! * [`sender`]: turns audio into RTP packets
//! * [`am824`]: SMPTE ST 2110-31 AM824, AES3 carried transparently: its
//!   channel status, framing and parity
//! * [`playout`], [`capture`] and [`resample`]: connect a sound card whose clock is
//!   not the network's
//! * [`delivery`]: counts what a playout handed to the sound card, frame by
//!   frame, and logs each run of silence with its start and its cause
//! * [`output_guard`]: keeps what reaches a sound card within its full scale
//!   (a sample at +1.0 wraps to full-scale negative on a 24-bit card
//!   otherwise), and silences samples that are not numbers
//! * [`levels`]: the peak and the mean square of each channel a thread
//!   handles, measured only while somebody asks
//! * [`browse`]: looks for streams over SAP and RAVENNA, as one stream of events
//! * [`discovery`]: tracks the streams announced over SAP
//! * [`ravenna`]: finds the streams RAVENNA devices list over DNS-SD and RTSP
//! * [`describe_server`]: serves this host's own stream descriptions over
//!   HTTP and RTSP, and lists them the RAVENNA way
//! * [`ring`]: shares audio with a sound card's callback without locks
//! * [`stream_clock`]: recovers a stream's clock from its own packets, for a
//!   receiver that cannot follow PTP
//! * [`anchor`]: the media clock offset a stream is played with, and when its
//!   timestamps stop agreeing with it (a sender restarted on a new one)
//! * [`media_clock`]: what a description says a stream's media clock is
//!   (`mediaclk:direct=` or `mediaclk:sender`)
//! * [`link_session`]: an audio link between two sites over a private network or
//!   a VPN, with lost packets asked for again
//!
//! [`net`] and [`ptp_service`] connect those to real sockets and threads, and
//! [`receive_session`] and [`send_session`] run a whole stream on them,
//! [`relay`] sends channels of received streams on, and
//! [`redescribe`] reads a stream's description again from where it came from;
//! [`realtime`] gets those threads scheduled on time, and [`sleep`] notices
//! that the machine slept, which the local clock cannot.

#![deny(missing_docs)]

pub mod am824;
pub mod anchor;
pub mod browse;
pub mod capture;
pub mod clock;
pub mod delivery;
pub mod describe_server;
pub mod discovery;
pub mod follower;
mod frame_guard;
mod identity_claim;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub mod judged;
mod leg_watch;
pub mod levels;
pub mod link;
pub mod link_session;
pub mod media_clock;
mod merge;
pub mod net;
pub mod ordinary_clock;
pub mod output_guard;
pub mod peer_delay;
pub mod phc_tools;
pub mod playout;
mod ptp_management;
pub mod ptp_service;
pub mod ravenna;
pub mod realtime;
pub mod receive_session;
pub mod receiver;
pub mod redescribe;
pub mod relay;
pub mod resample;
pub mod ring;
pub mod send_session;
pub mod sender;
pub mod sleep;
#[cfg(test)]
mod stamp_alike;
mod stamp_line;
// The copy without the quick path has it switched off with a bound that is
// the largest number: a comparison that is never true, on purpose.
#[cfg(test)]
#[allow(dead_code, clippy::absurd_extreme_comparisons)]
mod stamp_noquick;
#[cfg(test)]
#[allow(dead_code)]
mod stamp_old;
pub mod steadiness;
// The SRTP packet transform, not yet used by any session (feature `srtp`).
#[cfg(feature = "srtp")]
mod srtp;
pub mod stream_clock;
pub mod sync_watch;
pub mod timestamping;
#[cfg(windows)]
mod windows;

/// The compliance switch (`--conformance`): its registry, setting and
/// resolver, and the clockIdentity plan.
pub use anyway_conformance as conformance;
pub use anyway_stream_proto as proto;

// Test settings read under their new and old names (shared with other crates).
#[cfg(any(test, feature = "test-hooks"))]
mod env_alias;

#[cfg(test)]
mod stamp_attack;
