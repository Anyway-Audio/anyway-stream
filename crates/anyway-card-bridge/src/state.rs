// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a host gives the bridge and what it gets back: the configuration,
//! the feeds and sends it adds, the state it reads and the events it drains
//! (see `Bridge` on macOS). Built on every platform, so that the main
//! thread's rules, which use them, are too.

use std::fmt;
use std::net::Ipv4Addr;

use anyway_stream::playout::MAX_TOLD_OFFSET_MS;
use anyway_stream::proto::sdp::StreamInfo;
use anyway_stream::send_session::{check_channels, kept_group};

use crate::line::NO_INPUT;
use crate::main_thread::Told;
use crate::rt::Capacity;
use crate::rules::{CardClock, CardFormat, RateMismatch, SettleWhy, Silence, Stopped, CARD_RATE};

/// The card settling longer than this (10 s) is worth saying why
/// ([`ClockState::Settling`]).
pub(crate) const LONG_SETTLE_NS: i64 = 10_000_000_000;

/// What the card's clock may be. In each with PTP,
/// `grandmaster_priority1` serves the clock from this machine, with this
/// election priority, when no better clock is present (none: serve by
/// quality, or only follow, as [`BridgeConfig::serve_by_quality`] says).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClockPolicy {
    /// PTP: the bridge waits for a lock as it starts and fails without one.
    #[non_exhaustive]
    Ptp {
        /// Serve the clock from this machine, with this priority.
        grandmaster_priority1: Option<u8>,
    },
    /// PTP, waited for up to `lock_wait_secs` as the bridge starts (0: not
    /// waited for); without a lock the card follows the first received
    /// stream's own clock, and a steady PTP lock takes over later. A PTP
    /// service that cannot start is done without
    /// ([`BridgeState::ptp_error`]).
    #[non_exhaustive]
    PtpOrStream {
        /// Serve the clock from this machine, with this priority.
        grandmaster_priority1: Option<u8>,
    },
    /// This Mac's own clock until PTP gives a steady lock, which then takes
    /// over; not waited for. A PTP service that cannot start is done without
    /// ([`BridgeState::ptp_error`]).
    #[non_exhaustive]
    PtpOrMac {
        /// Serve the clock from this machine, with this priority.
        grandmaster_priority1: Option<u8>,
    },
    /// This Mac's own clock, with no PTP service at all.
    Mac,
    /// No PTP: the card follows the first received stream's own clock.
    StreamClock,
}

impl ClockPolicy {
    /// [`ClockPolicy::Ptp`], serving the clock at `grandmaster_priority1`
    /// if given.
    pub fn ptp(grandmaster_priority1: Option<u8>) -> ClockPolicy {
        ClockPolicy::Ptp {
            grandmaster_priority1,
        }
    }

    /// [`ClockPolicy::PtpOrStream`], serving the clock at
    /// `grandmaster_priority1` if given.
    pub fn ptp_or_stream(grandmaster_priority1: Option<u8>) -> ClockPolicy {
        ClockPolicy::PtpOrStream {
            grandmaster_priority1,
        }
    }

    /// [`ClockPolicy::PtpOrMac`], serving the clock at
    /// `grandmaster_priority1` if given.
    pub fn ptp_or_mac(grandmaster_priority1: Option<u8>) -> ClockPolicy {
        ClockPolicy::PtpOrMac {
            grandmaster_priority1,
        }
    }
}

/// How the bridge starts: [`BridgeConfig::new`], with the parts that have
/// a default set afterwards as needed.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct BridgeConfig {
    /// The address of the network interface the streams and PTP use.
    pub interface: Ipv4Addr,
    /// The PTP domain: the one the PTP service follows and the sends name.
    pub domain: u8,
    /// What the card's clock may be.
    pub policy: ClockPolicy,
    /// The PTP clock's identity, when the default will not do.
    pub clock_id: Option<[u8; 8]>,
    /// Under a policy with PTP and no grandmaster priority, serve the clock
    /// whenever this machine's is the best on the network, by the best
    /// master clock algorithm: at a computer's priority1 (250, behind a
    /// Dante unit's 249 and a disciplined grandmaster's 128) with its
    /// true quality (class 248, accuracy unknown), so a better clock (a
    /// GPS-locked grandmaster) leads and this one follows it; on a wired
    /// link only (`anyway_stream`'s `Serve::ByQuality`). On by default;
    /// off, the card's clock only follows (`anyway card --no-serve`).
    pub serve_by_quality: bool,
    /// The feeds and sends there is room for, fixed for the run.
    pub capacity: Capacity,
    /// How far behind their timestamps receives are read, in milliseconds,
    /// 0 to [`BridgeConfig::MOST_LINK_OFFSET_MS`] (anything else is
    /// refused at start, never clamped); by default as far as each
    /// stream's description asks.
    pub link_offset_ms: Option<f64>,
    /// Keep each receive's delay as it was first set.
    pub hold_delay: bool,
    /// How long [`ClockPolicy::Ptp`] and [`ClockPolicy::PtpOrStream`] wait
    /// for a lock as the bridge starts.
    pub lock_wait_secs: u64,
    /// Receives are timed by their own packets even while PTP or this
    /// Mac's clock times the card (so they stay silent then, with the
    /// reason); always so under [`ClockPolicy::StreamClock`].
    pub stream_timed_receives: bool,
    /// A receive timed by PTP whose sender's clock is found not to be PTP
    /// time (a sync failure: `anyway-stream`'s `sync_watch`) is retimed from
    /// its own packets, as `receive --play` does. Off by default: the
    /// failure is only said by the receive session
    /// (`ReceiveEvent::SyncFailure`, `ReceiveSession::sync_failures`) and
    /// the stream stays timed by PTP, because a receive timed from its
    /// packets is silent on the card (`Silence::OffClock`) until the card
    /// resamples each feed: a false alarm would silence a stream that
    /// played correctly.
    pub retime_on_sync_failure: bool,
    /// Let samples beyond full scale through to the card's inputs
    /// unclamped, for a card that takes floats and has headroom (the Mac's
    /// does). Off by default: every sample written to the card is clamped
    /// to -1.0..=1.0. Samples that are not numbers are silenced either
    /// way ([`BridgeState::inputs_non_finite`]). A card that converts to
    /// integers must not be given headroom: see
    /// [`CardIo::write_input`](crate::line::CardIo::write_input).
    pub card_headroom: bool,
    /// The rate the card and every stream on it run at, in Hz (default
    /// [`CARD_RATE`], 48 kHz): asked of the card at start
    /// ([`CardHost::set_rate`](crate::CardHost::set_rate)), which may
    /// refuse it. Streams at another rate are not heard
    /// ([`Silence::Rate`](crate::Silence::Rate)): nothing is converted.
    /// A send's packet holds at most 1,440 bytes of audio (AES67 clause
    /// 6.3), so in 1 ms packets of L24 a send carries at most 5 channels
    /// at 96 kHz and 2 at 192 kHz; a wider one is refused when added.
    pub rate: u32,
    /// The sends' packet time, in µs, as AES67 counts it (default 1000):
    /// one of [`CardFormat::PACKET_TIMES_US`].
    pub packet_time_us: u32,
    /// What is done with a stream at another rate than the card's
    /// (default [`RateMismatch::Keep`]): the card keeps its rate and the
    /// stream is silent, or, under [`RateMismatch::Match`], the card is
    /// moved once to the first hearable stream's rate where it can be. In
    /// that case [`BridgeConfig::rate`] is only the rate the card starts
    /// at.
    pub rate_mismatch: RateMismatch,
}

