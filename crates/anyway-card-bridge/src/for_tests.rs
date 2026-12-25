// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Constructors of the values the bridge gives a host, for a host's own
//! tests (feature `test-support`): outside this crate a variant with fields
//! cannot be built by its name, so that fields can be added to it later.
//! Each takes the variant's fields in order.
//!
//! This feature is outside the crate's stability promise: when a variant
//! gains a field, its constructor here gains an argument.

use std::sync::OnceLock;

use anyway_stream::proto::sdp::StreamInfo;
use anyway_stream::receive_session::Why;

use crate::main_thread::Told;
use crate::rules::{CardClock, MatchRefusal, SettleWhy, Silence, Stopped};
use crate::state::{BridgeError, BridgeThread, ClockState, FeedId, FeedState, SendId, Waiting};
use crate::Span;

impl Told {
    /// [`Told::Silent`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn silent(
        feed: FeedId,
        name: impl Into<String>,
        found: Option<StreamInfo>,
        range: Span,
        silence: Silence,
    ) -> Told {
        let name = name.into();
        Told::Silent {
            feed,
            name,
            found,
            range,
            silence,
        }
    }

    /// [`Told::LateLockTooNoisy`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn late_lock_too_noisy(jitter_ns: f64, kept: CardClock) -> Told {
        Told::LateLockTooNoisy { jitter_ns, kept }
    }

    /// [`Told::TookPtp`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn took_ptp(grandmaster: impl Into<String>, has_sends: bool) -> Told {
        let grandmaster = grandmaster.into();
        Told::TookPtp {
            grandmaster,
            has_sends,
        }
    }

    /// [`Told::PtpLost`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn ptp_lost(grandmaster: impl Into<String>) -> Told {
        let grandmaster = grandmaster.into();
        Told::PtpLost { grandmaster }
    }

    /// [`Told::PtpAgain`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn ptp_again(grandmaster: impl Into<String>) -> Told {
        let grandmaster = grandmaster.into();
        Told::PtpAgain { grandmaster }
    }

    /// [`Told::Matched`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn matched(feed: FeedId, name: impl Into<String>, rate: u32, was: u32) -> Told {
        let name = name.into();
        Told::Matched {
            feed,
            name,
            rate,
            was,
            remade: false,
        }
    }

    /// [`Told::Matched`], the card made again to move it: feature
    /// `test-support`, outside the crate's stability promise.
    pub fn matched_remade(feed: FeedId, name: impl Into<String>, rate: u32, was: u32) -> Told {
        Told::Matched {
            feed,
            name: name.into(),
            rate,
            was,
            remade: true,
        }
    }

    /// [`Told::GraphStayed`]: feature `test-support`, outside the crate's
    /// stability promise.
    pub fn graph_stayed(rate: u32, was: Option<u32>, by: Option<String>, graph: u32) -> Told {
        Told::GraphStayed {
            rate,
            was,
            by,
            graph,
        }
    }

    /// [`Told::MatchLost`]: feature `test-support`, outside the crate's
    /// stability promise.
    pub fn match_lost(graph: u32, card: u32) -> Told {
        Told::MatchLost { graph, card }
    }

    /// [`Told::MatchRegained`]: feature `test-support`, outside the
    /// crate's stability promise.
    pub fn match_regained(rate: u32) -> Told {
        Told::MatchRegained { rate }
    }

    /// [`Told::SharedGraphOverridden`]: feature `test-support`, outside
    /// the crate's stability promise.
    pub fn shared_graph_overridden(programs: Vec<String>, rate: u32) -> Told {
        Told::SharedGraphOverridden { programs, rate }
    }

    /// [`Told::NotStarted`]: feature `test-support`, outside the crate's
    /// stability promise.
    pub fn not_started(rate: u32) -> Told {
        Told::NotStarted { rate }
    }

    /// [`Told::MatchRefused`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn match_refused(
        feed: FeedId,
        name: impl Into<String>,
        rate: u32,
        card: u32,
        why: MatchRefusal,
    ) -> Told {
        let name = name.into();
        Told::MatchRefused {
            feed,
            name,
            rate,
            card,
            why,
        }
    }

    /// [`Told::SendsOnNoisyLock`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn sends_on_noisy_lock(jitter_ns: f64) -> Told {
        Told::SendsOnNoisyLock { jitter_ns }
    }

    /// [`Told::ReopenFailed`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn reopen_failed(
        send: SendId,
        name: impl Into<String>,
        error: impl Into<String>,
        wait_ns: i64,
    ) -> Told {
        let (name, error) = (name.into(), error.into());
        Told::ReopenFailed {
            send,
            name,
            error,
            wait_ns,
        }
    }

    /// [`Told::Receiving`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn receiving(feed: FeedId, stream: StreamInfo, range: Span, as_clock: bool) -> Told {
        Told::Receiving {
            feed,
            stream,
            range,
            as_clock,
        }
    }

    /// [`Told::PacketsAgain`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn packets_again(feed: FeedId, name: impl Into<String>) -> Told {
        let name = name.into();
        Told::PacketsAgain { feed, name }
    }

    /// [`Told::FollowsStream`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn follows_stream(feed: FeedId, name: impl Into<String>) -> Told {
        let name = name.into();
        Told::FollowsStream { feed, name }
    }
}

impl Waiting {
    /// [`Waiting::Withdrawal`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn withdrawal(of: impl Into<String>) -> Waiting {
        Waiting::Withdrawal { of: of.into() }
    }
}

