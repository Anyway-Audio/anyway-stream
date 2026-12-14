// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Constructors of the values the bridge gives a host, for a host's own
//! tests (feature `test-support`): outside this crate a variant with fields
//! cannot be built by its name, so that fields can be added to it later.
//! Each takes the variant's fields in order.
//!
//! This feature is outside the crate's stability promise: when a variant
//! gains a field, its constructor here gains an argument.

use paradiso::proto::sdp::StreamInfo;
use paradiso::receive_session::Why;

use crate::main_thread::Told;
use crate::rules::{CardClock, SettleWhy, Silence, Stopped};
use crate::state::{BridgeError, BridgeThread, ClockState, FeedId, FeedState, SendId};
use crate::Span;

impl Told {
    /// [`Told::Silent`].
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

    /// [`Told::LateLockTooNoisy`].
    pub fn late_lock_too_noisy(jitter_ns: f64, kept: CardClock) -> Told {
        Told::LateLockTooNoisy { jitter_ns, kept }
    }

    /// [`Told::TookPtp`].
    pub fn took_ptp(grandmaster: impl Into<String>, has_sends: bool) -> Told {
        let grandmaster = grandmaster.into();
        Told::TookPtp {
            grandmaster,
            has_sends,
        }
    }

    /// [`Told::SendsOnNoisyLock`].
    pub fn sends_on_noisy_lock(jitter_ns: f64) -> Told {
        Told::SendsOnNoisyLock { jitter_ns }
    }

    /// [`Told::ReopenFailed`].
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

    /// [`Told::Receiving`].
    pub fn receiving(feed: FeedId, stream: StreamInfo, range: Span, as_clock: bool) -> Told {
        Told::Receiving {
            feed,
            stream,
            range,
            as_clock,
        }
    }

    /// [`Told::PacketsAgain`].
    pub fn packets_again(feed: FeedId, name: impl Into<String>) -> Told {
        let name = name.into();
        Told::PacketsAgain { feed, name }
    }

    /// [`Told::FollowsStream`].
    pub fn follows_stream(feed: FeedId, name: impl Into<String>) -> Told {
        let name = name.into();
        Told::FollowsStream { feed, name }
    }
}

impl ClockState {
    /// [`ClockState::Settling`].
    pub fn settling(clock: CardClock, for_ns: i64, why: Option<SettleWhy>) -> ClockState {
        ClockState::Settling { clock, for_ns, why }
    }

    /// [`ClockState::Ptp`].
    pub fn ptp(grandmaster: impl Into<String>, jitter_ns: f64) -> ClockState {
        let grandmaster = grandmaster.into();
        ClockState::Ptp {
            grandmaster,
            jitter_ns,
        }
    }

    /// [`ClockState::Stream`].
    pub fn stream(feed: FeedId) -> ClockState {
        ClockState::Stream { feed }
    }
}

impl FeedState {
    /// [`FeedState::Receiving`].
    pub fn receiving(packets: u64, lost: u64, late: u64, peak: f32) -> FeedState {
        FeedState::Receiving {
            packets,
            lost,
            late,
            peak,
        }
    }
}

impl SettleWhy {
    /// [`SettleWhy::Unsteady`].
    pub fn unsteady(jitter_ns: Option<f64>) -> SettleWhy {
        SettleWhy::Unsteady { jitter_ns }
    }
}

impl Silence {
    /// [`Silence::Channels`].
    pub fn channels(stream: u16, range: u32) -> Silence {
        Silence::Channels { stream, range }
    }

    /// [`Silence::OtherDomain`].
    pub fn other_domain(stream: u8, ours: u8) -> Silence {
        Silence::OtherDomain { stream, ours }
    }

    /// [`Silence::OffClock`].
    pub fn off_clock(why: Why) -> Silence {
        Silence::OffClock { why }
    }
}

impl Stopped {
    /// [`Stopped::Resized`].
    pub fn resized(now: (usize, usize), needs: (u32, u32)) -> Stopped {
        Stopped::Resized { now, needs }
    }

    /// [`Stopped::TooWide`].
    pub fn too_wide(now: (usize, usize), most: usize) -> Stopped {
        Stopped::TooWide { now, most }
    }
}

impl BridgeError {
    /// [`BridgeError::Owned`].
    pub fn owned(pid: Option<u32>) -> BridgeError {
        BridgeError::Owned { pid }
    }

    /// [`BridgeError::ResizeTimedOut`].
    pub fn resize_timed_out(asked: (u32, u32), grow: bool) -> BridgeError {
        BridgeError::ResizeTimedOut { asked, grow }
    }

    /// [`BridgeError::TooManyChannels`].
    pub fn too_many_channels(asked: usize, most: usize) -> BridgeError {
        BridgeError::TooManyChannels { asked, most }
    }

    /// [`BridgeError::Stopped`].
    pub fn stopped(why: Option<Stopped>, failed: Option<BridgeThread>) -> BridgeError {
        BridgeError::Stopped { why, failed }
    }

    /// [`BridgeError::Full`].
    pub fn full(capacity: usize) -> BridgeError {
        BridgeError::Full { capacity }
    }

    /// [`BridgeError::TooSmall`].
    pub fn too_small(asked: (u32, u32), needs: (u32, u32)) -> BridgeError {
        BridgeError::TooSmall { asked, needs }
    }
}