impl BridgeConfig {
    /// The bridge on `interface`, its clock as `policy` says, with room
    /// for `capacity`; PTP domain 0, the default PTP clock identity,
    /// serving by quality ([`BridgeConfig::serve_by_quality`]), each
    /// receive read as far behind as its description asks and its delay
    /// free to move, a wait of [`BridgeConfig::LOCK_WAIT_SECS`] for a PTP
    /// lock where the policy waits, and receives timed by PTP or this Mac's
    /// clock while those time the card.
    pub fn new(interface: Ipv4Addr, policy: ClockPolicy, capacity: Capacity) -> BridgeConfig {
        BridgeConfig {
            interface,
            domain: 0,
            policy,
            clock_id: None,
            serve_by_quality: true,
            capacity,
            link_offset_ms: None,
            hold_delay: false,
            lock_wait_secs: BridgeConfig::LOCK_WAIT_SECS,
            stream_timed_receives: false,
            retime_on_sync_failure: false,
            card_headroom: false,
            rate: CARD_RATE,
            packet_time_us: 1000,
            rate_mismatch: RateMismatch::Keep,
        }
    }

    /// The card's format this asks for ([`CardFormat::new`] of
    /// [`BridgeConfig::rate`] and [`BridgeConfig::packet_time_us`]), or
    /// [`BridgeError::Spec`] saying why there is none.
    pub fn format(&self) -> Result<CardFormat, BridgeError> {
        CardFormat::new(self.rate, self.packet_time_us)
    }

    /// The wait for a PTP lock [`BridgeConfig::new`] sets: 15 s.
    pub const LOCK_WAIT_SECS: u64 = 15;

    /// The furthest behind their timestamps receives may be read
    /// ([`BridgeConfig::link_offset_ms`]): 500 ms, the furthest the
    /// `anyway-stream` library raises a playout offset it is told
    /// (`anyway_stream::playout::MAX_TOLD_OFFSET_MS`), which it follows.
    pub const MOST_LINK_OFFSET_MS: f64 = MAX_TOLD_OFFSET_MS as f64;

    /// What can be known wrong with this configuration with no card and
    /// no network, as [`Owned::start`](crate::Owned::start) would refuse
    /// it ([`BridgeError::Spec`]): a capacity past
    /// [`Capacity::MOST_EACH`] (its fields set past it after
    /// [`Capacity::new`]), a link offset that is not a number of
    /// milliseconds from 0 to [`BridgeConfig::MOST_LINK_OFFSET_MS`], or a
    /// rate or packet time a bridge does not run at
    /// ([`BridgeConfig::format`]). Not
    /// known here: whether the interface is this machine's (looked for at
    /// start).
    pub fn check(&self) -> Result<(), BridgeError> {
        check_config(self)
    }
}

/// A feed, as the bridge names it to the host: never used again for
/// another feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FeedId(pub(crate) u32);

impl FeedId {
    /// Its number, for showing it.
    pub fn get(self) -> u32 {
        self.0
    }

    /// Feed id `number`, for a host's tests (feature `test-support`, outside
    /// the crate's stability promise): a host's own code takes ids from
    /// the bridge.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_tests(number: u32) -> FeedId {
        FeedId(number)
    }
}

/// A send, as the bridge names it to the host: never used again for
/// another send.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SendId(pub(crate) u32);

impl SendId {
    /// Its number, for showing it.
    pub fn get(self) -> u32 {
        self.0
    }

    /// Send id `number`, for a host's tests (feature `test-support`, outside
    /// the crate's stability promise): a host's own code takes ids from
    /// the bridge.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_tests(number: u32) -> SendId {
        SendId(number)
    }
}

/// A stream to put on the card's inputs: [`FeedSpec::new`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct FeedSpec {
    /// The host's name for the feed: what the [`Told`]s about it name it.
    pub name: String,
    /// The stream; `None` while it is not found: the feed is silent
    /// ([`Silence::NotFound`]) until described.
    pub description: Option<StreamInfo>,
    /// For each stream channel (from 0), the card input it lands on (from
    /// 0), or `None` for a channel not heard. The stream must have exactly
    /// this many channels.
    pub map: Vec<Option<u16>>,
}

impl FeedSpec {
    /// The most channels a received stream may have here, and so the
    /// longest a map may be. (A send has its own bound, 8 channels, the
    /// library's: [`SendSpec::outputs`].)
    pub const MOST_CHANNELS: usize = 64;

    /// Feed `name`, its stream's channel k onto card input `map[k]` (from
    /// 0; `None`: not heard), not yet described.
    pub fn new(name: impl Into<String>, map: Vec<Option<u16>>) -> FeedSpec {
        FeedSpec {
            name: name.into(),
            description: None,
            map,
        }
    }
}

/// Card outputs to send as a stream: [`SendSpec::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SendSpec {
    /// The stream's name (the `s=` line): not empty, at most
    /// [`SendSpec::MOST_NAME_BYTES`] bytes, no control characters, and not
    /// the name of another send of the bridge.
    pub name: String,
    /// The multicast address (IPv4 multicast only, for now); by default
    /// one settled by the sender's address and the name. With the port,
    /// not the group and port of another send of the bridge (as asked, or
    /// by default).
    pub destination: Option<Ipv4Addr>,
    /// The UDP port: not 0.
    pub port: u16,
    /// The card outputs it sends (from 0), in order: stream channel k
    /// carries card output `outputs[k]`. At least one, each once, and no
    /// more than a stream has channels (8, the library's bound for a send;
    /// a received stream may have up to [`FeedSpec::MOST_CHANNELS`]).
    pub outputs: Vec<u16>,
    /// The number that identifies the stream's session (the `o=` line),
    /// 1 to `u32::MAX`, kept by the host so that a send opened again is the
    /// same session to receivers. `None`: one settled by the sender's
    /// address and the stream's name. Not the session id of another send of
    /// the bridge (as asked, or by default).
    pub session_id: Option<u64>,
}

impl SendSpec {
    /// Send `name` of the card outputs `outputs` (from 0, in stream
    /// channel order), to the group and with the session id settled by the
    /// sender's address and the name, on port 5004 (AES67's).
    pub fn new(name: impl Into<String>, outputs: Vec<u16>) -> SendSpec {
        SendSpec {
            name: name.into(),
            destination: None,
            port: 5004,
            outputs,
            session_id: None,
        }
    }

    /// The longest name a send may have, in bytes: its announcement stays
    /// well within one packet.
    pub const MOST_NAME_BYTES: usize = 255;
}