impl ClockState {
    /// [`ClockState::Settling`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn settling(clock: CardClock, for_ns: i64, why: Option<SettleWhy>) -> ClockState {
        ClockState::Settling { clock, for_ns, why }
    }

    /// [`ClockState::Ptp`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn ptp(grandmaster: impl Into<String>, jitter_ns: f64) -> ClockState {
        let grandmaster = grandmaster.into();
        ClockState::Ptp {
            grandmaster,
            jitter_ns,
        }
    }

    /// [`ClockState::Stream`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn stream(feed: FeedId) -> ClockState {
        ClockState::Stream { feed }
    }
}

impl FeedState {
    /// [`FeedState::Receiving`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn receiving(packets: u64, lost: u64, late: u64, peak: f32) -> FeedState {
        FeedState::Receiving {
            packets,
            lost,
            late,
            peak,
            interface_away: false,
        }
    }

    /// [`FeedState::Receiving`] with its interface away: feature
    /// `test-support`, outside the crate's stability promise.
    pub fn receiving_away(packets: u64, lost: u64, late: u64, peak: f32) -> FeedState {
        FeedState::Receiving {
            packets,
            lost,
            late,
            peak,
            interface_away: true,
        }
    }
}

impl SettleWhy {
    /// [`SettleWhy::Unsteady`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn unsteady(jitter_ns: Option<f64>) -> SettleWhy {
        SettleWhy::Unsteady { jitter_ns }
    }
}

impl Silence {
    /// [`Silence::Rate`] (a stream at `rate` on a card at `card`): feature
    /// `test-support`, outside the crate's stability promise.
    pub fn rate(rate: u32, card: u32) -> Silence {
        Silence::Rate {
            rate,
            card,
            refused: None,
        }
    }

    /// [`Silence::Rate`] under match, refused for `refused`: feature
    /// `test-support`, outside the crate's stability promise.
    pub fn rate_refused(rate: u32, card: u32, refused: MatchRefusal) -> Silence {
        Silence::Rate {
            rate,
            card,
            refused: Some(refused),
        }
    }

    /// [`Silence::Channels`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn channels(stream: u16, range: u32) -> Silence {
        Silence::Channels { stream, range }
    }

    /// [`Silence::OtherDomain`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn other_domain(stream: u8, ours: u8) -> Silence {
        Silence::OtherDomain { stream, ours }
    }

    /// [`Silence::OffClock`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn off_clock(why: Why) -> Silence {
        Silence::OffClock { why }
    }
}

impl MatchRefusal {
    /// [`MatchRefusal::Fixed`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn fixed(rate: u32, by: Option<String>) -> MatchRefusal {
        MatchRefusal::Fixed { rate, by }
    }

    /// [`MatchRefusal::Sends`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn sends(names: Vec<String>) -> MatchRefusal {
        MatchRefusal::Sends { names }
    }
}

impl Stopped {
    /// [`Stopped::Busy`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn busy(pid: Option<u32>) -> Stopped {
        Stopped::Busy { pid }
    }

    /// [`Stopped::Resized`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn resized(now: (usize, usize), needs: (u32, u32)) -> Stopped {
        Stopped::Resized { now, needs }
    }

    /// [`Stopped::TooWide`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn too_wide(now: (usize, usize), most: usize) -> Stopped {
        Stopped::TooWide { now, most }
    }
}

impl BridgeError {
    /// [`BridgeError::Owned`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn owned(pid: Option<u32>) -> BridgeError {
        BridgeError::Owned { pid }
    }

    /// [`BridgeError::ResizeTimedOut`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn resize_timed_out(asked: (u32, u32), grow: bool) -> BridgeError {
        BridgeError::ResizeTimedOut { asked, grow }
    }

    /// [`BridgeError::TooManyChannels`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn too_many_channels(asked: usize, most: usize) -> BridgeError {
        BridgeError::TooManyChannels { asked, most }
    }

    /// [`BridgeError::Stopped`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn stopped(why: Option<Stopped>, failed: Option<BridgeThread>) -> BridgeError {
        BridgeError::Stopped { why, failed }
    }

    /// [`BridgeError::Full`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn full(capacity: usize) -> BridgeError {
        BridgeError::Full { capacity }
    }

    /// [`BridgeError::TooSmall`]: feature `test-support`,
    /// outside the crate's stability promise.
    pub fn too_small(asked: (u32, u32), needs: (u32, u32)) -> BridgeError {
        BridgeError::TooSmall { asked, needs }
    }
}

/// What a test asked to be called on the bridge's real-time thread.
static REAL_TIME_HOOK: OnceLock<fn()> = OnceLock::new();

/// Has `hook` called, once, on the bridge's real-time thread as it begins
/// its run, whichever bridge it belongs to: a test's allocator uses it to
/// tell that thread's allocations from every other's (feature
/// `test-support`, outside the crate's stability promise). One hook for the
/// process: giving the same one again changes nothing.
///
/// # Panics
///
/// If a different hook was given before.
pub fn on_real_time_thread(hook: fn()) {
    if let Err(hook) = REAL_TIME_HOOK.set(hook) {
        let kept = REAL_TIME_HOOK.get().map(|kept| *kept as usize);
        assert_eq!(
            kept,
            Some(hook as usize),
            "a different real-time thread hook was already set"
        );
    }
}

/// Called by the real-time thread as it begins.
pub(crate) fn real_time_thread_began() {
    if let Some(hook) = REAL_TIME_HOOK.get() {
        hook();
    }
}