/// What the card's clock is doing.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ClockState {
    /// No clock yet: the card runs on this Mac's clock and its inputs are
    /// silent.
    None,
    /// The card is settling on `clock`, for `for_ns` so far; `why`, once
    /// that is longer than 10 s.
    #[non_exhaustive]
    Settling {
        /// The clock it settles on.
        clock: CardClock,
        /// How long it has settled so far, in nanoseconds.
        for_ns: i64,
        /// Why it might take so long, once it has taken long.
        why: Option<SettleWhy>,
    },
    /// On PTP, from `grandmaster`.
    #[non_exhaustive]
    Ptp {
        /// The grandmaster's clock identity, as printed.
        grandmaster: String,
        /// The PTP service's jitter now, in nanoseconds.
        jitter_ns: f64,
    },
    /// On the own clock of the stream of feed `feed`.
    #[non_exhaustive]
    Stream {
        /// The feed whose stream's clock times the card.
        feed: FeedId,
    },
    /// On this Mac's clock.
    Mac,
    /// On the last model of a clock that went away.
    Held,
}

/// One feed.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum FeedState {
    /// On the card.
    #[non_exhaustive]
    Receiving {
        /// Packets received in all.
        packets: u64,
        /// Packets lost in all.
        lost: u64,
        /// Packets that came too late to be played, in all: too old to be
        /// kept, or kept but after the card had taken some of their frames
        /// (which it took as silence). The second kind is not counted
        /// between a restart of the stream (its sender's) and the feed's
        /// next description (the bridge reads by the old stream's positions
        /// until then), so the count stays put meanwhile.
        late: u64,
        /// The loudest sample put on the card since the state was last
        /// taken, measured before the guard that clamps what reaches the
        /// card: above 1.0 when it was clamped
        /// ([`BridgeState::inputs_clamped`]).
        peak: f32,
        /// The network interface it comes in on is away: the feed is kept
        /// (silent meanwhile), and the stream's group is joined again when
        /// the interface is back, a failed join tried again each second.
        interface_away: bool,
    },
    /// Its inputs are silent, for this reason.
    Silent(Silence),
}

/// One send.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct SendState {
    /// Packets sent since it was (last) opened.
    pub packets: u64,
    /// The loudest sample sent since the state was last taken.
    pub peak: f32,
    /// Packets sent without (all of) the card's audio.
    pub without_audio: u64,
    /// Opened and on the real-time thread; not while it waits
    /// ([`SendState::waiting`]).
    pub open: bool,
    /// Why it is not open: `open` is false exactly when this is `Some`,
    /// for every send ([`Waiting`]).
    pub waiting: Option<Waiting>,
    /// The interface it sends from is away (its packets fail as the
    /// network gone): it stays open, goes on trying a packet at a time,
    /// and is back at the first that leaves.
    pub interface_away: bool,
    /// Packets not sent because the interface was away, since it was
    /// (last) opened.
    pub away_packets: u64,
}

/// Why a send is not open yet ([`SendState::waiting`]).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Waiting {
    /// Waiting for the network's clock to lock (PTP not locked yet), or
    /// while PTP takes over the card's clock and the sends are opened
    /// again under it; opened once it has.
    Clock,
    /// No clock for sends will ever come on this policy: no PTP service
    /// and not on this machine's clock ([`ClockPolicy::StreamClock`]). It
    /// is never opened.
    NoClock,
    /// Held until the removed send `of` (by name), the same stream to a
    /// receiver, is withdrawn; then it is opened.
    #[non_exhaustive]
    Withdrawal {
        /// The name of the removed send it waits for.
        of: String,
    },
    /// Its latest open failed, in these words; it is tried again (and
    /// says so until the next try, even if the clock is lost meanwhile).
    Failed(String),
}

/// The bridge now.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct BridgeState {
    /// What the card's clock is doing.
    pub clock: ClockState,
    /// Times the line stepped back into place since the start.
    pub resyncs: u64,
    /// Input frames the card found unwritten when it read them, since the
    /// start (the card's own count).
    pub input_missing: u64,
    /// Something runs the card's cycles: false when the card knows nothing
    /// does ([`CardHealth::driven`](crate::line::CardHealth::driven)).
    pub card_driven: bool,
    /// The card's cycles that had not finished when the next began, since
    /// the start ([`CardHealth::unfinished`](crate::line::CardHealth::unfinished)).
    pub card_unfinished: u64,
    /// What the card says is wrong with it now, in its words
    /// ([`CardHost::trouble`](crate::CardHost::trouble)); none once it says
    /// nothing is.
    pub card_trouble: Option<String>,
    /// Events dropped, since the start, because the host had not taken
    /// them and more than the bound were waiting
    /// ([`Bridge::events`](crate::Bridge::events)): the oldest go first.
    pub events_dropped: u64,
    /// The least input lead, in frames, since the state was last taken.
    /// Only passes still ahead of the card are in it: see
    /// [`input_behind`](BridgeState::input_behind) for the others.
    pub lead_frames: Option<i64>,
    /// Passes of the card's thread that found the card had read its inputs
    /// past what was written (a stall of the thread, or the card's frame
    /// running ahead of its line), since the start. Each begins writing
    /// again a packet past the card's frame, so the card reads the deficit
    /// and at most a packet unwritten.
    pub input_behind: u64,
    /// The largest of those deficits, in frames (the card's frame less the
    /// next frame to write), since the start.
    pub input_deficit_most: u64,
    /// The longest time between two passes of the card's thread since the
    /// state was last taken, in nanoseconds; none before two passes.
    pub pass_gap_ns: Option<i64>,
    /// The same since the start.
    pub pass_gap_most_ns: Option<i64>,
    /// Passes whose read of the card's outputs stopped at the last frame
    /// the card had written, short of its output lag, waiting for the rest
    /// (a card that can be late writing them:
    /// [`CardIo::output_wait`](crate::line::CardIo::output_wait)), since
    /// the start.
    pub output_short: u64,
    /// The most frames such a read stopped short, since the start.
    pub output_short_most: u64,
    /// Packets of a send put off for those frames, since the start: each
    /// once, however many passes it waited (the packets after it in the
    /// same wait leave late in its catch-up, not counted). It left later,
    /// with the audio.
    pub sends_put_off: u64,
    /// Waits for the card's output given up because the card's frame did
    /// not move on in the time the wait takes, since the start: the read
    /// went on with silence.
    pub output_waits_given_up: u64,
    /// Each feed.
    pub feeds: Vec<(FeedId, FeedState)>,
    /// Each send.
    pub sends: Vec<(SendId, SendState)>,
    /// The card changed under the bridge, which waits to attach it again.
    pub waiting_for_card: bool,
    /// Feed reads too wide for the card's thread to make, since the start.
    pub feeds_too_wide: u64,
    /// Samples written to the card's inputs that were beyond full scale and
    /// clamped to it, since the start (none under
    /// [`BridgeConfig::card_headroom`]): the receives mapped onto one input
    /// added up past it, say.
    pub inputs_clamped: u64,
    /// Samples bound for the card's inputs that were not numbers (NaN, or
    /// infinite), written as silence, since the start.
    pub inputs_non_finite: u64,
    /// The system refused the card's thread real-time scheduling: it runs
    /// unraised, and may miss frames when the machine is busy.
    pub realtime_refused: bool,
    /// Feeds refused a match of the card's rate, since the start (each
    /// [`Told::MatchRefused`]; [`RateMismatch::Match`] only).
    pub match_refusals: u64,
    /// Times the card was moved to a stream's rate, since the start (each
    /// [`Told::Matched`]; at most once a run).
    pub rerates: u64,
    /// Times the host made its card again, since it was owned
    /// ([`CardHost::remakes`](crate::CardHost::remakes)): a PipeWire node
    /// made again to move it, or without the force its graph did not
    /// take. 0 for a card moved in place.
    pub remakes: u64,
    /// Times the host said its card does not drive its graph, since the
    /// start ([`Told::NotDriving`](crate::Told::NotDriving)).
    pub not_driving: u64,
    /// Why the bridge stopped by itself, if it did.
    pub stopped: Option<Stopped>,
    /// Why the PTP service could not start, when the bridge went on without
    /// it ([`ClockPolicy::PtpOrMac`]); kept for the run.
    pub ptp_error: Option<String>,
}

impl Default for BridgeState {
    fn default() -> BridgeState {
        BridgeState {
            clock: ClockState::None,
            resyncs: 0,
            input_missing: 0,
            card_driven: true,
            card_unfinished: 0,
            card_trouble: None,
            events_dropped: 0,
            lead_frames: None,
            input_behind: 0,
            input_deficit_most: 0,
            pass_gap_ns: None,
            pass_gap_most_ns: None,
            output_short: 0,
            output_short_most: 0,
            sends_put_off: 0,
            output_waits_given_up: 0,
            feeds: Vec::new(),
            sends: Vec::new(),
            waiting_for_card: false,
            feeds_too_wide: 0,
            inputs_clamped: 0,
            inputs_non_finite: 0,
            realtime_refused: false,
            match_refusals: 0,
            rerates: 0,
            remakes: 0,
            not_driving: 0,
            stopped: None,
            ptp_error: None,
        }
    }
}

/// What happened, in order.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// What the main thread told (see [`Told`]).
    Told(Told),
    /// The card changed under the bridge: it waits to attach again.
    CardStale,
    /// The card is attached again (perhaps with another size).
    Reattached,
    /// The bridge stopped by itself.
    Stopped(Stopped),
}

/// Why the bridge refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BridgeError {
    /// There is no such card here (the Anyway Card is not
    /// installed).
    NotInstalled,
    /// Another program owns the card.
    #[non_exhaustive]
    Owned {
        /// The process that owns it, where the card knows it.
        pid: Option<u32>,
    },
    /// The card refused (a size, a name, an attach; on the Mac, Core
    /// Audio): in its words.
    Card(String),
    /// A size with `asked` channels on a side, more than the card can have
    /// (`most`, its [`CardHost::most_channels`](crate::CardHost::most_channels)):
    /// the card was not asked.
    #[non_exhaustive]
    TooManyChannels {
        /// The larger side asked for.
        asked: usize,
        /// The most channels a side the card can have.
        most: usize,
    },
    /// The card did not take the size asked for, (inputs, outputs)
    /// `asked`, within 5 s: asked by the host, or (`grow`) by the bridge
    /// itself, to fit a feed or a send.
    #[non_exhaustive]
    ResizeTimedOut {
        /// The (inputs, outputs) asked for.
        asked: (u32, u32),
        /// Asked by the bridge, to fit a feed or a send.
        grow: bool,
    },
    /// A thread of the bridge could not be started: in the system's words.
    Spawn(String),
    /// The bridge has stopped. Every call on a `Bridge` after it stopped
    /// by itself or after a thread of it failed returns it, and
    /// `Bridge::stop` too after a failure. `why` is what stopped it,
    /// where known ([`BridgeState::stopped`]); `failed` is the thread
    /// that failed, once one has (a call waiting for its answer when the
    /// main thread failed is told so too, once that is known: it waits up
    /// to 5 s for it, then is told what is known).
    #[non_exhaustive]
    Stopped {
        /// What stopped it, where known.
        why: Option<Stopped>,
        /// The thread that failed, where the call found one.
        failed: Option<BridgeThread>,
    },
    /// The PTP service could not start.
    Ptp(String),
    /// No PTP lock within the wait ([`ClockPolicy::Ptp`]).
    NoMaster,
    /// The host gave up the wait for a PTP lock (`Owned::start_watching`):
    /// the card was released and the PTP service stopped.
    GaveUp,
    /// No room: the capacity fixed at start is taken.
    #[non_exhaustive]
    Full {
        /// The room fixed at start, of the kind asked for.
        capacity: usize,
    },
    /// No feed or send has this id (any more).
    UnknownId,
    /// A feed's map names an input past the card or one another feed takes,
    /// or a send's outputs are none, too many for a stream, one twice or one
    /// past the card: what is wrong, in words (naming the feed or the send).
    Map(String),
    /// A send could not be opened.
    Send(String),
    /// A send was refused as given, before anything was done for it: a part
    /// of its [`SendSpec`] out of range, or the same stream as a send the
    /// bridge has; or a start was refused for its [`BridgeConfig`] (a
    /// capacity past [`Capacity::MOST_EACH`], a link offset out of range,
    /// an interface address not on this machine), or a [`Capacity`] for
    /// its size. What is wrong, in words, naming the send (and the other).
    Spec(String),
    /// The card was asked for (inputs, outputs) `asked`, fewer than the
    /// feeds and sends need on one side or both.
    #[non_exhaustive]
    TooSmall {
        /// The (inputs, outputs) asked for.
        asked: (u32, u32),
        /// The (inputs, outputs) the feeds and sends need.
        needs: (u32, u32),
    },
}

/// One of the bridge's two threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BridgeThread {
    /// The main thread: the receives, the clock, the host's requests.
    Main,
    /// The real-time thread: the card and the sends.
    RealTime,
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BridgeError::NotInstalled => write!(f, "the Anyway Card is not installed"),
            BridgeError::Owned { pid: Some(pid) } => {
                write!(f, "another program (pid {pid}) owns the card")
            }
            BridgeError::Owned { pid: None } => write!(f, "another program owns the card"),
            BridgeError::Card(error) => write!(f, "the card: {error}"),
            BridgeError::TooManyChannels { asked, most } => write!(
                f,
                "{asked} channels a side asked: the card has at most {most}"
            ),
            BridgeError::ResizeTimedOut {
                asked: (inputs, outputs),
                grow: false,
            } => write!(
                f,
                "the card did not take {inputs} in, {outputs} out within 5 s"
            ),
            BridgeError::ResizeTimedOut {
                asked: (inputs, outputs),
                grow: true,
            } => write!(
                f,
                "the card did not grow to {inputs} in, {outputs} out within 5 s"
            ),
            BridgeError::Spawn(error) => {
                write!(f, "a thread of the bridge could not start: {error}")
            }
            BridgeError::Stopped { failed, .. } => match failed {
                None => write!(f, "the bridge has stopped"),
                Some(BridgeThread::Main) => write!(f, "a thread of the bridge failed"),
                Some(BridgeThread::RealTime) => {
                    write!(f, "the card's thread failed; the card is released")
                }
            },
            BridgeError::Ptp(error) => write!(f, "PTP could not start: {error}"),
            BridgeError::NoMaster => write!(f, "no PTP master on this network"),
            BridgeError::GaveUp => write!(f, "the wait for a PTP lock was given up"),
            BridgeError::Full { capacity } => write!(f, "no room: all {capacity} are taken"),
            BridgeError::UnknownId => write!(f, "no such feed or send"),
            BridgeError::Map(what) | BridgeError::Spec(what) => write!(f, "{what}"),
            BridgeError::Send(error) => write!(f, "the send could not open: {error}"),
            BridgeError::TooSmall { asked, needs } => write!(
                f,
                "a card of {} in, {} out is too small: the feeds and sends need {} in, {} out",
                asked.0, asked.1, needs.0, needs.1
            ),
        }
    }
}

impl std::error::Error for BridgeError {}

/// A feed's map as the real-time thread takes it (a channel not heard is
/// [`NO_INPUT`]), if it is no longer than [`FeedSpec::MOST_CHANNELS`]
/// and every input it names is on a card of `inputs`.
/// A feed's map naming one input for two stream channels is refused,
/// naming the input and both channels (all from 1).
pub(crate) fn feed_map(map: &[Option<u16>], inputs: usize) -> Result<Box<[u16]>, BridgeError> {
    if map.len() > FeedSpec::MOST_CHANNELS {
        return Err(BridgeError::Map(format!(
            "the map has {} stream channels, more than a stream has ({})",
            map.len(),
            FeedSpec::MOST_CHANNELS
        )));
    }
    map.iter()
        .enumerate()
        .map(|(channel, input)| match *input {
            None => Ok(NO_INPUT),
            Some(input) if (input as usize) < inputs && input != NO_INPUT => {
                match map[..channel]
                    .iter()
                    .position(|&other| other == Some(input))
                {
                    Some(first) => Err(BridgeError::Map(format!(
                        "the map puts stream channels {} and {} both on input {}",
                        first + 1,
                        channel + 1,
                        input as u32 + 1
                    ))),
                    None => Ok(input),
                }
            }
            Some(input) => Err(BridgeError::Map(format!(
                "the map names input {} of a card with {inputs}",
                input as u32 + 1
            ))),
        })
        .collect()
}

/// What can be known wrong with a send before it is opened, without a
/// clock: [`BridgeError::Spec`] for a name that is empty, longer than
/// [`SendSpec::MOST_NAME_BYTES`] or holds a control character (it is a
/// line of the stream's description), a port of 0, a session id of 0 or
/// past 32 bits, a destination that is not an IPv4 multicast address, or a
/// group or port the network keeps for itself ([`anyway_stream::send_session::kept_group`],
/// [`kept_port`]).
/// Its outputs are [`send_outputs`]'s.
pub(crate) fn check_send(spec: &SendSpec) -> Result<(), BridgeError> {
    let refused = |what: String| Err(BridgeError::Spec(what));
    let name = &spec.name;
    if name.is_empty() {
        return refused("a send's name is empty".into());
    }
    if name.len() > SendSpec::MOST_NAME_BYTES {
        return refused(format!(
            "a send's name is {} bytes, more than {}",
            name.len(),
            SendSpec::MOST_NAME_BYTES
        ));
    }
    if name.chars().any(char::is_control) {
        return refused(format!(
            "send \"{}\" has a control character in its name",
            name.escape_debug()
        ));
    }
    if spec.port == 0 {
        return refused(format!("send \"{name}\" has port 0"));
    }
    if let Some(kept) = kept_port(spec.port) {
        return refused(format!(
            "send \"{name}\" has port {}, which is kept for {kept}",
            spec.port
        ));
    }
    if let Some(id) = spec.session_id {
        if id == 0 || id > u32::MAX as u64 {
            return refused(format!(
                "send \"{name}\" has session id {id}: it must be 1 to {}",
                u32::MAX
            ));
        }
    }
    if let Some(destination) = spec.destination {
        if !destination.is_multicast() {
            return refused(format!(
                "send \"{name}\" has destination {destination}, not an IPv4 multicast address"
            ));
        }
        if let Some(kept) = kept_group(destination) {
            return refused(format!(
                "send \"{name}\" has destination {destination}, which is kept for {kept}"
            ));
        }
    }
    Ok(())
}

/// What a UDP port is kept for, if a send may not use it: PTP's event and
/// general messages (319, 320) and the announcements (SAP, 9875).
fn kept_port(port: u16) -> Option<&'static str> {
    match port {
        319 | 320 => Some("PTP"),
        9875 => Some("announcements (SAP)"),
        _ => None,
    }
}

/// What is wrong with a bridge's configuration, as its start refuses it
/// ([`BridgeError::Spec`]): a capacity past [`Capacity::MOST_EACH`], or
/// a link offset that is not a number of milliseconds from 0 to
/// [`BridgeConfig::MOST_LINK_OFFSET_MS`]. (The interface is checked
/// where the bridge starts on a real network.)
pub(crate) fn check_config(config: &BridgeConfig) -> Result<(), BridgeError> {
    config.capacity.checked()?;
    config.format()?;
    if let Some(ms) = config.link_offset_ms {
        if !(0.0..=BridgeConfig::MOST_LINK_OFFSET_MS).contains(&ms) {
            return Err(BridgeError::Spec(format!(
                "a link offset of {ms} ms: it must be 0 to {} ms",
                BridgeConfig::MOST_LINK_OFFSET_MS
            )));
        }
    }
    Ok(())
}

/// Send `name`'s outputs as the real-time thread takes them, if they are
/// at least one, no more than a stream has channels (the library's
/// `check_channels`), each named once, and all on a card of `outputs`;
/// else [`BridgeError::Map`], naming the send. Off the real-time thread: it
/// allocates the list, which goes back to be dropped off it.
pub(crate) fn send_outputs(
    name: &str,
    chosen: &[u16],
    outputs: usize,
) -> Result<Box<[u16]>, BridgeError> {
    let refused = |what: String| Err(BridgeError::Map(format!("send \"{name}\" {what}")));
    if chosen.is_empty() {
        return refused("names no card outputs".into());
    }
    let channels = u16::try_from(chosen.len()).unwrap_or(u16::MAX);
    if check_channels(channels).is_err() {
        return refused(format!(
            "names {} card outputs, more than a stream has channels",
            chosen.len()
        ));
    }
    for (at, &output) in chosen.iter().enumerate() {
        if chosen[..at].contains(&output) {
            return refused(format!("names card output {} twice", output as u32 + 1));
        }
    }
    if let Some(&past) = chosen.iter().find(|&&output| output as usize >= outputs) {
        return refused(format!(
            "names card output {} of a card with {outputs}",
            past as u32 + 1
        ));
    }
    Ok(chosen.into())
}

/// The bound a feed's or a send's channels are checked against with no
/// card ([`SendSpec::check`], [`FeedSpec::check`]): no card has more than
/// 256 a side today. With a card, its own most is what counts
/// ([`CardHost::most_channels`](crate::CardHost::most_channels)).
const MOST_ANY_CARD: usize = 256;

impl SendSpec {
    /// What can be known wrong with this send alone, with no bridge and no
    /// card, as `Bridge::add_send` would refuse it: [`BridgeError::Spec`]
    /// for a name that is empty, longer than [`SendSpec::MOST_NAME_BYTES`]
    /// or holds a control character, a port of 0, a session id of 0 or past
    /// 32 bits, a destination that is not IPv4 multicast, or a group or port
    /// the network keeps for itself (224.0.0.0/24, PTP's groups
    /// 224.0.1.129 to 224.0.1.132, SAP's 239.255.255.255 and
    /// 224.2.127.254; ports 319 and 320 of PTP, 9875 of SAP);
    /// [`BridgeError::Map`] for outputs that are none, more than a stream
    /// has channels, one twice, or one past 256 (no card has more a side
    /// today). Not known here: whether it is the same stream as another
    /// send of the bridge, or whether the outputs are past the card's own
    /// most.
    pub fn check(&self) -> Result<(), BridgeError> {
        check_send(self)?;
        send_outputs(&self.name, &self.outputs, MOST_ANY_CARD).map(drop)
    }
}

impl FeedSpec {
    /// What can be known wrong with this feed alone, with no bridge and no
    /// card, as `Bridge::add_feed` would refuse it: [`BridgeError::Map`]
    /// for a map longer than [`FeedSpec::MOST_CHANNELS`], one naming an
    /// input past 256 (no card has more a side today)
    /// or one input for two stream channels. Not known here: the inputs
    /// another feed takes, or whether an input is past the card's own most.
    pub fn check(&self) -> Result<(), BridgeError> {
        feed_map(&self.map, MOST_ANY_CARD).map(drop)
    }
}

/// The card's (inputs, outputs) to ask for so that a feed's `map` fits a
/// card of `card` now: none when it fits already. The inputs grow to the
/// highest the map names, the outputs are kept; nothing shrinks. An input
/// past the most a side the card can have, `most`, is
/// [`BridgeError::Map`].
pub(crate) fn grow_for_feed(
    card: (usize, usize),
    map: &[Option<u16>],
    most: usize,
) -> Result<Option<(u32, u32)>, BridgeError> {
    let map = feed_map(map, most)?;
    let wants = map
        .iter()
        .filter(|&&input| input != NO_INPUT)
        .map(|&input| input as usize + 1)
        .max()
        .unwrap_or(0);
    Ok(grown(card, (wants, 0), most))
}

/// The card's (inputs, outputs) to ask for so that send `name` of
/// `outputs` fits a card of `card` now: none when it fits already. The
/// outputs grow to the highest it names, plus one; the inputs are kept;
/// nothing shrinks. Outputs [`send_outputs`] refuses on a card of the
/// most channels a side it can have, `most`, are [`BridgeError::Map`].
pub(crate) fn grow_for_send(
    card: (usize, usize),
    name: &str,
    outputs: &[u16],
    most: usize,
) -> Result<Option<(u32, u32)>, BridgeError> {
    let outputs = send_outputs(name, outputs, most)?;
    let wants = outputs.iter().map(|&output| output as usize + 1).max();
    Ok(grown(card, (0, wants.unwrap_or(0)), most))
}

/// The counts a card of `card`, at most `most` a side, takes to hold
/// `wants`, if it does not.
fn grown(card: (usize, usize), wants: (usize, usize), most: usize) -> Option<(u32, u32)> {
    if wants.0 <= card.0 && wants.1 <= card.1 {
        return None;
    }
    // The card has at least 2 each way.
    let side = |now: usize, wants: usize| now.max(wants).max(2).min(most) as u32;
    Some((side(card.0, wants.0), side(card.1, wants.1)))
}

/// Whether a host may size the card to `asked` (inputs, outputs) while
/// the feeds and sends need `needs`: [`BridgeError::TooSmall`] below them
/// on either side.
pub(crate) fn holds_needs(asked: (u32, u32), needs: (u32, u32)) -> Result<(), BridgeError> {
    if asked.0 < needs.0 || asked.1 < needs.1 {
        return Err(BridgeError::TooSmall { asked, needs });
    }
    Ok(())
}

/// What the card's clock is doing, from the real-time thread's line state
/// (0 no clock, 1 settling, 2 locked), the clock the card follows, how long
/// it has been settling, why it might be, the PTP service's grandmaster and
/// jitter (if there is a service), and the feed whose clock times the card.
pub(crate) fn clock_state(
    line_state: u8,
    card: CardClock,
    settling_for_ns: Option<i64>,
    why: SettleWhy,
    ptp: Option<(String, f64)>,
    stream: Option<FeedId>,
) -> ClockState {
    match (line_state, card) {
        (0, _) => ClockState::None,
        (1, CardClock::Waiting) => ClockState::Held,
        (1, clock) => {
            let for_ns = settling_for_ns.unwrap_or(0);
            ClockState::Settling {
                clock,
                for_ns,
                why: (for_ns > LONG_SETTLE_NS).then_some(why),
            }
        }
        (_, CardClock::Ptp) => match ptp {
            Some((grandmaster, jitter_ns)) => ClockState::Ptp {
                grandmaster,
                jitter_ns,
            },
            None => ClockState::Settling {
                clock: CardClock::Ptp,
                for_ns: 0,
                why: None,
            },
        },
        (_, CardClock::Stream) => match stream {
            Some(feed) => ClockState::Stream { feed },
            None => ClockState::Held,
        },
        (_, CardClock::Mac) => ClockState::Mac,
        (_, CardClock::Waiting) => ClockState::Held,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spec_checks_what_it_can_know_alone() {
        let mut send = SendSpec::new("Desk", vec![0, 1]);
        assert_eq!(send.check(), Ok(()));
        send.port = 0;
        assert_eq!(
            send.check(),
            Err(BridgeError::Spec("send \"Desk\" has port 0".into()))
        );
        let past = SendSpec::new("Desk", vec![0, MOST_ANY_CARD as u16]);
        assert_eq!(
            past.check(),
            Err(BridgeError::Map(
                "send \"Desk\" names card output 257 of a card with 256".into()
            ))
        );
        assert_eq!(FeedSpec::new("Stage", vec![Some(0), None]).check(), Ok(()));
        let twice = FeedSpec::new("Stage", vec![Some(3), Some(3)]);
        assert_eq!(
            twice.check(),
            Err(BridgeError::Map(
                "the map puts stream channels 1 and 2 both on input 4".into()
            ))
        );
        let past = FeedSpec::new("Stage", vec![Some(MOST_ANY_CARD as u16)]);
        assert_eq!(
            past.check(),
            Err(BridgeError::Map(
                "the map names input 257 of a card with 256".into()
            ))
        );
    }

    #[test]
    fn a_map_naming_an_input_past_the_card_is_refused_with_it() {
        assert_eq!(
            *feed_map(&[Some(3), None, Some(0)], 4).unwrap(),
            [3, NO_INPUT, 0]
        );
        assert_eq!(
            feed_map(&[Some(0), Some(4)], 4),
            Err(BridgeError::Map(
                "the map names input 5 of a card with 4".into()
            ))
        );
        // One input twice: the input and both stream channels, from 1.
        assert_eq!(
            feed_map(&[Some(2), Some(7), None, Some(7)], 16),
            Err(BridgeError::Map(
                "the map puts stream channels 2 and 4 both on input 8".into()
            ))
        );
        assert!(matches!(
            grow_for_feed((2, 2), &[Some(30), Some(30)], 256),
            Err(BridgeError::Map(_))
        ));
        assert_eq!(
            feed_map(&[Some(NO_INPUT)], 1 << 17),
            Err(BridgeError::Map(
                "the map names input 65536 of a card with 131072".into()
            ))
        );
    }

    #[test]
    fn the_card_grows_for_what_is_added_never_shrinks_and_not_past_256() {
        // A feed: the inputs up to the highest it names, the outputs kept.
        assert_eq!(grow_for_feed((16, 8), &[Some(3), None], 256), Ok(None));
        assert_eq!(grow_for_feed((16, 8), &[Some(15)], 256), Ok(None));
        assert_eq!(
            grow_for_feed((16, 8), &[None, Some(16)], 256),
            Ok(Some((17, 8)))
        );
        assert_eq!(grow_for_feed((2, 2), &[Some(255)], 256), Ok(Some((256, 2))));
        assert_eq!(grow_for_feed((16, 8), &[None, None], 256), Ok(None));
        assert_eq!(
            grow_for_feed((16, 8), &[Some(0), Some(256)], 256),
            Err(BridgeError::Map(
                "the map names input 257 of a card with 256".into()
            ))
        );
        // A send: the outputs up to the highest it names, the inputs kept.
        assert_eq!(grow_for_send((16, 8), "S", &[6, 7], 256), Ok(None));
        assert_eq!(
            grow_for_send((16, 8), "S", &[8, 9], 256),
            Ok(Some((16, 10)))
        );
        assert_eq!(
            grow_for_send((4, 2), "S", &[254, 255], 256),
            Ok(Some((4, 256)))
        );
        // Any outputs, in any order: the highest counts.
        assert_eq!(
            grow_for_send((16, 8), "S", &[0, 9], 256),
            Ok(Some((16, 10)))
        );
        assert_eq!(
            grow_for_send((16, 8), "S", &[9, 8], 256),
            Ok(Some((16, 10)))
        );
        assert_eq!(
            grow_for_send((16, 8), "S", &[255, 256], 256),
            Err(BridgeError::Map(
                "send \"S\" names card output 257 of a card with 256".into()
            ))
        );
        assert_eq!(
            grow_for_send((16, 8), "S", &[], 256),
            Err(BridgeError::Map("send \"S\" names no card outputs".into()))
        );
    }

    #[test]
    fn the_card_grows_no_further_than_its_own_most() {
        assert_eq!(grow_for_feed((2, 2), &[Some(7)], 8), Ok(Some((8, 2))));
        assert_eq!(
            grow_for_feed((2, 2), &[Some(8)], 8),
            Err(BridgeError::Map(
                "the map names input 9 of a card with 8".into()
            ))
        );
        assert_eq!(grow_for_send((2, 2), "S", &[7], 8), Ok(Some((2, 8))));
        assert_eq!(
            grow_for_send((2, 2), "S", &[8], 8),
            Err(BridgeError::Map(
                "send \"S\" names card output 9 of a card with 8".into()
            ))
        );
    }

    #[test]
    fn an_owner_or_a_size_refused_is_said_in_words() {
        let owned = |pid| BridgeError::Owned { pid }.to_string();
        assert_eq!(
            owned(Some(4242)),
            "another program (pid 4242) owns the card"
        );
        assert_eq!(owned(None), "another program owns the card");
        assert_eq!(
            BridgeError::TooManyChannels {
                asked: 300,
                most: 256
            }
            .to_string(),
            "300 channels a side asked: the card has at most 256"
        );
    }

    #[test]
    fn a_host_may_not_size_the_card_below_the_needs() {
        assert_eq!(holds_needs((16, 8), (16, 8)), Ok(()));
        assert_eq!(holds_needs((32, 2), (10, 0)), Ok(()));
        assert_eq!(holds_needs((2, 2), (0, 0)), Ok(()));
        for asked in [(15, 8), (16, 7), (2, 2)] {
            let refused = holds_needs(asked, (16, 8));
            assert_eq!(
                refused,
                Err(BridgeError::TooSmall {
                    asked,
                    needs: (16, 8)
                })
            );
        }
        assert_eq!(
            BridgeError::TooSmall {
                asked: (8, 2),
                needs: (10, 4)
            }
            .to_string(),
            "a card of 8 in, 2 out is too small: the feeds and sends need 10 in, 4 out"
        );
    }

    #[test]
    fn a_send_takes_any_outputs_on_the_card_in_its_order_each_once() {
        assert_eq!(*send_outputs("S", &[4, 5], 8).unwrap(), [4, 5]);
        assert_eq!(*send_outputs("S", &[0], 2).unwrap(), [0]);
        assert_eq!(*send_outputs("S", &[0, 4, 8], 16).unwrap(), [0, 4, 8]);
        assert_eq!(*send_outputs("S", &[1, 0], 2).unwrap(), [1, 0]);
        assert_eq!(*send_outputs("S", &[1, 3], 8).unwrap(), [1, 3]);
        let eight: Vec<u16> = (0..8).rev().collect();
        assert_eq!(*send_outputs("S", &eight, 8).unwrap(), *eight);
        let refused = |chosen: &[u16]| send_outputs("Desk", chosen, 16).unwrap_err().to_string();
        // None, more than a stream has, one twice, one past the card.
        assert_eq!(refused(&[]), "send \"Desk\" names no card outputs");
        assert_eq!(
            refused(&[0, 1, 2, 3, 4, 5, 6, 7, 8]),
            "send \"Desk\" names 9 card outputs, more than a stream has channels"
        );
        assert_eq!(
            refused(&[2, 5, 2]),
            "send \"Desk\" names card output 3 twice"
        );
        assert_eq!(
            refused(&[6, 16]),
            "send \"Desk\" names card output 17 of a card with 16"
        );
        for chosen in [&[][..], &[0; 9], &[3, 3]] {
            assert!(matches!(
                send_outputs("Desk", chosen, 16),
                Err(BridgeError::Map(_))
            ));
        }
    }

    #[test]
    fn a_send_to_a_group_or_port_the_network_keeps_for_itself_is_refused() {
        let to = |group: [u8; 4]| {
            let mut send = SendSpec::new("Desk", vec![0, 1]);
            send.destination = Some(Ipv4Addr::from(group));
            send.check()
        };
        assert_eq!(
            to([224, 0, 0, 1]),
            Err(BridgeError::Spec(
                "send \"Desk\" has destination 224.0.0.1, which is kept for the local network's own protocols (224.0.0.0/24)".into()
            ))
        );
        assert_eq!(
            to([224, 0, 1, 129]),
            Err(BridgeError::Spec(
                "send \"Desk\" has destination 224.0.1.129, which is kept for PTP".into()
            ))
        );
        assert_eq!(
            to([239, 255, 255, 255]),
            Err(BridgeError::Spec(
                "send \"Desk\" has destination 239.255.255.255, which is kept for announcements (SAP)".into()
            ))
        );
        for group in [
            [224, 0, 0, 0],
            [224, 0, 0, 107],
            [224, 0, 0, 255],
            [224, 0, 1, 130],
            [224, 0, 1, 131],
            [224, 0, 1, 132],
            [224, 2, 127, 254],
        ] {
            assert!(matches!(to(group), Err(BridgeError::Spec(_))), "{group:?}");
        }
        for group in [
            [239, 69, 0, 1],
            [224, 0, 1, 128],
            [224, 0, 1, 133],
            [239, 255, 255, 254],
        ] {
            assert_eq!(to(group), Ok(()), "{group:?}");
        }
        let on = |port: u16| {
            let mut send = SendSpec::new("Desk", vec![0, 1]);
            send.port = port;
            send.check()
        };
        assert_eq!(
            on(319),
            Err(BridgeError::Spec(
                "send \"Desk\" has port 319, which is kept for PTP".into()
            ))
        );
        assert_eq!(
            on(320),
            Err(BridgeError::Spec(
                "send \"Desk\" has port 320, which is kept for PTP".into()
            ))
        );
        assert_eq!(
            on(9875),
            Err(BridgeError::Spec(
                "send \"Desk\" has port 9875, which is kept for announcements (SAP)".into()
            ))
        );
        for port in [5004, 5006, 318, 321, 9874, 9876] {
            assert_eq!(on(port), Ok(()), "{port}");
        }
    }

    #[test]
    fn a_map_longer_than_a_stream_can_be_is_refused_before_it_is_read() {
        let most: Vec<Option<u16>> = (0..64).map(Some).collect();
        assert_eq!(FeedSpec::new("Stage", most).check(), Ok(()));
        // Every channel on one input: the length is what is refused.
        let long = FeedSpec::new("Stage", vec![Some(0); 65]);
        assert_eq!(
            long.check(),
            Err(BridgeError::Map(
                "the map has 65 stream channels, more than a stream has (64)".into()
            ))
        );
        assert_eq!(
            feed_map(&vec![None; 100_000], 256),
            Err(BridgeError::Map(
                "the map has 100000 stream channels, more than a stream has (64)".into()
            ))
        );
    }

    #[test]
    fn a_capacity_past_the_most_the_bridge_has_room_for_is_refused() {
        assert_eq!(
            Capacity::new(256, 256),
            Ok(Capacity {
                feeds: 256,
                sends: 256
            })
        );
        assert_eq!(Capacity::new(0, 0), Ok(Capacity { feeds: 0, sends: 0 }));
        assert_eq!(
            Capacity::new(257, 1),
            Err(BridgeError::Spec(
                "room for 257 feeds asked: the bridge has room for at most 256".into()
            ))
        );
        assert_eq!(
            Capacity::new(1, usize::MAX),
            Err(BridgeError::Spec(format!(
                "room for {} sends asked: the bridge has room for at most 256",
                usize::MAX
            )))
        );
    }

    #[test]
    fn a_link_offset_that_is_no_number_of_milliseconds_or_past_the_ceiling_is_refused() {
        let with = |ms: Option<f64>| {
            let capacity = Capacity { feeds: 1, sends: 1 };
            let mut config =
                BridgeConfig::new(Ipv4Addr::new(192, 0, 2, 1), ClockPolicy::Mac, capacity);
            config.link_offset_ms = ms;
            check_config(&config)
        };
        for fine in [None, Some(0.0), Some(5.0), Some(500.0)] {
            assert_eq!(with(fine), Ok(()), "{fine:?}");
        }
        assert_eq!(
            with(Some(f64::NAN)),
            Err(BridgeError::Spec(
                "a link offset of NaN ms: it must be 0 to 500 ms".into()
            ))
        );
        assert_eq!(
            with(Some(-1.0)),
            Err(BridgeError::Spec(
                "a link offset of -1 ms: it must be 0 to 500 ms".into()
            ))
        );
        assert_eq!(
            with(Some(500.5)),
            Err(BridgeError::Spec(
                "a link offset of 500.5 ms: it must be 0 to 500 ms".into()
            ))
        );
        assert!(matches!(
            with(Some(f64::INFINITY)),
            Err(BridgeError::Spec(_))
        ));
        // A capacity set past the most after it was made.
        let mut config = BridgeConfig::new(
            Ipv4Addr::new(192, 0, 2, 1),
            ClockPolicy::Mac,
            Capacity { feeds: 1, sends: 1 },
        );
        config.capacity.feeds = 1_000;
        assert_eq!(
            check_config(&config),
            Err(BridgeError::Spec(
                "room for 1000 feeds asked: the bridge has room for at most 256".into()
            ))
        );
    }

    #[test]
    fn the_clock_state_says_what_the_status_line_said() {
        let why = SettleWhy::NoProgram;
        let ptp = || Some(("gm".to_string(), 1_000.0));
        assert_eq!(
            clock_state(0, CardClock::Ptp, None, why, ptp(), None),
            ClockState::None
        );
        assert_eq!(
            clock_state(1, CardClock::Waiting, Some(0), why, None, None),
            ClockState::Held
        );
        assert_eq!(
            clock_state(1, CardClock::Ptp, Some(LONG_SETTLE_NS), why, ptp(), None),
            ClockState::Settling {
                clock: CardClock::Ptp,
                for_ns: LONG_SETTLE_NS,
                why: None
            }
        );
        assert_eq!(
            clock_state(1, CardClock::Mac, Some(LONG_SETTLE_NS + 1), why, None, None),
            ClockState::Settling {
                clock: CardClock::Mac,
                for_ns: LONG_SETTLE_NS + 1,
                why: Some(why)
            }
        );
        assert_eq!(
            clock_state(2, CardClock::Ptp, None, why, ptp(), None),
            ClockState::Ptp {
                grandmaster: "gm".into(),
                jitter_ns: 1_000.0
            }
        );
        assert_eq!(
            clock_state(2, CardClock::Stream, None, why, None, Some(FeedId(3))),
            ClockState::Stream { feed: FeedId(3) }
        );
        assert_eq!(
            clock_state(2, CardClock::Mac, None, why, None, None),
            ClockState::Mac
        );
        assert_eq!(
            clock_state(2, CardClock::Waiting, None, why, None, None),
            ClockState::Held
        );
    }
}
