// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! [`Bridge`]: the handle a long-lived host uses to drive the card's bridge
//! to the network, with feeds and sends added and removed while audio runs,
//! on any system's card ([`CardHost`]).
//!
//! [`Bridge::own`] owns the card (an [`Owned`] card can be sized and
//! named first); [`Owned::start`] starts the PTP service its
//! [`ClockPolicy`] asks for, and spawns two threads: the real-time one
//! ("anyway-card", [`run_engine`]) and an ordinary one
//! ("anyway-card-main") that owns the [`Main`] of the main thread's rules.
//! Every 50 ms that thread does what a pass of `anyway card` does
//! ([`Main::housekeeping`], [`Main::look_after`] each slot) and publishes
//! the [`BridgeState`] and the [`Event`]s behind a mutex only it and the
//! host touch; between passes it carries out the host's requests, which
//! come through a channel. The bridge finds no streams itself: the host
//! describes each feed's stream ([`Bridge::describe_feed`]). Nothing here
//! prints.

use std::any::Any;
use std::marker::PhantomData;
use std::net::Ipv4Addr;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, sync_channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::host::{CardError, CardHost};
use crate::line::CardIo;
use crate::main_thread::{
    lock_wait, ptp_to_start, start_clock, wait_for_lock, Main, Network, Session, Told, Waited,
};
use crate::rt::{
    queue_sizes, run_engine, take_peak, Clock, Engine, HandBack, HostReceive, Returned, SendSlot,
    Sending, Shared,
};
use crate::rules::{
    noisy_jitter, settle_why, CardClock, CardFormat, MatchRefusal, SettleTimer, Stopped,
};
use crate::state::{
    check_config, clock_state, grow_for_feed, grow_for_send, holds_needs, send_outputs,
    BridgeConfig, BridgeError, BridgeState, BridgeThread, ClockPolicy, Event, FeedId, FeedSpec,
    FeedState, SendId, SendSpec, SendState,
};
use anyway_stream::clock::{ClockModel, ClockSource};
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::ordinary_clock::ClockStatus;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::sdp::StreamInfo;
use anyway_stream::ptp_service::{PtpConfig, PtpService};
use anyway_stream::receive_session::{OnSyncFailure, ReceiveOptions, ReceiveSession};
use anyway_stream::redescribe::DescriptionSource;
use anyway_stream::send_session::{SendConfig, SendSession};

/// How often the main thread makes a pass.
const PASS_NS: i64 = 50_000_000;

/// The most pieces of [`CardHost::news`] taken in one pass: more wait for
/// the next.
const NEWS_A_PASS: usize = 8;
/// How long the main thread waits for the real-time thread to park before
/// a host's remake ([`CardHost::remake`]): a pass of the real-time thread
/// is a millisecond, so this is only reached when it is attaching the card
/// again (100 ms a try) or stalled.
const PARK_WAIT_NS: i64 = 200_000_000;

/// After a park that did not come (the real-time thread attaching the card
/// again, say), how long before the next is asked.
const PARK_AGAIN_NS: i64 = 1_000_000_000;

/// How long the card may take to change its size, once started (kept in
/// [`Shared::resize_wait_ns`], where a test that wants the time-out sets
/// it shorter).
pub(crate) const RESIZE_NS: i64 = 5_000_000_000;

/// How long a host's request whose answer never came waits for the main
/// thread to end or to publish what stopped it (kept in
/// [`Shared::ask_wait_ns`], where a test that wants the time-out sets it
/// shorter).
pub(crate) const ASK_WAIT_NS: i64 = 5_000_000_000;

/// Opens one send of the card's outputs (checked: [`send_outputs`], on a
/// card of `most` outputs), in the order `spec.outputs` names them, on
/// `model`, under `ptp` if given; gives it and its description. The list
/// of outputs it carries is allocated here, off the real-time thread, and
/// dropped off it.
pub(crate) fn open_send(
    interface: Ipv4Addr,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    spec: &SendSpec,
    model: ClockModel,
    most: usize,
    format: CardFormat,
) -> Result<(SendSlot, StreamInfo), String> {
    let outputs =
        send_outputs(&spec.name, &spec.outputs, most).map_err(|error| error.to_string())?;
    let channels = outputs.len();
    let mut config = SendConfig::new(spec.name.clone(), channels as u16);
    config.destination = spec.destination;
    config.port = spec.port;
    config.domain = domain;
    config.session_id = spec.session_id;
    config.late_burst = spec.late_burst;
    config.fragments = spec.fragments;
    // The card's own frames, at its rate, in its packets.
    config.sample_rate = format.rate();
    config.frames_per_packet = format.packet_frames();
    let session =
        SendSession::open(interface, config, ptp, model).map_err(|error| error.to_string())?;
    let description = session.stream().clone();
    Ok((SendSlot::new(session, outputs), description))
}

/// The network as the bridge's main thread uses it: the PTP service if
/// there is one, the descriptions the host gave, the most outputs the
/// card can have (its [`CardHost::most_channels`]) and the card's format,
/// which every send is opened at.
struct HostNet {
    interface: Ipv4Addr,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    described: Vec<Option<StreamInfo>>,
    most_channels: usize,
    format: CardFormat,
}

impl Network for HostNet {
    type Session = HostReceive;
    type Send = SendSlot;

    fn interface(&self) -> Ipv4Addr {
        self.interface
    }

    fn has_ptp(&self) -> bool {
        self.ptp.is_some()
    }

    fn ptp_model(&self) -> Option<ClockModel> {
        self.ptp.as_ref().and_then(|ptp| ptp.clock())
    }

    fn ptp_jitter_ns(&self) -> f64 {
        self.ptp
            .as_ref()
            .map_or(0.0, |ptp| ptp.status().follower.jitter_ns)
    }

    fn ptp_grandmaster(&self) -> String {
        self.ptp
            .as_ref()
            .map(|ptp| ptp.status().grandmaster().unwrap_or_default().to_string())
            .unwrap_or_default()
    }

    fn ptp_follow(&self) -> Option<(String, f64)> {
        let status = self.ptp.as_ref()?.status();
        let grandmaster = status.grandmaster().unwrap_or_default().to_string();
        Some((grandmaster, status.follower.jitter_ns))
    }

    fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>> {
        self.ptp.clone().map(|ptp| ptp as Arc<dyn ClockSource>)
    }

    fn find(&self, slot: usize) -> Option<StreamInfo> {
        self.described.get(slot).cloned().flatten()
    }

    fn describe(&mut self, slot: usize, description: Option<StreamInfo>) {
        if self.described.len() <= slot {
            self.described.resize(slot + 1, None);
        }
        self.described[slot] = description;
    }

    fn start(
        &mut self,
        stream: &StreamInfo,
        sources: &[Ipv4Addr],
        with_ptp: bool,
        options: ReceiveOptions,
    ) -> Result<HostReceive, String> {
        let ptp = self.ptp.clone().filter(|_| with_ptp);
        let given_once = DescriptionSource::Fixed;
        ReceiveSession::start_filtered(self.interface, stream, ptp, options, given_once, sources)
            .map(|session| HostReceive::new(session, self.interface))
            .map_err(|e| e.to_string())
    }

    fn set_format(&mut self, format: CardFormat) {
        self.format = format;
    }

    fn open_send(
        &mut self,
        spec: &SendSpec,
        with_ptp: bool,
        model: ClockModel,
    ) -> Result<(SendSlot, StreamInfo), String> {
        let ptp = self.ptp.clone().filter(|_| with_ptp);
        open_send(
            self.interface,
            self.domain,
            ptp,
            spec,
            model,
            self.most_channels,
            self.format,
        )
    }
}

/// A host's request, with where its answer goes.
enum Request {
    AddFeed(FeedSpec, Sender<Result<FeedId, BridgeError>>),
    DescribeFeed(FeedId, Described, Sender<Result<(), BridgeError>>),
    RememberDescription(FeedId, Described, Sender<Result<(), BridgeError>>),
    RemoveFeed(FeedId, Sender<Result<(), BridgeError>>),
    AddSend(SendSpec, Sender<Result<SendId, BridgeError>>),
    RemoveSend(SendId, Sender<Result<(), BridgeError>>),
    SetChannels((u32, u32), Sender<Result<(), BridgeError>>),
    SetNames(Names, Names, Sender<Result<(), BridgeError>>),
    Stop,
}

/// A stream as a host describes it, if it is found, and the addresses its
/// description allows (none: any).
type Described = (Option<StreamInfo>, Vec<Ipv4Addr>);

/// Channel names as a host gives them: (channel from 1, name).
type Names = Vec<(u32, String)>;

/// The most events kept for a host that has not taken them
/// ([`Bridge::events`]): past it the oldest are dropped, and counted in
/// [`BridgeState::events_dropped`].
pub(crate) const MOST_EVENTS: usize = 1024;

/// What the main thread publishes for the host.
#[derive(Default)]
struct Published {
    state: BridgeState,
    events: Vec<Event>,
    /// Each open send's description.
    sends: Vec<(SendId, StreamInfo)>,
    /// The thread of the bridge that failed, once one has.
    failed: Option<BridgeThread>,
    /// The card's format now: as started, or as moved to under match.
    format: CardFormat,
}

impl Published {
    /// Keeps the newest [`MOST_EVENTS`] events, counting those dropped.
    fn bound_events(&mut self) {
        let over = self.events.len().saturating_sub(MOST_EVENTS);
        if over > 0 {
            self.events.drain(..over);
            self.state.events_dropped += over as u64;
        }
    }
}

/// What the bridge's receives do on a sync failure: only say it, unless
/// [`BridgeConfig::retime_on_sync_failure`] asks for a retime. Until the
/// card resamples each feed, a receive timed from its packets is silent
/// there.
fn on_sync_failure(config: &BridgeConfig) -> OnSyncFailure {
    if config.retime_on_sync_failure {
        OnSyncFailure::Retime
    } else {
        OnSyncFailure::Report
    }
}

fn lock(published: &Mutex<Published>) -> MutexGuard<'_, Published> {
    published.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
thread_local! {
    /// Tests only: the next real-time thread started again after a re-rate
    /// on this thread cannot be started.
    static SPAWN_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Starts the card's real-time thread again, after a re-rate.
fn spawn_real_time<T: Send + 'static>(
    run: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<JoinHandle<T>> {
    #[cfg(test)]
    if SPAWN_FAILS.with(|fails| fails.replace(false)) {
        return Err(std::io::Error::other("a test said so"));
    }
    std::thread::Builder::new()
        .name("anyway-card".into())
        .spawn(run)
}

fn lock_engine(engine: &EngineThread) -> MutexGuard<'_, Option<Box<dyn RealTime>>> {
    engine.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The answer to a request the main thread can no longer take: stopped,
/// with what stopped it and the thread that failed, as published.
fn gone(published: &Mutex<Published>) -> BridgeError {
    let published = lock(published);
    BridgeError::Stopped {
        why: published.state.stopped,
        failed: published.failed,
    }
}

/// Records that `thread` failed: [`Stopped::Failed`], with its event,
/// unless the bridge had stopped already.
fn record_failure(published: &mut Published, thread: BridgeThread) {
    if published.state.stopped.is_none() {
        published.state.stopped = Some(Stopped::Failed);
        published.events.push(Event::Stopped(Stopped::Failed));
    }
    published.failed.get_or_insert(thread);
}

/// The bridge between a sound card (`H`: on macOS the Anyway Card,
/// `MacBridge`) and the network, driven by a host.
/// Dropping it stops it, as [`Bridge::stop`] does. Once it has stopped by
/// itself, or a thread of it failed, every request returns
/// [`BridgeError::Stopped`] with what stopped it.
///
/// Once started, the card's owner side (`H`) is held by the bridge's main
/// thread, which answers resizes and renames, and its real-time side
/// (`H::Io`) by the real-time thread. On stop (by the host, by itself, or
/// on a panic of either thread) the sends are withdrawn and the real-time
/// side dropped first, then `H`.
pub struct Bridge<H: CardHost> {
    requests: Sender<Request>,
    published: Arc<Mutex<Published>>,
    shared: Arc<Shared>,
    /// The real-time thread, until the main thread (or, if that failed,
    /// [`Bridge::stop`]) has joined it.
    engine: EngineThread,
    main: Option<JoinHandle<Result<(), BridgeError>>>,
    /// The PTP service, if there is one: for [`Bridge::ptp_status`].
    ptp: Option<Arc<PtpService>>,
    started_on: CardClock,
    /// The card: its owner side is held by the main thread, its real-time
    /// side by the real-time thread (in `engine`).
    card: PhantomData<fn() -> H>,
}

/// The real-time thread, as the threads that stop it see it: whatever
/// engine it runs (its card side and its sends), it is joined the same way.
trait RealTime: Send {
    fn is_finished(&self) -> bool;
    /// Joins it, dropping here what it handed back (its engine, and with
    /// it the card's real-time side): whether it had failed (unwound).
    fn join(self: Box<Self>) -> bool;
    /// Joins it and gives what it handed back (its engine), to run again;
    /// none if it had failed.
    fn join_back(self: Box<Self>) -> Option<Box<dyn Any + Send>>;
}

impl<T: Send + 'static> RealTime for JoinHandle<T> {
    fn is_finished(&self) -> bool {
        JoinHandle::is_finished(self)
    }

    fn join(self: Box<Self>) -> bool {
        match JoinHandle::join(*self) {
            Ok(engine) => {
                drop(engine);
                false
            }
            Err(_) => true,
        }
    }

    fn join_back(self: Box<Self>) -> Option<Box<dyn Any + Send>> {
        JoinHandle::join(*self)
            .ok()
            .map(|engine| Box::new(engine) as Box<dyn Any + Send>)
    }
}

/// The real-time thread's handle, where both the main thread and the
/// host's [`Bridge`] can reach it: it hands back its engine.
type EngineThread = Arc<Mutex<Option<Box<dyn RealTime>>>>;

/// Stops the real-time thread if it is still there and joins it: it drops
/// the sends (withdrawing them) and hands back the engine, which drops the
/// card's real-time side here. (A real-time thread that panicked dropped
/// them as it unwound.) Whether there was a thread and it had failed.
fn stop_engine(shared: &Shared, engine: &EngineThread) -> bool {
    shared.stop.store(true, Ordering::Relaxed);
    let thread = lock_engine(engine).take();
    thread.is_some_and(RealTime::join)
}

/// A sound card, owned and not yet bridged: it can be sized and named
/// before [`Owned::start`]. Its heartbeat (for a card whose claim can go
/// stale, [`CardHost::beat`]) is kept up by each of its calls; a holder
/// that pauses between them for more than a second calls [`Owned::beat`]
/// (another program may take the Mac's card when its owner is silent for
/// 2 s). Dropping it releases the card.
pub struct Owned<H: CardHost> {
    host: H,
}

impl<H: CardHost> Owned<H> {
    /// A card the host has made itself (one that must be told something
    /// first: which sound server, a node's name, a starting size), to size,
    /// name and start like one from [`Bridge::own`], which is the short
    /// form for a card that needs nothing: `Owned::new(H::own()?)`.
    pub fn new(host: H) -> Owned<H> {
        host.beat();
        Owned { host }
    }

    /// Keeps the card's heartbeat up.
    pub fn beat(&self) {
        self.host.beat();
    }

    /// The card's (inputs, outputs).
    pub fn channels(&self) -> (usize, usize) {
        self.beat();
        self.host.channels()
    }

    /// Sizes the card, waiting for the change to land (for as long as the
    /// card allows: the Mac's card 5 s, the heartbeat kept up):
    /// [`BridgeError::ResizeTimedOut`] if it did not, [`BridgeError::Owned`]
    /// if another program took the card meanwhile, [`BridgeError::Card`] if
    /// the card refused it, in its words; [`BridgeError::TooManyChannels`]
    /// past the most a side it can have, before it is asked.
    pub fn set_channels(&mut self, inputs: u32, outputs: u32) -> Result<(), BridgeError> {
        within_most((inputs, outputs), self.host.most_channels())?;
        let want = (inputs as usize, outputs as usize);
        if self.channels() == want {
            return Ok(());
        }
        self.host
            .set_channels(want.0, want.1)
            .map_err(|error| error.into_bridge(Some(((inputs, outputs), false))))
    }

    /// Names the card's channels (from 1; an empty name clears one); every
    /// other channel keeps its name. A channel of 0 or past the most a side
    /// the card can have is [`BridgeError::Map`], before it is asked.
    pub fn set_names(
        &mut self,
        inputs: &[(u32, String)],
        outputs: &[(u32, String)],
    ) -> Result<(), BridgeError> {
        names_within(inputs, outputs, self.host.most_channels())?;
        self.beat();
        let named = self.host.set_names(inputs, outputs);
        self.beat();
        Ok(named?)
    }

    /// Clears every channel's name.
    pub fn clear_names(&mut self) -> Result<(), BridgeError> {
        self.beat();
        let cleared = self.host.clear_names();
        self.beat();
        Ok(cleared?)
    }

    /// Settles the card's clock as `config.policy` says (waiting for a PTP
    /// lock where the policy waits, for up to `config.lock_wait_secs`
    /// (under [`ClockPolicy::Ptp`] it looks at least once; under
    /// [`ClockPolicy::PtpOrStream`] not at all for 0), the heartbeat kept
    /// up meanwhile) and
    /// starts the bridge's threads, with room for `config.capacity`. No
    /// feed or send yet. [`Owned::start_watching`] with a wait never given
    /// up. Refused first ([`BridgeError::Spec`], the card untouched) for a
    /// configuration out of range: a capacity past
    /// [`Capacity::MOST_EACH`](crate::Capacity::MOST_EACH), a link offset
    /// that is not 0 to [`BridgeConfig::MOST_LINK_OFFSET_MS`] (both as
    /// [`BridgeConfig::check`] finds them), or an interface address that is
    /// not this machine's. The address must be up when this is called: an
    /// interface that comes up later (after DHCP, say) needs the start
    /// tried again then. When the system's list of interfaces cannot be
    /// read, the address is not refused.
    pub fn start(self, config: BridgeConfig) -> Result<Bridge<H>, BridgeError> {
        self.start_watching(config, || true)
    }

    /// [`Owned::start`], with `watch` called during the wait for a PTP
    /// lock after each look that found none (every 100 ms; never when the
    /// PTP service could not start, nor when the first look finds a lock):
    /// a host says there that it is waiting, and returns false to give the
    /// wait up ([`BridgeError::GaveUp`], the card released and the PTP
    /// service stopped).
    pub fn start_watching(
        self,
        config: BridgeConfig,
        watch: impl FnMut() -> bool,
    ) -> Result<Bridge<H>, BridgeError> {
        let (interface, domain) = (config.interface, config.domain);
        on_this_machine(interface)?;
        let format = config.format()?;
        let net = |ptp, most_channels| HostNet {
            interface,
            domain,
            ptp,
            described: Vec::new(),
            most_channels,
            format,
        };
        self.start_on(config, watch, None, net, true)
    }

    /// [`Owned::start_watching`] on the network `net` makes of the PTP
    /// service (if there is one) and the most channels a side of the card
    /// ([`HostNet`], or a test's own network). With `start_ptp` false no
    /// PTP service is started: the network's own, if it has one (a
    /// network in memory), is the card's. A service in `ptp` (a test's)
    /// takes the place of the one the policy would start.
    fn start_on<N>(
        self,
        config: BridgeConfig,
        watch: impl FnMut() -> bool,
        ptp: Option<Arc<PtpService>>,
        net: impl FnOnce(Option<Arc<PtpService>>, usize) -> N,
        start_ptp_service: bool,
    ) -> Result<Bridge<H>, BridgeError>
    where
        N: Network + Send + 'static,
        N::Session: Send,
        N::Send: Sending + Send + 'static,
    {
        check_config(&config)?;
        let format = config.format()?;
        let mut host = self.host;
        host.beat();
        if host.rate() != format.rate() {
            // Asked before anything else is started: a card that will not
            // run at the rate leaves nothing to undo.
            host.set_rate(format.rate()).map_err(|error| {
                BridgeError::Card(format!(
                    "the card would not run at {} Hz ({error}); the bridge converts no rate",
                    format.rate()
                ))
            })?;
            host.beat();
        }
        // A service a test hands over takes the place of the one the policy
        // would start ([`Owned::start_with_ptp_service`]).
        let (ptp, ptp_error) = match (ptp, start_ptp_service) {
            (Some(service), _) => (Some(service), None),
            (None, true) => start_ptp(&config)?,
            (None, false) => (None, None),
        };
        host.beat();
        let most = host.most_channels();
        let mut net = net(ptp.clone(), most);
        net.set_format(format);
        let pause = || {
            std::thread::sleep(Duration::from_millis(100));
            host.beat();
        };
        let locked = match lock_wait(config.policy, config.lock_wait_secs) {
            Some(seconds) => match wait_for_lock(&net, seconds, local_now_ns, pause, watch) {
                Waited::Locked => true,
                Waited::TimedOut => false,
                Waited::GaveUp => return Err(BridgeError::GaveUp),
            },
            None => false,
        };
        let clock = start_clock(config.policy, locked)?;
        let (engine_clock, mac_model) = match (clock, net.ptp_clock()) {
            (CardClock::Ptp, Some(ptp)) => (Clock::Source(ptp), None),
            (CardClock::Mac, _) => {
                let model = ClockModel::fixed(local_now_ns(), net::system_tai_ns());
                (Clock::Fixed(model), Some(model))
            }
            _ => (Clock::None, None),
        };
        host.beat();

        let io = host.io()?;
        let capacity = config.capacity;
        let channels = io.channels();
        let shared = Arc::new(Shared::new(capacity));
        shared.set_channels(channels);
        shared
            .card_headroom
            .store(config.card_headroom, Ordering::Relaxed);
        let engine = Engine::new(io, engine_clock, capacity, shared.clone(), most)
            .map_err(|_| {
                BridgeError::Card(format!(
                    "the card has {} in, {} out, more than the {most} a side the bridge handles",
                    channels.0, channels.1
                ))
            })?
            .at(format);
        let (commands_room, back_room) = queue_sizes(capacity);
        let (to_engine, commands) = sync_channel(commands_room);
        let (back, returned) = sync_channel(back_room);
        let back = HandBack::new(back, capacity);
        let engine = std::thread::Builder::new()
            .name("anyway-card".into())
            .spawn(move || run_engine(engine, Vec::new(), commands, back))
            .map_err(|error| BridgeError::Spawn(error.to_string()))?;
        let engine: EngineThread = Arc::new(Mutex::new(Some(Box::new(engine))));

        let mut main = Main::new(
            net,
            config.domain,
            {
                let mut options = ReceiveOptions::default();
                options.stream_clock =
                    config.policy == ClockPolicy::StreamClock || config.stream_timed_receives;
                options.hold_delay = config.hold_delay;
                options.read_behind_frames =
                    config.link_offset_ms.map(|ms| format.frames_in_ms(ms));
                options.on_sync_failure = on_sync_failure(&config);
                options
            },
            clock,
            Vec::new(),
            to_engine,
        );
        main.capacity = capacity;
        main.card_channels = channels;
        main.link_offset_ms = config.link_offset_ms;
        main.set_format(format);
        main.rate_mismatch = config.rate_mismatch;
        main.mac_model = mac_model;
        let mut first = Published {
            format,
            ..Published::default()
        };
        first.state.ptp_error = ptp_error;
        let published = Arc::new(Mutex::new(first));
        let (requests, from_host) = mpsc::channel();
        let thread = MainThread {
            main,
            host,
            shared: shared.clone(),
            returned,
            requests: from_host,
            published: published.clone(),
            settle: SettleTimer::default(),
            stale_told: false,
            reattaches: 0,
            card_trouble: None,
            engine: engine.clone(),
            packet_time_us: config.packet_time_us,
            park_again_at: 0,
        };
        // Handed over once the thread is there, so that a thread that could
        // not start leaves it here, to be dropped after the real-time side.
        let (hand_over, handed) = sync_channel::<MainThread<H, N>>(1);
        let main = std::thread::Builder::new()
            .name("anyway-card-main".into())
            .spawn(move || handed.recv().map_or(Ok(()), MainThread::run));
        let refused = match main {
            Ok(main) => match hand_over.send(thread) {
                Ok(()) => {
                    return Ok(Bridge {
                        requests,
                        published,
                        shared,
                        engine,
                        main: Some(main),
                        ptp,
                        started_on: clock,
                        card: PhantomData,
                    })
                }
                Err(mpsc::SendError(thread)) => (thread, "it ended at once".to_string()),
            },
            Err(error) => (thread, error.to_string()),
        };
        let (thread, error) = refused;
        stop_engine(&shared, &engine);
        drop(thread);
        Err(BridgeError::Spawn(error))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<H: CardHost> Owned<H> {
    /// Starts the bridge as [`Owned::start`] does, on a network in memory
    /// ([`FakeNet`](crate::fake::FakeNet)) instead of
    /// `config.interface`: no socket is opened and nothing is sent, and
    /// the bridge's own threads run as on a real network (feature
    /// `test-support`, outside the crate's stability promise; mostly with
    /// a [`FakeHost`](crate::fake::FakeHost)). The network reports
    /// `config.interface` as its own, and no address is looked for on this
    /// machine. No PTP service is started: a policy that would start one
    /// is refused ([`BridgeError::Ptp`]) unless the network has one in
    /// memory ([`FakeNet::serve_ptp`](crate::fake::FakeNet::serve_ptp)),
    /// which is then the card's (locked at once). With none,
    /// [`ClockPolicy::Mac`] gives working sends (opened at once); under
    /// [`ClockPolicy::StreamClock`] a send waits for ever
    /// ([`Waiting::NoClock`](crate::Waiting::NoClock)).
    pub fn start_in_memory(
        self,
        config: BridgeConfig,
        net: crate::fake::FakeNet,
    ) -> Result<Bridge<H>, BridgeError> {
        if ptp_to_start(config.policy).is_some() && !net.has_ptp_in_memory() {
            return Err(BridgeError::Ptp(
                "a network in memory has no PTP service: start on ClockPolicy::Mac, the only policy \
                 whose sends open in memory (or on ClockPolicy::StreamClock, with no sends)"
                    .into(),
            ));
        }
        net.set_interface(config.interface);
        self.start_on(config, || true, None, |_, _| net, false)
    }

    /// [`Owned::start`] with `ptp` as the PTP service instead of the one
    /// the policy would start (feature `test-support`, outside the crate's
    /// stability promise; for a test's clock on loopback,
    /// `PtpService::start_for_test`): the service's domain must be
    /// `config.domain`. The bridge's own network is the host's, as
    /// [`Owned::start`]'s.
    pub fn start_with_ptp_service(
        self,
        config: BridgeConfig,
        ptp: Arc<PtpService>,
    ) -> Result<Bridge<H>, BridgeError> {
        let (interface, domain) = (config.interface, config.domain);
        on_this_machine(interface)?;
        let format = config.format()?;
        self.start_on(
            config,
            || true,
            Some(ptp),
            |ptp, most_channels| HostNet {
                interface,
                domain,
                ptp,
                described: Vec::new(),
                most_channels,
                format,
            },
            false,
        )
    }
}

/// [`BridgeError::Spec`] for an interface address that is not this
/// machine's: [`on_machine`] on the interfaces that are up now
/// (`anyway_stream::net::interfaces`).
fn on_this_machine(interface: Ipv4Addr) -> Result<(), BridgeError> {
    on_machine(interface, &net::interfaces())
}

/// [`BridgeError::Spec`] for an interface address that is neither
/// loopback nor among `listed` (name, address). An empty list (the
/// system's listing failed, or nothing but loopback is up) proves
/// nothing: not refused.
fn on_machine(interface: Ipv4Addr, listed: &[(String, Ipv4Addr)]) -> Result<(), BridgeError> {
    let ours = interface.is_loopback()
        || listed.is_empty()
        || listed.iter().any(|(_, address)| *address == interface);
    match ours {
        true => Ok(()),
        false => Err(BridgeError::Spec(format!(
            "interface {interface} is not an address of this machine"
        ))),
    }
}

/// [`BridgeError::TooManyChannels`] for a size `asked` (inputs, outputs)
/// with a side past `most`: `asked` the larger side.
fn within_most(asked: (u32, u32), most: usize) -> Result<(), BridgeError> {
    let larger = asked.0.max(asked.1) as usize;
    if larger > most {
        return Err(BridgeError::TooManyChannels {
            asked: larger,
            most,
        });
    }
    Ok(())
}

/// [`BridgeError::Map`] for a name of a channel the card cannot have:
/// 0, or past `most` (channels count from 1), on either side.
fn names_within(
    inputs: &[(u32, String)],
    outputs: &[(u32, String)],
    most: usize,
) -> Result<(), BridgeError> {
    for (side, named) in [("input", inputs), ("output", outputs)] {
        if let Some((channel, _)) = named
            .iter()
            .find(|(channel, _)| *channel == 0 || *channel as usize > most)
        {
            return Err(BridgeError::Map(format!(
                "a name for {side} {channel}: channels run from 1 to {most}"
            )));
        }
    }
    Ok(())
}

impl<H: CardHost> Bridge<H> {
    /// Owns the card, to size and name it before [`Owned::start`]:
    /// [`BridgeError::NotInstalled`] where there is no such card,
    /// [`BridgeError::Owned`] with the pid of the program that owns it
    /// (where the card knows it), or [`BridgeError::Card`] in the card's
    /// words ([`OwnError`](crate::OwnError)).
    pub fn own() -> Result<Owned<H>, BridgeError> {
        Ok(Owned::new(H::own()?))
    }

    /// Owns the card and starts the bridge on it: [`Bridge::own`], then
    /// [`Owned::start`].
    pub fn start(config: BridgeConfig) -> Result<Bridge<H>, BridgeError> {
        Bridge::own()?.start(config)
    }

    /// The rate and packet the card and every stream on it run at: as
    /// started ([`BridgeConfig::rate`], [`BridgeConfig::packet_time_us`]),
    /// or, under [`RateMismatch::Match`](crate::RateMismatch::Match), the
    /// rate the card was moved to ([`Told::Matched`]), in the same packet
    /// time.
    pub fn format(&self) -> CardFormat {
        lock(&self.published).format
    }

    /// The PTP service's status now; none with no service. (Read under the
    /// service's lock, which the real-time thread only tries.)
    pub fn ptp_status(&self) -> Option<ClockStatus> {
        self.ptp.as_ref().map(|ptp| ptp.status())
    }

    /// The PTP service's jitter now, in nanoseconds, when it is over the
    /// 1 ms receivers accept (the threshold the library times receives
    /// by): sends timed by it may be timed by their packets instead. None
    /// with no service, or with a steadier lock.
    pub fn noisy_ptp_jitter_ns(&self) -> Option<f64> {
        self.ptp_status()
            .and_then(|status| noisy_jitter(status.follower.jitter_ns))
    }

    /// The clock the card started on: PTP when locked at the start, this
    /// Mac's, or none yet (waiting for a stream's own clock).
    pub fn started_on(&self) -> CardClock {
        self.started_on
    }

    /// Sends a request to the main thread and waits for its answer.
    fn ask<T>(
        &self,
        request: impl FnOnce(Sender<Result<T, BridgeError>>) -> Request,
    ) -> Result<T, BridgeError> {
        let (answer, answered) = mpsc::channel();
        if self.requests.send(request(answer)).is_ok() {
            if let Ok(result) = answered.recv() {
                return result;
            }
        }
        // The main thread has ended, or is ending: one that panicked drops
        // the request before its failsafe records the failure. Waited for,
        // up to ASK_WAIT_NS, until it has ended or what stopped it is published.
        let wait = self.shared.ask_wait_ns.load(Ordering::Relaxed).max(0) as u64;
        let give_up = Instant::now() + Duration::from_nanos(wait);
        while Instant::now() < give_up {
            let ended = self.main.as_ref().is_none_or(JoinHandle::is_finished);
            let told = {
                let published = lock(&self.published);
                published.failed.is_some() || published.state.stopped.is_some()
            };
            if ended || told {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(gone(&self.published))
    }

    /// Adds a feed: its stream onto the card inputs its map names, joined
    /// once described. A card too small for the map grows first (its
    /// outputs kept), and the feeds and sends carry on once it is attached
    /// again. [`BridgeError::Full`] past the capacity, and
    /// [`BridgeError::Map`] for an input past the most the card can have
    /// ([`CardHost::most_channels`]; the Mac's card: 256). One feed an
    /// input: a map naming a card input another feed (running or waiting
    /// for its stream) already names is refused with [`BridgeError::Map`],
    /// naming both feeds and the first input they share; remove that feed
    /// first. A channel not heard (`None`) clashes with nothing. A map
    /// naming one input for two stream channels is refused with
    /// [`BridgeError::Map`], naming the input and both channels (from 1).
    /// The call may take up to 5 s when the card has to grow.
    ///
    /// Only packets from [`FeedSpec::sources`] are taken, if it names any:
    /// without them, whoever sends to the stream's group is heard under its
    /// name.
    ///
    /// A feed reads its stream with the media clock offset of the
    /// description it was joined under. When the sender comes back on
    /// another offset, or in another format, the stream is joined again as
    /// soon as the host has given the new description, by
    /// [`Bridge::describe_feed`] or [`Bridge::remember_description`]; until
    /// then the feed gives silence, not wrong audio, and, about a second
    /// after the sender is back, says so
    /// ([`Silence::AwaitingDescription`](crate::Silence::AwaitingDescription)).
    ///
    /// **Limit.** The bridge does not look for descriptions itself. A new
    /// offset within a second of the old one is silent too, or late, without
    /// that reason: only [`FeedState::Receiving`]'s `late` may rise. It is
    /// followed by [`Bridge::remember_description`] if the new description
    /// comes within 10 s of the restart, later only by
    /// [`Bridge::describe_feed`].
    pub fn add_feed(&self, spec: FeedSpec) -> Result<FeedId, BridgeError> {
        self.ask(|answer| Request::AddFeed(spec, answer))
    }

    /// Gives feed `id` its stream's description now (none: not found); a
    /// stream received under another description is left at once and joined
    /// again. Use it to act on a change at once; to keep a running stream
    /// for as long as its packets come, use [`Bridge::remember_description`].
    pub fn describe_feed(
        &self,
        id: FeedId,
        description: Option<StreamInfo>,
    ) -> Result<(), BridgeError> {
        self.describe_feed_from(id, description, Vec::new())
    }

    /// [`Bridge::describe_feed`], for a description with an include-mode
    /// source filter: only packets from `sources` are taken
    /// ([`FeedSpec::sources`]; none: from any address, as
    /// [`Bridge::describe_feed`] has it). Other sources than the running
    /// stream's are a change too.
    pub fn describe_feed_from(
        &self,
        id: FeedId,
        description: Option<StreamInfo>,
        sources: Vec<Ipv4Addr>,
    ) -> Result<(), BridgeError> {
        self.ask(|answer| Request::DescribeFeed(id, (description, sources), answer))
    }

    /// Records the latest description of feed `id`'s stream (none: not
    /// found) and leaves a running stream alone: only its packets stopping
    /// end it, and it is joined again from the description remembered then.
    /// A stream whose sender restarted in the last 10 s, or whose packets
    /// cannot be played as they are, and that the description remembered
    /// reads otherwise (another media clock offset or format), is joined
    /// again under it at once.
    /// Use it to follow a browser whose listings may lag or drop while the
    /// packets still come; for a feed not running it is the same as
    /// [`Bridge::describe_feed`].
    pub fn remember_description(
        &self,
        id: FeedId,
        description: Option<StreamInfo>,
    ) -> Result<(), BridgeError> {
        self.remember_description_from(id, description, Vec::new())
    }

    /// [`Bridge::remember_description`], with the sources of the
    /// description's filter, as [`Bridge::describe_feed_from`] takes them.
    /// A running stream is joined for other sources once no packet has come
    /// from those it was joined for in half a second.
    pub fn remember_description_from(
        &self,
        id: FeedId,
        description: Option<StreamInfo>,
        sources: Vec<Ipv4Addr>,
    ) -> Result<(), BridgeError> {
        self.ask(|answer| Request::RememberDescription(id, (description, sources), answer))
    }

    /// Takes feed `id` off the card and leaves its stream.
    pub fn remove_feed(&self, id: FeedId) -> Result<(), BridgeError> {
        self.ask(|answer| Request::RemoveFeed(id, answer))
    }

    /// Adds a send, opened on the clock in force (or once there is one). A
    /// card too small for its outputs grows first, as for
    /// [`Bridge::add_feed`]. [`BridgeError::Full`] past the capacity,
    /// [`BridgeError::Map`] for outputs that are none, more than a stream
    /// has channels, one named twice or past the most the card can have
    /// ([`CardHost::most_channels`]), [`BridgeError::Spec`] for a send
    /// refused as given (a name that is empty, too long or holds a control
    /// character, a port of 0, a
    /// session id of 0 or past 32 bits, a destination that is not multicast,
    /// or the same stream as a send the bridge has: the same name, group and
    /// port, or session id, as asked or by default), and
    /// [`BridgeError::Send`] for an open that failed. The call may take up
    /// to 5 s when the card has to grow. [`SendSpec::check`] makes the
    /// checks that need no bridge beforehand.
    ///
    /// A removed send's stream is free again at once, but a send of the
    /// same stream added before the removed one's withdrawal has gone out
    /// is kept, not opened, until it has (its [`SendState::waiting`] says
    /// so, [`Waiting::Withdrawal`](crate::Waiting::Withdrawal)): receivers
    /// would take that withdrawal for the new one's.
    ///
    /// All of that but [`BridgeError::Send`] is refused before the card is
    /// grown. The card never shrinks by itself, so an open that fails after
    /// the card grew for it leaves the card grown; such an open is one only
    /// the network or the clock can refuse: no socket, say, or a PTP lock
    /// lost while the card grew (`SendError::NoLock` in the library's
    /// words). With no clock yet the send is kept and opened once there is
    /// one.
    ///
    /// **Limits.** After a sleep of the machine, sends timed by PTP hold
    /// until the clock is locked again, and the real-time thread asks them
    /// one at a time, a pass each, so a pass stays a millisecond. Once the
    /// clock is back, each send is timed afresh, and its first packet is
    /// waited for after the one before it: the first pass after the relock
    /// can take up to 2 ms a send, once (issue #26). A send that holds also
    /// delays, by a pass, a send beside it that does not; that cannot last
    /// in this bridge, whose sends share one clock and one record of
    /// sleeps, so they hold together. A send whose interface is away stays
    /// open and goes on trying a packet at a time
    /// ([`SendState::interface_away`]).
    pub fn add_send(&self, spec: SendSpec) -> Result<SendId, BridgeError> {
        self.ask(|answer| Request::AddSend(spec, answer))
    }

    /// Stops send `id` and withdraws its announcement.
    pub fn remove_send(&self, id: SendId) -> Result<(), BridgeError> {
        self.ask(|answer| Request::RemoveSend(id, answer))
    }

    /// The bridge now, as last published (at most a pass old). Taking it
    /// resets the peaks and the least lead.
    pub fn state(&self) -> BridgeState {
        let mut published = lock(&self.published);
        let state = published.state.clone();
        published.state.lead_frames = None;
        for (_, feed) in &mut published.state.feeds {
            if let FeedState::Receiving { peak, .. } = feed {
                *peak = 0.0;
            }
        }
        for (_, send) in &mut published.state.sends {
            send.peak = 0.0;
        }
        state
    }

    /// What happened since last asked, in order. At most the newest 1024
    /// are kept between two calls: older ones are dropped, and counted in
    /// [`BridgeState::events_dropped`]. A host asks at least every few
    /// seconds (the bridge tells at most a few events a pass of its own,
    /// every 50 ms).
    pub fn events(&self) -> Vec<Event> {
        std::mem::take(&mut lock(&self.published).events)
    }

    /// Send `id`'s description, while it is open.
    pub fn send_description(&self, id: SendId) -> Option<StreamInfo> {
        let published = lock(&self.published);
        let found = published.sends.iter().find(|(send, _)| *send == id);
        found.map(|(_, description)| description.clone())
    }

    /// The card's (inputs, outputs) now.
    pub fn channels(&self) -> (usize, usize) {
        self.shared.channels()
    }

    /// Sizes the card, waiting (up to 5 s) for the change to land
    /// ([`BridgeError::ResizeTimedOut`] if it did not, [`BridgeError::Card`]
    /// if the card refused it). [`BridgeError::TooManyChannels`] past the
    /// most a side the card can have, before it is asked.
    /// [`BridgeError::TooSmall`] below what the
    /// feeds and sends need, and the card is left as it is. (A card resized
    /// below them by another program stops the bridge:
    /// [`Stopped::Resized`].) [`BridgeError::Stopped`] once the bridge has
    /// stopped, before anything is asked of the card. The main thread
    /// carries it out, as it does the adds, one request after another: what
    /// the feeds and sends need is what the adds before it left, and an add
    /// after it grows the card from the size it set.
    pub fn set_channels(&self, inputs: u32, outputs: u32) -> Result<(), BridgeError> {
        self.running()?;
        self.ask(|answer| Request::SetChannels((inputs, outputs), answer))
    }

    /// Names the card's channels as [`Owned::set_names`] does (from 1; an
    /// empty name clears one). [`BridgeError::Stopped`] once the bridge has
    /// stopped, before anything is asked of the card. The bridge's main
    /// thread carries it out, one request after another with the resizes
    /// and adds, and makes no pass while the card takes the names (on the
    /// Mac, while Core Audio does); a card that a rename makes stale is
    /// attached again as after a resize (a short break, told once:
    /// [`Event::CardStale`]).
    pub fn set_names(
        &self,
        inputs: &[(u32, String)],
        outputs: &[(u32, String)],
    ) -> Result<(), BridgeError> {
        self.running()?;
        let (inputs, outputs) = (inputs.to_vec(), outputs.to_vec());
        self.ask(|answer| Request::SetNames(inputs, outputs, answer))
    }

    /// [`BridgeError::Stopped`], with what stopped it where known, once
    /// the bridge has stopped by itself or a thread of it failed: another
    /// program may own the card by then, so nothing is asked of it.
    fn running(&self) -> Result<(), BridgeError> {
        let ended = self.main.as_ref().is_none_or(JoinHandle::is_finished);
        let stopped = gone(&self.published);
        match matches!(stopped, BridgeError::Stopped { why: Some(_), .. }) || ended {
            true => Err(stopped),
            false => Ok(()),
        }
    }

    /// Stops the bridge: the sends withdrawn, the streams left, the card
    /// released. [`BridgeError::Stopped`], naming the thread, if a thread
    /// of the bridge had failed.
    pub fn stop(mut self) -> Result<(), BridgeError> {
        self.end()
    }

    fn end(&mut self) -> Result<(), BridgeError> {
        let Some(main) = self.main.take() else {
            return Ok(());
        };
        // It may have stopped by itself already.
        let _ = self.requests.send(Request::Stop);
        let joined = main.join();
        // A main thread that failed did not stop the real-time thread: it
        // would keep the card (and its sends announced) until the process
        // ends.
        let engine_failed = stop_engine(&self.shared, &self.engine);
        // The thread that failed: the main thread if it unwound, else the
        // real-time thread found failed here. (One recorded before is kept.)
        let failed = match joined {
            Ok(result) if !engine_failed => return result,
            Ok(_) => BridgeThread::RealTime,
            Err(_) => BridgeThread::Main,
        };
        let mut published = lock(&self.published);
        record_failure(&mut published, failed);
        Err(BridgeError::Stopped {
            why: published.state.stopped,
            failed: published.failed,
        })
    }
}

impl<H: CardHost> Drop for Bridge<H> {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// The PTP service `config` asks for, and whether the bridge may do
/// without it ([`ptp_to_start`]); `None` when its policy starts none. With
/// a grandmaster priority it serves by preference at it; otherwise it
/// serves by quality ([`BridgeConfig::serve_by_quality`]) or only
/// follows. Either way only on a link known to be wired: on Wi-Fi it
/// follows ([`anyway_stream::ptp_service::PtpService::start_with`]). It
/// writes PTP 2.1 unless [`BridgeConfig::ptp_minor_version`] asks for 2.0
/// (it wrote 2.0 up to 0.1.0-beta.4).
fn ptp_config(config: &BridgeConfig) -> Option<(PtpConfig, bool)> {
    let (priority, optional) = ptp_to_start(config.policy)?;
    let mut ptp = match priority {
        Some(priority1) => PtpConfig::prefer(config.domain, priority1),
        None if config.serve_by_quality => PtpConfig::serve_by_quality(config.domain),
        None => PtpConfig::follow(config.domain),
    };
    ptp.identity = config.clock_id.map(ClockIdentity);
    ptp.ptp_minor_version = config.ptp_minor_version;
    Some((ptp, optional))
}

impl BridgeConfig {
    /// The PTP service this configuration starts, as
    /// `anyway_stream::ptp_service::PtpService::start_with` is given it, or
    /// `None` when its policy starts none: with a grandmaster priority it
    /// serves by preference at it, otherwise by quality
    /// ([`BridgeConfig::serve_by_quality`]) or follows only.
    pub fn ptp_config(&self) -> Option<PtpConfig> {
        ptp_config(self).map(|(ptp, _)| ptp)
    }
}

/// The PTP service the policy asks for ([`ptp_config`]); one that
/// cannot start is done without when the policy allows.
/// Gives the service, and why it could not start when done without.
fn start_ptp(
    config: &BridgeConfig,
) -> Result<(Option<Arc<PtpService>>, Option<String>), BridgeError> {
    let Some((ptp, optional)) = ptp_config(config) else {
        return Ok((None, None));
    };
    match PtpService::start_with(config.interface, ptp) {
        Ok(ptp) => Ok((Some(Arc::new(ptp)), None)),
        Err(error) if optional => Ok((None, Some(error.to_string()))),
        Err(error) => Err(BridgeError::Ptp(error.to_string())),
    }
}

/// Should the main thread unwind (a panic), stops the real-time thread
/// (which drops the sends, withdrawing them, and releases the card as its
/// engine drops), and records [`Stopped::Failed`] with its event, so that
/// a host polling the state or the events learns of it. The receives are
/// left as the main thread's own state drops after it.
struct Failsafe {
    shared: Arc<Shared>,
    engine: EngineThread,
    published: Arc<Mutex<Published>>,
}

impl Drop for Failsafe {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        stop_engine(&self.shared, &self.engine);
        record_failure(&mut lock(&self.published), BridgeThread::Main);
    }
}

/// The bridge's main thread (on a network of the tests' own there), with
/// the card's owner side, `host`: dropped with it, after the real-time
/// side ([`MainThread::finish`], or [`Failsafe`] on a panic).
struct MainThread<H: CardHost, N: Network = HostNet> {
    main: Main<N>,
    host: H,
    shared: Arc<Shared>,
    returned: Receiver<Returned<N::Send>>,
    requests: Receiver<Request>,
    published: Arc<Mutex<Published>>,
    settle: SettleTimer,
    /// The card going stale was told, and its reattach not yet.
    stale_told: bool,
    /// The reattaches told.
    reattaches: u64,
    /// What the card said last was wrong with it ([`CardHost::trouble`]).
    card_trouble: Option<String>,
    engine: EngineThread,
    /// The sends' packet time, in µs ([`BridgeConfig::packet_time_us`]):
    /// kept when the card moves to another rate.
    packet_time_us: u32,
    /// After a park that did not come, no other is asked before this local
    /// time: the passes are not each held [`PARK_WAIT_NS`].
    park_again_at: i64,
}

impl<H: CardHost, N: Network> MainThread<H, N>
where
    N::Send: Sending + Send + 'static,
{
    /// Passes every 50 ms, the host's requests between them, until told
    /// to stop (or the host is gone, or the real-time thread ended); then
    /// stops the real-time thread, lets go of the old sends, leaves the
    /// streams and releases the card. A panic does the same ([`Failsafe`]:
    /// a local, so it stops the real-time thread before `self`, holding
    /// `host`, drops).
    fn run(mut self) -> Result<(), BridgeError> {
        let _failsafe = Failsafe {
            shared: self.shared.clone(),
            engine: self.engine.clone(),
            published: self.published.clone(),
        };
        let mut next_pass = local_now_ns();
        'run: loop {
            loop {
                let wait = next_pass - local_now_ns();
                if wait <= 0 {
                    break;
                }
                match self
                    .requests
                    .recv_timeout(Duration::from_nanos(wait as u64))
                {
                    Ok(Request::Stop) | Err(RecvTimeoutError::Disconnected) => break 'run,
                    Ok(request) => self.answer(request),
                    Err(RecvTimeoutError::Timeout) => break,
                }
            }
            let now = local_now_ns();
            next_pass += PASS_NS;
            if next_pass < now {
                next_pass = now + PASS_NS;
            }
            if self.pass(now) {
                break;
            }
        }
        self.finish()
    }

    /// One pass: housekeeping, each slot looked after, the state
    /// published. Whether the real-time thread has ended (stopped by
    /// itself, told once).
    fn pass(&mut self, now: i64) -> bool {
        self.read_card();
        self.remake_if_due();
        self.ask_trouble();
        self.ask_news();
        self.main.housekeeping(&self.returned, now);
        for slot in 0..self.main.receives.len() {
            self.main.look_after(slot, now);
        }
        if let Some(rate) = self.main.rerate_asked() {
            self.rerate(rate);
        }
        self.publish(now);
        if let Some(stopped) = self.shared.stopped() {
            let mut published = lock(&self.published);
            if published.state.stopped.is_none() {
                published.state.stopped = Some(stopped);
                published.events.push(Event::Stopped(stopped));
                published.bound_events();
            }
            return true;
        }
        lock_engine(&self.engine)
            .as_ref()
            .is_none_or(|engine| engine.is_finished())
    }

    /// Moves the card to `rate` for a stream under match (no send is
    /// running: [`Main::look_after`] asked only then): stops the real-time
    /// thread and takes its engine back, asks the card for the rate
    /// ([`CardHost::set_rate`], while nothing reads or writes it), and
    /// starts the thread again with the engine at the rate the card then
    /// has. The card settles again from there (one settle's gap: no feed
    /// was on it). A real-time thread that had failed, or that cannot be
    /// started again, stops the bridge ([`Stopped::Failed`]).
    fn rerate(&mut self, rate: u32) {
        if self.shared.stopped().is_some() {
            return;
        }
        // A refusal known before asking (a rate the card does not offer,
        // or one the sends' packet time does not divide): the real-time
        // thread runs on untouched. The Mac's card never gets further.
        let format = CardFormat::new(rate, self.packet_time_us)
            .ok()
            .filter(|_| self.host.offers(rate));
        let Some(format) = format else {
            self.main
                .rerated(Err(MatchRefusal::NotOffered), false, None);
            return;
        };
        // The card's sound server, surveyed again now (a graph shared with
        // other programs): its refusal also leaves the thread running; a
        // survey not done yet is asked again on a later pass, the feed
        // looked after afresh then.
        match self.host.may_move(rate) {
            Poll::Pending => {
                self.main.rerate_later();
                return;
            }
            Poll::Ready(Err(why)) => {
                self.main.rerated(Err(why), false, None);
                return;
            }
            Poll::Ready(Ok(())) => {}
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        let thread = lock_engine(&self.engine).take();
        let engine = thread
            .and_then(RealTime::join_back)
            .and_then(|engine| engine.downcast::<Engine<H::Io, N::Send>>().ok());
        let Some(engine) = engine else {
            self.shared.note_stopped(Stopped::Failed);
            record_failure(&mut lock(&self.published), BridgeThread::RealTime);
            return;
        };
        self.shared.stop.store(false, Ordering::Relaxed);
        // What the old thread handed back, before its queue goes.
        self.main.take_back(self.returned.try_iter());
        self.host.beat();
        let remakes = self.host.remakes();
        // A refusal is the card not running at the rate; any other error
        // is said in its words.
        let moved = match self.host.set_rate(rate) {
            Ok(()) => Ok(format),
            Err(CardError::Refused(_)) => Err(MatchRefusal::NotOffered),
            Err(error) => Err(MatchRefusal::failed(error.to_string())),
        };
        let remade = self.host.remakes() > remakes;
        self.host.beat();
        let engine = match moved {
            Ok(format) => engine.rerated(format),
            Err(_) => *engine,
        };
        let capacity = self.main.capacity;
        let (commands_room, back_room) = queue_sizes(capacity);
        let (to_engine, commands) = sync_channel(commands_room);
        let (back, returned) = sync_channel(back_room);
        let back = HandBack::new(back, capacity);
        let spawned = spawn_real_time(move || run_engine(engine, Vec::new(), commands, back));
        match spawned {
            Ok(thread) => *lock_engine(&self.engine) = Some(Box::new(thread)),
            Err(_) => {
                // The engine, and the card's real-time side with it, went
                // with the closure: the bridge stops.
                self.shared.note_stopped(Stopped::Failed);
                record_failure(&mut lock(&self.published), BridgeThread::RealTime);
                return;
            }
        }
        self.returned = returned;
        self.main.rerated(moved, remade, Some(to_engine));
        lock(&self.published).format = self.main.format;
    }

    /// Makes the card again if its host asks ([`CardHost::remake_due`]),
    /// with the real-time thread parked off the card meanwhile
    /// ([`CardHost::remake`]): stop using the card, make it again, go on.
    /// A thread that does not park within [`PARK_WAIT_NS`] (attaching the
    /// card again, say) is let go, and the host asked again after
    /// [`PARK_AGAIN_NS`]. Nothing is remade once the real-time thread has
    /// stopped by itself: the host program, told
    /// [`Event::Stopped`], drops the bridge and its
    /// host.
    fn remake_if_due(&mut self) {
        if self.shared.stopped().is_some()
            || local_now_ns() < self.park_again_at
            || !self.host.remake_due()
        {
            return;
        }
        let running = lock_engine(&self.engine)
            .as_ref()
            .is_some_and(|engine| !engine.is_finished());
        if !running {
            return;
        }
        self.shared.park.store(true, Ordering::SeqCst);
        let give_up = local_now_ns() + PARK_WAIT_NS;
        let parked = loop {
            if self.shared.parked.load(Ordering::SeqCst) {
                break true;
            }
            if local_now_ns() >= give_up || self.shared.stopped().is_some() {
                break false;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if parked {
            // An error is the host's to show (`trouble`).
            let _ = self.host.remake();
            self.host.beat();
        } else {
            self.park_again_at = local_now_ns() + PARK_AGAIN_NS;
        }
        self.shared.park.store(false, Ordering::SeqCst);
        // Gone on before the next park is asked, so that a stale "parked"
        // is never taken for a new one.
        let give_up = local_now_ns() + PARK_WAIT_NS;
        while self.shared.parked.load(Ordering::SeqCst) && local_now_ns() < give_up {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Asks the card what its sound server did ([`CardHost::news`]), a
    /// few pieces a pass at most, each told; and how many times it was
    /// made again.
    fn ask_news(&mut self) {
        for _ in 0..NEWS_A_PASS {
            let Some(news) = self.host.news() else {
                break;
            };
            self.main.card_news(news);
        }
        self.main.remakes = self.host.remakes();
    }

    /// Asks the card what is wrong with it: shown until it says nothing is,
    /// and told when it is not what was shown already (so a card's words
    /// with a count or a time in them are told every pass they change:
    /// [`CardHost::trouble`] asks for stable words).
    fn ask_trouble(&mut self) {
        let trouble = self.host.trouble().map(|trouble| trouble.to_string());
        if trouble != self.card_trouble {
            if let Some(words) = &trouble {
                self.main.to_tell.push(Told::CardTrouble(words.clone()));
            }
            self.card_trouble = trouble;
        }
    }

    /// Asks the card for `to` (inputs, outputs), if given, and waits (up
    /// to 5 s, passes going on) until the real-time thread has attached it
    /// again with at least those.
    fn grow(&mut self, to: Option<(u32, u32)>) -> Result<(), BridgeError> {
        let Some((inputs, outputs)) = to else {
            return Ok(());
        };
        self.host
            .set_channels(inputs as usize, outputs as usize)
            .map_err(|error| error.into_bridge(Some(((inputs, outputs), true))))?;
        let give_up = local_now_ns() + self.shared.resize_wait_ns.load(Ordering::Relaxed);
        loop {
            let (now_in, now_out) = self.shared.channels();
            if now_in >= inputs as usize && now_out >= outputs as usize {
                self.main.card_channels = (now_in, now_out);
                return Ok(());
            }
            let now = local_now_ns();
            if now >= give_up {
                return Err(BridgeError::ResizeTimedOut {
                    asked: (inputs, outputs),
                    grow: true,
                });
            }
            std::thread::sleep(Duration::from_millis(10));
            if self.pass(local_now_ns()) {
                return Err(gone(&self.published));
            }
        }
    }

    /// A host's resize of the card to `asked` (inputs, outputs), judged
    /// against what the feeds and sends need now and waited for (up to
    /// 5 s, passes going on) until the real-time thread has attached it
    /// again with exactly those.
    fn set_channels(&mut self, asked: (u32, u32)) -> Result<(), BridgeError> {
        self.not_stopped()?;
        within_most(asked, self.host.most_channels())?;
        let want = (asked.0 as usize, asked.1 as usize);
        if self.shared.channels() == want {
            return Ok(());
        }
        holds_needs(asked, self.main.needs())?;
        self.host
            .set_channels(want.0, want.1)
            .map_err(|error| error.into_bridge(Some((asked, false))))?;
        let give_up = local_now_ns() + self.shared.resize_wait_ns.load(Ordering::Relaxed);
        loop {
            if self.shared.channels() == want {
                self.main.card_channels = want;
                return Ok(());
            }
            if local_now_ns() >= give_up {
                return Err(BridgeError::ResizeTimedOut { asked, grow: false });
            }
            std::thread::sleep(Duration::from_millis(10));
            if self.pass(local_now_ns()) {
                return Err(gone(&self.published));
            }
        }
    }

    /// Stopped by the real-time thread (the card taken or resized), not
    /// yet seen by a pass: [`BridgeError::Stopped`], and the card is not
    /// asked.
    fn not_stopped(&self) -> Result<(), BridgeError> {
        match self.shared.stopped() {
            Some(why) => Err(BridgeError::Stopped {
                why: Some(why),
                failed: lock(&self.published).failed,
            }),
            None => Ok(()),
        }
    }

    /// A host's rename of the card's channels ([`Bridge::set_names`]). A
    /// card it makes stale is attached again by the real-time thread, as
    /// after any change, and the passes tell it once.
    fn set_names(
        &mut self,
        inputs: &[(u32, String)],
        outputs: &[(u32, String)],
    ) -> Result<(), BridgeError> {
        self.not_stopped()?;
        names_within(inputs, outputs, self.host.most_channels())?;
        Ok(self.host.set_names(inputs, outputs)?)
    }

    /// A host's feed, the card grown for it first if it must.
    fn add_feed(&mut self, spec: FeedSpec) -> Result<FeedId, BridgeError> {
        self.main.room_for_feed()?;
        self.main.inputs_free(&spec.name, &spec.map)?;
        let most = self.host.most_channels();
        let to = grow_for_feed(self.shared.channels(), &spec.map, most)?;
        self.grow(to)?;
        let result = self.main.add_feed(spec);
        self.shared.set_needs(self.main.needs());
        result
    }

    /// A host's send, the card grown for it first if it must.
    fn add_send(&mut self, spec: SendSpec) -> Result<SendId, BridgeError> {
        self.main.room_for_send()?;
        // Refused as given before the card is grown for it.
        self.main.send_acceptable(&spec)?;
        let most = self.host.most_channels();
        let to = grow_for_send(self.shared.channels(), &spec.name, &spec.outputs, most)?;
        self.grow(to)?;
        let result = self.main.add_send(spec);
        self.shared.set_needs(self.main.needs());
        result
    }

    /// Carries out a host's request, publishes what it changed, then
    /// answers: the state the host reads next holds the change.
    fn answer(&mut self, request: Request) {
        self.read_card();
        match request {
            Request::AddFeed(spec, answer) => {
                let result = self.add_feed(spec);
                self.reply(answer, result);
            }
            Request::DescribeFeed(id, (description, sources), answer) => {
                let result = self.main.describe_feed(id, description, sources);
                self.reply(answer, result);
            }
            Request::RememberDescription(id, (description, sources), answer) => {
                let result = self.main.remember_description(id, description, sources);
                self.reply(answer, result);
            }
            Request::RemoveFeed(id, answer) => {
                let result = self.main.remove_feed(id);
                self.shared.set_needs(self.main.needs());
                self.reply(answer, result);
            }
            Request::AddSend(spec, answer) => {
                let result = self.add_send(spec);
                self.reply(answer, result);
            }
            Request::RemoveSend(id, answer) => {
                let result = self.main.remove_send(id);
                self.shared.set_needs(self.main.needs());
                self.reply(answer, result);
            }
            Request::SetChannels(asked, answer) => {
                let result = self.set_channels(asked);
                self.reply(answer, result);
            }
            Request::SetNames(inputs, outputs, answer) => {
                let result = self.set_names(&inputs, &outputs);
                self.reply(answer, result);
            }
            Request::Stop => {}
        }
    }

    /// What the main thread takes from the card as the real-time thread
    /// last saw it: its channels.
    fn read_card(&mut self) {
        self.main.card_channels = self.shared.channels();
    }

    fn reply<T>(&mut self, answer: Sender<Result<T, BridgeError>>, result: Result<T, BridgeError>) {
        self.publish(local_now_ns());
        // A host that stopped waiting for the answer is not told it.
        let _ = answer.send(result);
    }

    /// Publishes the state and the events. Peaks and the least lead are
    /// kept (the loudest, the least) until the host takes them.
    fn publish(&mut self, now: i64) {
        let main = &mut self.main;
        let shared = &*self.shared;
        let told = main.take_told();
        let line_state = shared.line_state.load(Ordering::Relaxed);
        let settling_for = self.settle.settling_for(line_state == 1, main.clock, now);
        let ptp = main.net.ptp_follow();
        let jitter_ns = ptp.as_ref().map(|(_, jitter_ns)| *jitter_ns);
        let why = settle_why(
            shared.card_idle.load(Ordering::Relaxed),
            main.clock,
            jitter_ns,
        );
        let owner = main
            .clock_owner
            .and_then(|slot| main.receives.get(slot))
            .and_then(|receive| receive.id);
        let ptp = ptp.filter(|_| !main.ptp_lost);
        let clock = clock_state(line_state, main.clock, settling_for, why, ptp, owner);
        let lead = shared.lead_min.swap(i64::MAX, Ordering::Relaxed);
        let mut feeds = Vec::new();
        for (slot, receive) in main.receives.iter().enumerate() {
            let peak = shared.receive_peaks.get(slot).map_or(0.0, take_peak);
            let Some(id) = receive.id else {
                continue;
            };
            let state = match &receive.running {
                Some(running) if running.fed && !running.held => {
                    let stats = running.session.stats();
                    FeedState::Receiving {
                        packets: stats.packets,
                        lost: stats.lost,
                        // Too old to store, and stored after the card had
                        // taken their frames (as silence).
                        late: stats.too_late + running.session.late_kept(),
                        peak,
                        interface_away: running.interface_away,
                    }
                }
                _ => FeedState::Silent(receive.silence.clone()),
            };
            feeds.push((id, state));
        }
        let mut sends = Vec::new();
        let mut descriptions = Vec::new();
        for (slot, host) in main.sends.iter().enumerate() {
            let counters = shared.sends.get(slot);
            let peak = counters.map_or(0.0, |counters| take_peak(&counters.peak));
            let Some(host) = host else {
                continue;
            };
            let open = host.description.is_some();
            // In the crate's own tests only: a host's debug build must not
            // stop the bridge over a label.
            #[cfg(test)]
            assert_eq!(open, host.waiting.is_none(), "{:?}", host.waiting);
            let count = |read: fn(&crate::rt::SendCounters) -> u64| match counters {
                Some(counters) if open => read(counters),
                _ => 0,
            };
            sends.push((
                host.id,
                SendState {
                    packets: count(|c| c.sent.load(Ordering::Relaxed)),
                    peak,
                    without_audio: count(|c| c.silent.load(Ordering::Relaxed)),
                    open,
                    waiting: host.waiting.clone(),
                    interface_away: open
                        && counters.is_some_and(|c| c.away.load(Ordering::Relaxed)),
                    away_packets: count(|c| c.away_packets.load(Ordering::Relaxed)),
                },
            ));
            if let Some(description) = &host.description {
                descriptions.push((host.id, description.clone()));
            }
        }
        let waiting_for_card = shared.waiting_for_card.load(Ordering::Relaxed);
        let reattaches = shared.reattaches.load(Ordering::Relaxed);

        let mut published = lock(&self.published);
        let published = &mut *published;
        published.events.extend(told.into_iter().map(Event::Told));
        if reattaches != self.reattaches {
            if !self.stale_told {
                published.events.push(Event::CardStale);
            }
            published.events.push(Event::Reattached);
            self.reattaches = reattaches;
            self.stale_told = false;
        }
        if waiting_for_card && !self.stale_told {
            published.events.push(Event::CardStale);
            self.stale_told = true;
        }
        let before = &published.state;
        for (id, feed) in &mut feeds {
            if let FeedState::Receiving { peak, .. } = feed {
                let kept = before.feeds.iter().find(|(other, _)| other == id);
                if let Some((_, FeedState::Receiving { peak: kept, .. })) = kept {
                    *peak = peak.max(*kept);
                }
            }
        }
        for (id, send) in &mut sends {
            if let Some((_, kept)) = before.sends.iter().find(|(other, _)| other == id) {
                send.peak = send.peak.max(kept.peak);
            }
        }
        let lead_frames = match (before.lead_frames, (lead != i64::MAX).then_some(lead)) {
            (Some(kept), Some(lead)) => Some(kept.min(lead)),
            (kept, lead) => kept.or(lead),
        };
        let guarded = shared.card_guard.read();
        published.state = BridgeState {
            clock,
            resyncs: shared.resyncs.load(Ordering::Relaxed),
            input_missing: shared.input_missing.load(Ordering::Relaxed),
            card_driven: shared.card_driven.load(Ordering::Relaxed),
            card_unfinished: shared.card_unfinished.load(Ordering::Relaxed),
            card_trouble: self.card_trouble.clone(),
            lead_frames,
            feeds,
            sends,
            waiting_for_card,
            feeds_too_wide: shared.too_wide.load(Ordering::Relaxed),
            inputs_clamped: guarded.clamped,
            inputs_non_finite: guarded.non_finite,
            realtime_refused: shared.realtime_refused.load(Ordering::Relaxed),
            match_refusals: main.match_refusals,
            rerates: main.rerates,
            remakes: main.remakes,
            not_driving: main.not_driving,
            stopped: published.state.stopped,
            ptp_error: published.state.ptp_error.clone(),
            events_dropped: published.state.events_dropped,
        };
        published.sends = descriptions;
        published.bound_events();
    }

    fn finish(mut self) -> Result<(), BridgeError> {
        // Stop the real-time thread (it drops the sends, withdrawing their
        // announcements, and the card's real-time side drops with its
        // engine), then leave the streams; the owner side, `host`, drops
        // last, with `self`.
        let failed = stop_engine(&self.shared, &self.engine);
        // A send that has sent a packet has announced itself; its count is
        // set to 0 when it takes over.
        let shared = &self.shared;
        self.main.let_go_superseded(|slot| {
            shared
                .sends
                .get(slot)
                .is_some_and(|counters| counters.sent.load(Ordering::Relaxed) > 0)
        });
        self.main.receives.clear();
        while self.returned.try_recv().is_ok() {}
        if failed {
            record_failure(&mut lock(&self.published), BridgeThread::RealTime);
            return Err(BridgeError::Stopped {
                why: Some(Stopped::Failed),
                failed: Some(BridgeThread::RealTime),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_sync_failure_is_only_said_unless_a_retime_is_asked_for() {
        let mut config = BridgeConfig::new(
            Ipv4Addr::LOCALHOST,
            ClockPolicy::ptp(None),
            Capacity::default(),
        );
        assert!(!config.retime_on_sync_failure);
        assert_eq!(on_sync_failure(&config), OnSyncFailure::Report);
        config.retime_on_sync_failure = true;
        assert_eq!(on_sync_failure(&config), OnSyncFailure::Retime);
    }

    use crate::fake::{stream, FakeCardHandle, FakeHost, FakeIo, FakeNet, FakeSend};
    use crate::host::{CardError, OwnError};
    use crate::line::{CardHealth, Reattached};
    use crate::rt::{Capacity, ToEngine};
    use crate::rules::{MatchRefusal, RateMismatch};
    use crate::state::{ClockState, Waiting};

    /// A fake card of `channels`, at most `most` a side, and the handle on
    /// it. (Its size is set as another program would set it: no resize is
    /// recorded.)
    fn fake_card(channels: (usize, usize), most: usize) -> (FakeHost, FakeCardHandle) {
        let (host, card) = FakeHost::new();
        card.set_most_channels(most);
        card.resize_from_outside(channels.0, channels.1);
        (host, card)
    }

    /// The card the next `Bridge::own` on this thread owns, or why not.
    fn owning(refusal: Option<OwnError>) -> (Result<Owned<FakeHost>, BridgeError>, FakeCardHandle) {
        let card = FakeHost::prepare();
        if let Some(refusal) = refusal {
            card.refuse_own(refusal);
        }
        (Bridge::<FakeHost>::own(), card)
    }

    /// A bridge whose main thread runs on a network in memory for its
    /// card, which `set_up` may set to fail, with no real-time thread
    /// (none is started: `shared.stop` shows it was told to stop), on a
    /// card of 16 in and 16 out. Its main thread ends after its first pass,
    /// as it does once the real-time thread has ended.
    fn bridge_on(set_up: impl FnOnce(&FakeNet)) -> (Bridge<FakeHost>, FakeCardHandle) {
        let (host, card) = fake_card((16, 16), 256);
        let net = FakeNet::new(&card);
        set_up(&net);
        (bridge_with(net, host, false), card)
    }

    /// A bridge whose main thread runs as [`bridge_on`]'s until stopped,
    /// with a stand-in for the real-time thread that runs until told to
    /// stop. It has no engine to hand back, so it ends by unwinding,
    /// quietly (no panic message): the bridge takes that for a real-time
    /// thread that failed, so a test does not look at what `stop` returns.
    fn running_bridge_on(set_up: impl FnOnce(&FakeNet)) -> (Bridge<FakeHost>, FakeCardHandle) {
        let (host, card) = fake_card((16, 16), 256);
        let net = FakeNet::new(&card);
        set_up(&net);
        (bridge_with(net, host, true), card)
    }

    /// Nothing set to fail.
    fn quiet(_: &FakeNet) {}

    /// A running bridge on `host` (with its handle `card`), as
    /// [`running_bridge_on`] makes one.
    fn running_bridge_with(host: FakeHost, card: &FakeCardHandle) -> Bridge<FakeHost> {
        bridge_with(FakeNet::new(card), host, true)
    }

    fn bridge_with(net: FakeNet, host: FakeHost, live: bool) -> Bridge<FakeHost> {
        let (thread, requests) = main_thread_on(net, host);
        let shared = thread.shared.clone();
        let published = thread.published.clone();
        let stand_in = live.then(|| {
            let shared = shared.clone();
            let stand_in = std::thread::spawn(move || {
                while !shared.stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                std::panic::resume_unwind(Box::new(()))
            });
            Box::new(stand_in) as Box<dyn RealTime>
        });
        let engine = thread.engine.clone();
        *lock_engine(&engine) = stand_in;
        let main = std::thread::spawn(move || thread.run());
        Bridge {
            requests,
            published,
            shared,
            engine,
            main: Some(main),
            ptp: None,
            started_on: CardClock::Mac,
            card: PhantomData,
        }
    }

    /// A main thread on `net` and `host`, not started, with no real-time
    /// thread, the card's channels as `host` has them and room for 2 feeds
    /// and 2 sends; and the way to ask it.
    fn main_thread_on(
        net: FakeNet,
        host: FakeHost,
    ) -> (MainThread<FakeHost, FakeNet>, Sender<Request>) {
        let capacity = Capacity { feeds: 2, sends: 2 };
        let shared = Arc::new(Shared::new(capacity));
        shared.set_channels(host.channels());
        let (to_engine, _commands) = sync_channel::<ToEngine<FakeSend>>(8);
        let (_back, returned) = sync_channel(8);
        let mut main = Main::new(
            net,
            100,
            ReceiveOptions::default(),
            CardClock::Mac,
            Vec::new(),
            to_engine,
        );
        main.capacity = capacity;
        let (requests, from_host) = mpsc::channel();
        let thread = MainThread {
            main,
            host,
            shared,
            returned,
            requests: from_host,
            published: Arc::new(Mutex::new(Published::default())),
            settle: SettleTimer::default(),
            stale_told: false,
            reattaches: 0,
            card_trouble: None,
            engine: Arc::new(Mutex::new(None)),
            packet_time_us: 1000,
            park_again_at: 0,
        };
        (thread, requests)
    }

    #[test]
    fn a_resize_asked_once_the_card_stopped_the_bridge_is_refused_without_the_card() {
        let (host, card) = fake_card((16, 16), 256);
        let (mut thread, _requests) = main_thread_on(FakeNet::new(&card), host);
        thread
            .shared
            .note_stopped(Stopped::Busy { pid: Some(4242) });
        let stopped = Err(BridgeError::Stopped {
            why: Some(Stopped::Busy { pid: Some(4242) }),
            failed: None,
        });
        assert_eq!(thread.set_channels((8, 8)), stopped);
        assert_eq!(thread.set_names(&[(1, "L".into())], &[]), stopped);
        assert_eq!(card.resizes_asked(), []);
        assert_eq!((card.input_names(), card.output_names()), (vec![], vec![]));
    }

    #[test]
    fn a_host_whose_request_goes_unanswered_is_told_the_bridge_stopped_within_the_limit() {
        // A main thread that neither answers nor ends nor reports a failure.
        let stuck = Arc::new(AtomicBool::new(true));
        let main = {
            let stuck = stuck.clone();
            std::thread::spawn(move || {
                while stuck.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
        };
        let (requests, from_host) = mpsc::channel::<Request>();
        drop(from_host);
        // A short wait: this test wants the time-out.
        let shared = Arc::new(Shared::new(Capacity::default()));
        shared.ask_wait_ns.store(200_000_000, Ordering::Relaxed);
        let bridge = Bridge::<FakeHost> {
            requests,
            published: Arc::new(Mutex::new(Published::default())),
            shared,
            engine: Arc::new(Mutex::new(None)),
            main: Some(main),
            ptp: None,
            started_on: CardClock::Mac,
            card: PhantomData,
        };
        let (done, answered) = mpsc::channel();
        std::thread::spawn(move || {
            let answer = bridge.remove_send(SendId(0));
            let _ = done.send((answer, bridge));
        });
        let answer = answered.recv_timeout(Duration::from_secs(10));
        stuck.store(false, Ordering::Relaxed);
        let (answer, bridge) = answer.expect("the host still waits past the limit");
        assert_eq!(
            answer,
            Err(BridgeError::Stopped {
                why: None,
                failed: None,
            })
        );
        drop(bridge);
    }

    #[test]
    fn a_main_thread_that_panics_stops_the_bridge_tells_the_host_and_refuses_what_follows() {
        let (bridge, _card) = bridge_on(FakeNet::fail_passes);
        wait_until("the bridge stopped", || bridge.state().stopped.is_some());
        assert_eq!(bridge.state().stopped, Some(Stopped::Failed));
        assert_eq!(bridge.events(), [Event::Stopped(Stopped::Failed)]);
        // The real-time thread was told to stop.
        assert!(bridge.shared.stop.load(Ordering::Relaxed));
        let stopped = BridgeError::Stopped {
            why: Some(Stopped::Failed),
            failed: Some(BridgeThread::Main),
        };
        let mut feed = FeedSpec::new("A", vec![Some(0), Some(1)]);
        feed.description = Some(stream("A"));
        assert_eq!(bridge.add_feed(feed), Err(stopped.clone()));
        assert_eq!(bridge.remove_send(SendId(0)), Err(stopped));
        assert_eq!(
            bridge.stop(),
            Err(BridgeError::Stopped {
                why: Some(Stopped::Failed),
                failed: Some(BridgeThread::Main),
            })
        );
    }

    #[test]
    fn calls_on_a_bridge_whose_main_thread_has_ended_say_it_stopped_and_why() {
        // A self-stop: the state says why, and later calls carry it.
        let (bridge, _card) = bridge_on(quiet);
        lock(&bridge.published).state.stopped = Some(Stopped::Busy { pid: Some(4242) });
        // With no real-time thread the main thread ends after its first
        // pass, as it does once the real-time thread has stopped by itself.
        wait_until("the main thread ended", || {
            bridge.requests.send(Request::Stop).is_err()
        });
        assert_eq!(
            bridge.remove_feed(FeedId(0)),
            Err(BridgeError::Stopped {
                why: Some(Stopped::Busy { pid: Some(4242) }),
                failed: None,
            })
        );
        assert_eq!(bridge.stop(), Ok(()));
    }
    #[test]
    fn a_stopped_bridge_neither_resizes_nor_renames_the_card() {
        // After a self-stop another program may own the card: the host's
        // calls that would ask the card are refused before any is asked.
        let (bridge, card) = bridge_on(quiet);
        lock(&bridge.published).state.stopped = Some(Stopped::Busy { pid: Some(4242) });
        let stopped = Err(BridgeError::Stopped {
            why: Some(Stopped::Busy { pid: Some(4242) }),
            failed: None,
        });
        assert_eq!(bridge.set_channels(8, 8), stopped);
        assert_eq!(bridge.set_channels(16, 16), stopped);
        let names = [(1, "L".to_string())];
        assert_eq!(bridge.set_names(&names, &names), stopped);
        assert_eq!(card.resizes_asked(), []);
        assert_eq!((card.input_names(), card.output_names()), (vec![], vec![]));
        // The same once a thread has failed.
        let (bridge, card) = bridge_on(FakeNet::fail_passes);
        wait_until("the bridge stopped", || bridge.state().stopped.is_some());
        let failed = Err(BridgeError::Stopped {
            why: Some(Stopped::Failed),
            failed: Some(BridgeThread::Main),
        });
        assert_eq!(bridge.set_channels(8, 8), failed);
        assert_eq!(bridge.set_names(&names, &names), failed);
        assert_eq!(card.resizes_asked(), []);
        assert_eq!((card.input_names(), card.output_names()), (vec![], vec![]));
    }

    #[test]
    fn a_resize_is_checked_against_what_the_main_thread_has_added() {
        // The resize is judged where the adds are made, one after another:
        // the needs a host thread could read (published after each add)
        // are not what it is judged by. Here they are stale, as they were
        // while another host thread's add was growing the card.
        let (bridge, card) = running_bridge_on(quiet);
        bridge.add_send(SendSpec::new("S", vec![14, 15])).unwrap();
        bridge.shared.set_needs((0, 0));
        assert_eq!(
            bridge.set_channels(8, 8),
            Err(BridgeError::TooSmall {
                asked: (8, 8),
                needs: (0, 16)
            })
        );
        // A card already the size asked is left alone.
        assert_eq!(bridge.set_channels(16, 16), Ok(()));
        assert_eq!(bridge.state().stopped, None);
        assert_eq!(card.resizes_asked(), []);
    }

    #[test]
    fn a_send_refused_as_given_is_refused_before_the_card_grows() {
        // Outputs 21-22 would grow the card of 16: a grow here would ask
        // the card.
        let (bridge, card) = running_bridge_on(quiet);
        let mut spec = SendSpec::new("S", vec![20, 21]);
        spec.session_id = Some(0);
        assert_eq!(
            bridge.add_send(spec),
            Err(BridgeError::Spec(
                "send \"S\" has session id 0: it must be 1 to 4294967295".into()
            ))
        );
        let first = bridge.add_send(SendSpec::new("T", vec![0, 1])).unwrap();
        let mut same = SendSpec::new("T", vec![20, 21]);
        same.port = 5006;
        assert!(matches!(bridge.add_send(same), Err(BridgeError::Spec(_))));
        assert_eq!(bridge.state().stopped, None);
        bridge.remove_send(first).unwrap();
        assert_eq!(card.resizes_asked(), []);
    }

    #[test]
    fn a_host_waiting_on_a_request_when_the_main_thread_panics_is_told_it_failed() {
        let (bridge, _card) = running_bridge_on(FakeNet::fail_descriptions);
        let failed = BridgeError::Stopped {
            why: Some(Stopped::Failed),
            failed: Some(BridgeThread::Main),
        };
        let feed = FeedSpec::new("A", vec![Some(0), Some(1)]);
        assert_eq!(bridge.add_feed(feed), Err(failed.clone()));
        assert_eq!(bridge.remove_feed(FeedId(0)), Err(failed.clone()));
        assert_eq!(bridge.stop(), Err(failed));
    }

    #[test]
    fn a_card_that_cannot_be_owned_says_why_in_the_bridges_words() {
        // None prepared on this thread: no such card.
        assert_eq!(
            Bridge::<FakeHost>::own().err(),
            Some(BridgeError::NotInstalled)
        );
        let refused = |why| owning(Some(why)).0.err();
        assert_eq!(refused(OwnError::Missing), Some(BridgeError::NotInstalled));
        assert_eq!(
            refused(OwnError::Owned { pid: None }),
            Some(BridgeError::Owned { pid: None })
        );
        assert_eq!(
            refused(OwnError::Owned { pid: Some(4242) }),
            Some(BridgeError::Owned { pid: Some(4242) })
        );
        assert_eq!(
            refused(OwnError::Other("no sound server".into())),
            Some(BridgeError::Card("no sound server".into()))
        );
        // A refused card is still there to take, until another is prepared.
        let (refused, card) = owning(Some(OwnError::Missing));
        assert!(refused.is_err());
        assert!(Bridge::<FakeHost>::own().is_err());
        assert_eq!(card.dropped(), (false, false));
        let (owned, card) = owning(None);
        assert_eq!(owned.unwrap().channels(), (2, 2));
        assert_eq!(card.resizes_asked(), []);
        // Taken once.
        assert_eq!(
            Bridge::<FakeHost>::own().err(),
            Some(BridgeError::NotInstalled)
        );
    }

    #[test]
    fn a_size_past_the_cards_most_is_refused_before_the_card_is_asked() {
        let (host, card) = fake_card((4, 4), 8);
        let mut owned = Owned::new(host);
        let too_many = |asked| Err(BridgeError::TooManyChannels { asked, most: 8 });
        assert_eq!(owned.set_channels(9, 2), too_many(9));
        assert_eq!(owned.set_channels(2, 300), too_many(300));
        assert_eq!(card.resizes_asked(), []);
        assert_eq!(owned.set_channels(8, 8), Ok(()));
        assert_eq!(card.resizes_asked(), [(8, 8)]);

        // Once started, the main thread refuses it the same way.
        let (host, card) = fake_card((4, 4), 8);
        let bridge = running_bridge_with(host, &card);
        assert_eq!(bridge.set_channels(16, 2), too_many(16));
        assert_eq!(bridge.set_channels(2, 9), too_many(9));
        assert_eq!(card.resizes_asked(), []);
        assert_eq!(bridge.state().stopped, None);
    }

    #[test]
    fn names_reach_the_card_as_given_and_leave_the_others() {
        let (host, card) = fake_card((4, 4), 8);
        let named = |inputs: &[(u32, &str)], outputs: &[(u32, &str)]| {
            let side = |named: &[(u32, &str)]| {
                named
                    .iter()
                    .map(|&(channel, name)| (channel, name.to_string()))
                    .collect::<Vec<_>>()
            };
            (side(inputs), side(outputs))
        };
        let mut owned = Owned::new(host);
        assert_eq!(
            owned.set_names(&[(1, "L".into())], &[(2, "B".into())]),
            Ok(())
        );
        // Naming input 3 later leaves input 1 named.
        assert_eq!(owned.set_names(&[(3, "R".into())], &[]), Ok(()));
        assert_eq!(
            (card.input_names(), card.output_names()),
            named(&[(1, "L"), (3, "R")], &[(2, "B")])
        );
        // An empty name clears that one alone.
        assert_eq!(owned.set_names(&[], &[(2, String::new())]), Ok(()));
        assert_eq!(
            (card.input_names(), card.output_names()),
            named(&[(1, "L"), (3, "R")], &[])
        );
        // A channel the card cannot have is refused before it is asked.
        let past = Err(BridgeError::Map(
            "a name for input 9: channels run from 1 to 8".into(),
        ));
        assert_eq!(owned.set_names(&[(9, "X".into())], &[]), past);
        let none = Err(BridgeError::Map(
            "a name for output 0: channels run from 1 to 8".into(),
        ));
        assert_eq!(owned.set_names(&[], &[(0, "X".into())]), none);
        assert_eq!(
            (card.input_names(), card.output_names()),
            named(&[(1, "L"), (3, "R")], &[])
        );
        assert_eq!(owned.clear_names(), Ok(()));
        assert_eq!((card.input_names(), card.output_names()), named(&[], &[]));

        // Once started, the main thread names them, the same way.
        let (host, card) = fake_card((4, 4), 8);
        let bridge = running_bridge_with(host, &card);
        assert_eq!(bridge.set_names(&[(1, "L".into())], &[]), Ok(()));
        assert_eq!(bridge.set_names(&[(3, "R".into())], &[]), Ok(()));
        assert_eq!(bridge.set_names(&[(9, "X".into())], &[]), past);
        assert_eq!(
            (card.input_names(), card.output_names()),
            named(&[(1, "L"), (3, "R")], &[])
        );
        assert_eq!(bridge.state().stopped, None);
    }

    #[test]
    fn a_host_may_bring_a_card_it_made_itself() {
        let (host, card) = fake_card((6, 2), 8);
        let mut owned = Owned::new(host);
        assert_eq!(owned.channels(), (6, 2));
        assert_eq!(owned.set_channels(8, 2), Ok(()));
        assert_eq!(card.resizes_asked(), [(8, 2)]);
    }

    #[test]
    fn a_card_call_refused_is_told_as_the_bridge_told_it_before() {
        let refusing = |answer: CardError| {
            let (host, card) = fake_card((4, 4), 8);
            card.refuse_resizes(Some(answer));
            (host, card)
        };
        // Before start.
        let resize = |answer| Owned::new(refusing(answer).0).set_channels(8, 6);
        assert_eq!(
            resize(CardError::timed_out()),
            Err(BridgeError::ResizeTimedOut {
                asked: (8, 6),
                grow: false
            })
        );
        assert_eq!(
            resize(CardError::owned(Some(4242))),
            Err(BridgeError::Owned { pid: Some(4242) })
        );
        assert_eq!(
            resize(CardError::owned(None)),
            Err(BridgeError::Owned { pid: None })
        );
        assert_eq!(
            resize(CardError::refused("no such size")),
            Err(BridgeError::Card("no such size".into()))
        );
        assert_eq!(
            resize(CardError::other("the server went away")),
            Err(BridgeError::Card("the server went away".into()))
        );
        // Once started: a host's resize, and a grow for a send.
        let (host, card) = refusing(CardError::timed_out());
        let bridge = running_bridge_with(host, &card);
        assert_eq!(
            bridge.set_channels(8, 6),
            Err(BridgeError::ResizeTimedOut {
                asked: (8, 6),
                grow: false
            })
        );
        assert_eq!(
            bridge.add_send(SendSpec::new("S", vec![6, 7])),
            Err(BridgeError::ResizeTimedOut {
                asked: (4, 8),
                grow: true
            })
        );
        let (host, card) = refusing(CardError::owned(Some(7)));
        let bridge = running_bridge_with(host, &card);
        assert_eq!(
            bridge.set_channels(8, 6),
            Err(BridgeError::Owned { pid: Some(7) })
        );
        assert_eq!(bridge.state().stopped, None);
    }

    // ------------------------------------------- lifecycle, on the real threads

    /// Waits until `done`, for up to 10 s: a bound that a bridge working
    /// as it should never comes near (each wait here is for a few passes).
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let give_up = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < give_up, "waited 10 s for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// `owned` started in memory, on `net` ([`Owned::start_in_memory`]):
    /// the bridge's own main and real-time threads, the fake card's
    /// real-time side driven by the engine, on the system's own clock (no
    /// PTP service; sends are opened at once), with room for 2 feeds and 2
    /// sends, and the resizes waited for as long as a real bridge waits.
    fn started(owned: Owned<FakeHost>, net: FakeNet) -> Bridge<FakeHost> {
        let interface = Ipv4Addr::new(192, 0, 2, 1);
        let config = BridgeConfig::new(interface, ClockPolicy::Mac, Capacity::new(2, 2).unwrap());
        owned.start_in_memory(config, net).unwrap()
    }

    #[test]
    fn the_card_serves_by_quality_unless_told_to_follow_or_given_a_priority() {
        use anyway_stream::ptp_service::Serve;
        let interface = Ipv4Addr::new(192, 0, 2, 1);
        let capacity = Capacity::new(2, 2).unwrap();
        // By default the card's clock serves whenever it is the best on
        // the network (250/128, its true quality), under each PTP policy.
        for policy in [
            ClockPolicy::ptp(None),
            ClockPolicy::ptp_or_stream(None),
            ClockPolicy::ptp_or_mac(None),
        ] {
            let mut config = BridgeConfig::new(interface, policy, capacity);
            assert!(config.serve_by_quality);
            config.domain = 5;
            config.clock_id = Some([3; 8]);
            let (ptp, _) = ptp_config(&config).expect("PTP is started");
            assert_eq!(ptp.serve, Serve::ByQuality, "{policy:?}");
            assert_eq!(ptp.domain, 5);
            assert_eq!(ptp.identity, Some(ClockIdentity([3; 8])));
            // PTP 2.1 by default; 2.0 when asked.
            assert_eq!(config.ptp_minor_version, 1);
            assert_eq!(ptp.ptp_minor_version, 1);
            config.ptp_minor_version = 0;
            assert_eq!(ptp_config(&config).unwrap().0.ptp_minor_version, 0);
            config.ptp_minor_version = 1;
            // Told only to follow (`--no-serve`).
            config.serve_by_quality = false;
            let (ptp, _) = ptp_config(&config).unwrap();
            assert_eq!(ptp.serve, Serve::Never, "{policy:?}");
        }
        // A grandmaster priority asks to serve by preference at it,
        // whatever `serve_by_quality` says.
        for serve_by_quality in [true, false] {
            let mut config = BridgeConfig::new(interface, ClockPolicy::ptp(Some(100)), capacity);
            config.serve_by_quality = serve_by_quality;
            let (ptp, optional) = ptp_config(&config).unwrap();
            assert_eq!(ptp.serve, Serve::Prefer { priority1: 100 });
            assert!(!optional);
        }
        // Optional where the policy can do without PTP.
        let config = BridgeConfig::new(interface, ClockPolicy::ptp_or_mac(None), capacity);
        assert!(ptp_config(&config).unwrap().1);
        // No PTP at all.
        for policy in [ClockPolicy::Mac, ClockPolicy::StreamClock] {
            let config = BridgeConfig::new(interface, policy, capacity);
            assert!(ptp_config(&config).is_none());
        }
    }

    #[test]
    fn a_start_with_a_configuration_out_of_range_is_refused_before_the_card_is_used() {
        let config = |set: &dyn Fn(&mut BridgeConfig)| {
            let interface = Ipv4Addr::new(192, 0, 2, 1);
            let mut config =
                BridgeConfig::new(interface, ClockPolicy::Mac, Capacity::new(2, 2).unwrap());
            set(&mut config);
            config
        };
        let refusals = [
            (
                config(&|c| c.link_offset_ms = Some(f64::NAN)),
                "a link offset of NaN ms: it must be 0 to 500 ms",
            ),
            (
                config(&|c| c.link_offset_ms = Some(-0.5)),
                "a link offset of -0.5 ms: it must be 0 to 500 ms",
            ),
            (
                config(&|c| c.link_offset_ms = Some(750.0)),
                "a link offset of 750 ms: it must be 0 to 500 ms",
            ),
            (
                config(&|c| c.capacity.sends = 257),
                "room for 257 sends asked: the bridge has room for at most 256",
            ),
        ];
        for (config, words) in refusals {
            let (host, card) = FakeHost::new();
            let refused = Owned::new(host).start_in_memory(config, FakeNet::new(&card));
            assert_eq!(refused.err(), Some(BridgeError::Spec(words.into())));
            // The card's real-time side was never taken; its owner side is let go.
            assert_eq!(card.dropped(), (true, false), "{words}");
        }
        // The ceiling itself is taken.
        let (host, card) = FakeHost::new();
        let bridge = Owned::new(host)
            .start_in_memory(
                config(&|c| c.link_offset_ms = Some(500.0)),
                FakeNet::new(&card),
            )
            .unwrap();
        assert_eq!(bridge.stop(), Ok(()));
    }

    #[test]
    fn an_interface_is_refused_only_when_the_machine_listed_its_own_without_it() {
        let here = Ipv4Addr::new(192, 0, 2, 10);
        let listed = [("en0".to_string(), here)];
        assert_eq!(on_machine(here, &listed), Ok(()));
        assert_eq!(on_machine(Ipv4Addr::LOCALHOST, &listed), Ok(()));
        assert_eq!(
            on_machine(Ipv4Addr::new(192, 0, 2, 11), &listed),
            Err(BridgeError::Spec(
                "interface 192.0.2.11 is not an address of this machine".into()
            ))
        );
        // The listing gave nothing (it failed, or the machine has no other
        // interface up): the check cannot know, and does not refuse.
        assert_eq!(on_machine(Ipv4Addr::new(192, 0, 2, 11), &[]), Ok(()));
    }

    #[test]
    fn a_config_is_checked_alone_as_start_would_check_it() {
        let interface = Ipv4Addr::new(192, 0, 2, 1);
        let mut config =
            BridgeConfig::new(interface, ClockPolicy::Mac, Capacity::new(2, 2).unwrap());
        assert_eq!(config.check(), Ok(()));
        config.link_offset_ms = Some(BridgeConfig::MOST_LINK_OFFSET_MS + 1.0);
        assert_eq!(
            config.check(),
            Err(BridgeError::Spec(
                "a link offset of 501 ms: it must be 0 to 500 ms".into()
            ))
        );
        assert_eq!(
            BridgeConfig::MOST_LINK_OFFSET_MS,
            anyway_stream::playout::MAX_TOLD_OFFSET_MS as f64
        );
    }

    #[test]
    fn a_config_whose_capacity_was_set_past_the_bound_is_refused_by_its_check() {
        let interface = Ipv4Addr::new(192, 0, 2, 1);
        let mut config =
            BridgeConfig::new(interface, ClockPolicy::Mac, Capacity::new(2, 2).unwrap());
        config.capacity.feeds = Capacity::MOST_EACH + 1;
        assert_eq!(
            config.check(),
            Err(BridgeError::Spec(
                "room for 257 feeds asked: the bridge has room for at most 256".into()
            ))
        );
        config.capacity.feeds = Capacity::MOST_EACH;
        config.capacity.sends = Capacity::MOST_EACH + 1;
        assert_eq!(
            config.check(),
            Err(BridgeError::Spec(
                "room for 257 sends asked: the bridge has room for at most 256".into()
            ))
        );
        config.capacity.sends = Capacity::MOST_EACH;
        assert_eq!(config.check(), Ok(()));
    }

    #[test]
    fn a_start_on_an_interface_address_not_on_this_machine_is_refused() {
        // A documentation address: on no machine.
        let away = Ipv4Addr::new(192, 0, 2, 123);
        let config = |interface| {
            BridgeConfig::new(interface, ClockPolicy::Mac, Capacity::new(1, 1).unwrap())
        };
        let (host, card) = FakeHost::new();
        assert_eq!(
            Owned::new(host).start(config(away)).err(),
            Some(BridgeError::Spec(
                "interface 192.0.2.123 is not an address of this machine".into()
            ))
        );
        assert_eq!(card.dropped(), (true, false));
        // Loopback is this machine's, on every system.
        let (host, _card) = FakeHost::new();
        let bridge = Owned::new(host).start(config(Ipv4Addr::LOCALHOST)).unwrap();
        assert_eq!(bridge.stop(), Ok(()));
        // In memory the interface is only a name: no address is looked for.
        let (host, card) = FakeHost::new();
        let bridge = Owned::new(host)
            .start_in_memory(config(away), FakeNet::new(&card))
            .unwrap();
        assert_eq!(bridge.stop(), Ok(()));
    }

    /// Send `id`'s state, as published, once `done` holds of it.
    fn send_state_when(
        bridge: &Bridge<FakeHost>,
        id: SendId,
        what: &str,
        done: impl Fn(&SendState) -> bool,
    ) -> SendState {
        let mut found = None;
        wait_until(what, || {
            let state = bridge.state();
            for (_, send) in &state.sends {
                assert_eq!(send.open, send.waiting.is_none(), "{:?}", send.waiting);
            }
            found = state.sends.into_iter().find(|(other, _)| *other == id);
            found.as_ref().is_some_and(|(_, send)| done(send))
        });
        found.unwrap().1
    }

    #[test]
    fn a_send_with_no_clock_ever_waits_and_says_so() {
        let (host, card) = FakeHost::new();
        let interface = Ipv4Addr::new(192, 0, 2, 1);
        let config = BridgeConfig::new(
            interface,
            ClockPolicy::StreamClock,
            Capacity::new(1, 1).unwrap(),
        );
        let bridge = Owned::new(host)
            .start_in_memory(config, FakeNet::new(&card))
            .unwrap();
        let id = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
        let send = send_state_when(&bridge, id, "the send published", |_| true);
        assert_eq!(send.waiting, Some(Waiting::NoClock));
        assert!(!send.open);
        assert_eq!(bridge.send_description(id), None);
        assert_eq!(bridge.stop(), Ok(()));
    }

    #[test]
    fn a_send_held_for_a_withdrawal_then_failing_to_open_says_each_and_opens_at_last() {
        let (host, card) = FakeHost::new();
        let net = FakeNet::new(&card);
        let bridge = started(Owned::new(host), net.clone());
        let first = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
        send_state_when(&bridge, first, "the first send open", |send| send.open);
        // The real-time thread is kept from the queue: the card is gone and
        // does not come back yet.
        card.reattach_answers(vec![Reattached::Unavailable]);
        card.make_stale();
        wait_until("the bridge waiting for the card", || {
            bridge.state().waiting_for_card
        });
        bridge.remove_send(first).unwrap();
        let again = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
        let held = send_state_when(&bridge, again, "the new send published", |_| true);
        assert_eq!(
            held.waiting,
            Some(Waiting::Withdrawal { of: "Desk".into() })
        );
        assert!(!held.open);
        // The card back, the old send withdrawn; the new one's open fails.
        net.fail_opens(Some("no route to the group"));
        card.reattach_answers(Vec::new());
        let failed = send_state_when(&bridge, again, "the open failing", |send| {
            send.waiting
                .as_ref()
                .is_some_and(|w| matches!(w, Waiting::Failed(_)))
        });
        assert_eq!(
            failed.waiting,
            Some(Waiting::Failed("no route to the group".into()))
        );
        // Tried again, and opened.
        net.fail_opens(None);
        let open = send_state_when(&bridge, again, "the send opened", |send| send.open);
        assert_eq!(open.waiting, None);
        assert_eq!(bridge.stop(), Ok(()));
    }

    /// A stand-in for the real-time thread, running until the bridge's
    /// stop is set.
    fn stand_in(shared: &Arc<Shared>) -> Box<dyn RealTime> {
        let shared = shared.clone();
        Box::new(std::thread::spawn(move || {
            while !shared.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }))
    }

    /// M2: a rate the card does not offer (one no stream is sent at, or
    /// any rate once the card runs, from a card that offers only its own,
    /// as the Mac's) is refused without stopping the real-time thread.
    #[test]
    fn a_rate_the_card_does_not_offer_is_refused_with_the_real_time_thread_left_running() {
        for (rate, started) in [(32_000, false), (96_000, true)] {
            let (mut host, card) = fake_card((16, 16), 256);
            let io = started.then(|| host.io().unwrap());
            let (mut thread, _requests) = main_thread_on(FakeNet::new(&card), host);
            thread.main.rate_mismatch = RateMismatch::Match;
            *lock_engine(&thread.engine) = Some(stand_in(&thread.shared));
            thread.main.ask_rerate(rate, stream("A"));
            thread.rerate(rate);
            assert!(!thread.shared.stop.load(Ordering::Relaxed), "{rate} Hz");
            let running = lock_engine(&thread.engine)
                .as_ref()
                .is_some_and(|real_time| !real_time.is_finished());
            assert!(running, "{rate} Hz: the real-time thread was stopped");
            assert_eq!(thread.shared.stopped(), None);
            assert!(card.rates_asked().is_empty(), "{rate} Hz");
            assert_eq!(thread.main.rerate_asked(), None);
            assert_eq!(
                thread
                    .main
                    .rate_fixed
                    .as_ref()
                    .and_then(|fixed| fixed.first.clone()),
                Some((FeedId::for_tests(0), MatchRefusal::NotOffered))
            );
            thread.shared.stop.store(true, Ordering::Relaxed);
            let real_time = lock_engine(&thread.engine).take().unwrap();
            assert!(!real_time.join());
            drop(io);
        }
    }

    /// M8: a real-time thread that does not hand its engine back (it
    /// unwound) stops the bridge, the card not asked.
    #[test]
    fn a_re_rate_whose_engine_does_not_come_back_stops_the_bridge() {
        let (mut host, card) = fake_card((16, 16), 256);
        let _io = host.io().unwrap();
        card.allow_rerates(true);
        let (mut thread, _requests) = main_thread_on(FakeNet::new(&card), host);
        thread.main.rate_mismatch = RateMismatch::Match;
        let failed = std::thread::spawn(|| std::panic::resume_unwind(Box::new(())));
        *lock_engine(&thread.engine) = Some(Box::new(failed));
        thread.main.ask_rerate(96_000, stream("A"));
        thread.rerate(96_000);
        assert_eq!(thread.shared.stopped(), Some(Stopped::Failed));
        assert_eq!(lock(&thread.published).failed, Some(BridgeThread::RealTime));
        assert!(card.rates_asked().is_empty());
        assert!(lock_engine(&thread.engine).is_none());
    }

    /// M8: a real-time thread that cannot be started again after the card
    /// moved stops the bridge.
    #[test]
    fn a_re_rate_whose_thread_cannot_start_again_stops_the_bridge() {
        let (mut host, card) = fake_card((16, 16), 256);
        let io = host.io().unwrap();
        card.allow_rerates(true);
        let (mut thread, _requests) = main_thread_on(FakeNet::new(&card), host);
        thread.main.rate_mismatch = RateMismatch::Match;
        let capacity = thread.main.capacity;
        let engine: Engine<FakeIo, FakeSend> =
            Engine::new(io, Clock::None, capacity, thread.shared.clone(), 256)
                .unwrap()
                .at(CardFormat::DEFAULT);
        let (_to_engine, commands) = sync_channel(8);
        let (back, _returned) = sync_channel(8);
        let back = HandBack::new(back, capacity);
        let running = std::thread::spawn(move || run_engine(engine, Vec::new(), commands, back));
        *lock_engine(&thread.engine) = Some(Box::new(running));
        thread.main.ask_rerate(96_000, stream("A"));
        SPAWN_FAILS.with(|fails| fails.set(true));
        thread.rerate(96_000);
        assert_eq!(card.rates_asked(), [96_000]);
        assert_eq!(thread.shared.stopped(), Some(Stopped::Failed));
        assert_eq!(lock(&thread.published).failed, Some(BridgeThread::RealTime));
        assert!(lock_engine(&thread.engine).is_none());
        assert!(card.dropped().1, "the card's real-time side was let go");
    }

    #[test]
    fn a_real_time_thread_found_failed_as_the_bridge_ends_is_named_not_the_main_thread() {
        // A main thread that ended cleanly, and a real-time thread that
        // had unwound: the end path finds the failure, and names it.
        let main = std::thread::spawn(|| Ok(()));
        let real_time = std::thread::spawn(|| std::panic::resume_unwind(Box::new(())));
        while !real_time.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let (requests, from_host) = mpsc::channel::<Request>();
        drop(from_host);
        let bridge = Bridge::<FakeHost> {
            requests,
            published: Arc::new(Mutex::new(Published::default())),
            shared: Arc::new(Shared::new(Capacity::default())),
            engine: Arc::new(Mutex::new(Some(Box::new(real_time)))),
            main: Some(main),
            ptp: None,
            started_on: CardClock::Mac,
            card: PhantomData,
        };
        assert_eq!(
            bridge.stop(),
            Err(BridgeError::Stopped {
                why: Some(Stopped::Failed),
                failed: Some(BridgeThread::RealTime),
            })
        );
    }

    #[test]
    fn a_request_waits_as_long_under_test_as_elsewhere_unless_a_test_shortens_it() {
        let shared = Shared::new(Capacity::default());
        assert_eq!(shared.ask_wait_ns.load(Ordering::Relaxed), 5_000_000_000);
    }

    #[test]
    fn a_bridge_with_no_ptp_service_has_no_noisy_lock() {
        let (host, card) = FakeHost::new();
        let bridge = started(Owned::new(host), FakeNet::new(&card));
        assert_eq!(bridge.noisy_ptp_jitter_ns(), None);
        assert_eq!(bridge.stop(), Ok(()));
    }

    #[test]
    fn a_network_in_memory_reports_the_interface_the_bridge_was_given() {
        let (host, card) = FakeHost::new();
        let interface = Ipv4Addr::new(192, 0, 2, 77);
        let config = BridgeConfig::new(interface, ClockPolicy::Mac, Capacity::new(1, 1).unwrap());
        let bridge = Owned::new(host)
            .start_in_memory(config, FakeNet::new(&card))
            .unwrap();
        let id = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
        let described = bridge.send_description(id).expect("opened at once");
        assert_eq!(described.origin, interface);
        assert_eq!(bridge.stop(), Ok(()));
    }

    /// The card troubles told among `events`, in order.
    fn troubles(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Told(Told::CardTrouble(words)) => Some(words.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn events_not_taken_are_kept_up_to_a_bound_the_oldest_dropped_and_counted() {
        let (host, card) = fake_card((2, 2), 256);
        let (mut thread, _requests) = main_thread_on(FakeNet::new(&card), host);
        // A card whose words change every pass (a counter in them), and a
        // host that never takes the events.
        let passes = MOST_EVENTS + 10;
        for pass in 0..passes {
            card.set_trouble(Some(CardError::other(format!("trouble {pass}"))));
            thread.ask_trouble();
            thread.publish(0);
        }
        let published = lock(&thread.published);
        assert_eq!(published.events.len(), MOST_EVENTS);
        assert_eq!(published.state.events_dropped, 10);
        assert_eq!(
            published.events.first(),
            Some(&Event::Told(Told::CardTrouble("trouble 10".into())))
        );
        let last = format!("trouble {}", passes - 1);
        assert_eq!(
            published.events.last(),
            Some(&Event::Told(Told::CardTrouble(last)))
        );
    }

    #[test]
    fn a_cards_trouble_is_shown_told_once_cleared_and_the_bridge_runs_on() {
        let (host, card) = FakeHost::new();
        let bridge = started(Owned::new(host), FakeNet::new(&card));
        let mut events = Vec::new();
        assert_eq!(bridge.state().card_trouble, None);
        card.set_trouble(Some(CardError::other("the sound server is gone")));
        wait_until("the trouble shown", || {
            bridge.state().card_trouble.as_deref() == Some("the sound server is gone")
        });
        // The main thread passes every 50 ms: a dozen passes see it, and
        // it is told once.
        std::thread::sleep(Duration::from_millis(600));
        events.extend(bridge.events());
        assert_eq!(troubles(&events), ["the sound server is gone"]);
        // Another: told too.
        card.set_trouble(Some(CardError::refused("no format the server takes")));
        wait_until("the new trouble shown", || {
            bridge.state().card_trouble.as_deref() == Some("no format the server takes")
        });
        // Gone: cleared, and nothing told for it.
        card.set_trouble(None);
        wait_until("the trouble cleared", || {
            bridge.state().card_trouble.is_none()
        });
        std::thread::sleep(Duration::from_millis(200));
        events.extend(bridge.events());
        assert_eq!(
            troubles(&events),
            ["the sound server is gone", "no format the server takes"]
        );
        // Back after a clear: a trouble again, told again.
        card.set_trouble(Some(CardError::other("the sound server is gone")));
        wait_until("the trouble shown again", || {
            bridge.state().card_trouble.is_some()
        });
        events.extend(bridge.events());
        assert_eq!(troubles(&events).len(), 3);
        assert_eq!(bridge.state().stopped, None);
        assert_eq!(bridge.stop(), Ok(()));
    }

    #[test]
    fn a_cards_new_timing_reaches_the_engine_with_no_resync_and_no_reattach() {
        let (host, card) = FakeHost::new();
        let bridge = started(Owned::new(host), FakeNet::new(&card));
        let locked = |bridge: &Bridge<FakeHost>| matches!(bridge.state().clock, ClockState::Mac);
        wait_until("the card locked", || locked(&bridge));
        let resyncs = bridge.state().resyncs;
        bridge.events();
        card.set_timing(480, 240);
        // Read in the next pass of the real-time thread, every millisecond.
        std::thread::sleep(Duration::from_millis(300));
        let state = bridge.state();
        assert!(locked(&bridge), "{:?}", state.clock);
        assert_eq!(state.resyncs, resyncs);
        assert!(!state.waiting_for_card);
        let events = bridge.events();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::CardStale | Event::Reattached)),
            "{events:?}"
        );
        assert_eq!(bridge.shared.output_lag.load(Ordering::Relaxed), 240);
        assert_eq!(bridge.stop(), Ok(()));
    }

    #[test]
    fn a_cards_health_reaches_the_state() {
        let (host, card) = FakeHost::new();
        let bridge = started(Owned::new(host), FakeNet::new(&card));
        let state = bridge.state();
        assert!(state.card_driven);
        assert_eq!(state.card_unfinished, 0);
        card.set_health(
            CardHealth::new(12, false)
                .with_driven(false)
                .with_unfinished(4),
        );
        wait_until("the health shown", || {
            let state = bridge.state();
            !state.card_driven && state.card_unfinished == 4 && state.input_missing == 12
        });
        card.set_health(CardHealth::default());
        wait_until("driven again", || bridge.state().card_driven);
        assert_eq!(bridge.stop(), Ok(()));
    }

    /// From now on `bridge` waits only 0.5 s for a resize to land: for a
    /// test that wants the time-out; `false` puts back the bridge's own
    /// wait, before a resize that must land.
    fn resize_wait(bridge: &Bridge<FakeHost>, short: bool) {
        let wait = if short { 500_000_000 } else { RESIZE_NS };
        bridge.shared.resize_wait_ns.store(wait, Ordering::Relaxed);
    }

    /// The packets send `id` has sent, as published.
    fn packets(bridge: &Bridge<FakeHost>, id: SendId) -> u64 {
        let state = bridge.state();
        let send = state.sends.iter().find(|(other, _)| *other == id);
        send.map_or(0, |(_, send)| send.packets)
    }

    /// Whether `net`'s sends log holds `entry`.
    fn logged(net: &FakeNet, entry: &str) -> bool {
        net.sends().iter().any(|held| held == entry)
    }

    #[test]
    fn an_owned_card_is_sized_and_named_before_start_and_released_when_dropped() {
        let card = FakeHost::prepare();
        card.set_most_channels(8);
        let mut owned = Bridge::<FakeHost>::own().unwrap();
        assert_eq!(owned.channels(), (2, 2));
        assert_eq!(owned.set_channels(4, 6), Ok(()));
        assert_eq!(owned.channels(), (4, 6));
        assert_eq!(card.channels(), (4, 6));
        // The size it has already: not asked again.
        assert_eq!(owned.set_channels(4, 6), Ok(()));
        assert_eq!(card.resizes_asked(), [(4, 6)]);
        assert_eq!(owned.set_names(&[(1, "L".into())], &[]), Ok(()));
        assert_eq!(
            (card.input_names(), card.output_names()),
            (vec![(1, "L".into())], vec![])
        );
        // A card whose size does not land in its time.
        card.ignore_resizes(true);
        assert_eq!(
            owned.set_channels(8, 8),
            Err(BridgeError::ResizeTimedOut {
                asked: (8, 8),
                grow: false
            })
        );
        assert_eq!(owned.channels(), (4, 6));
        assert_eq!(card.dropped(), (false, false));
        drop(owned);
        assert_eq!(card.dropped(), (true, false));
    }

    #[test]
    fn a_bridge_adds_grows_removes_and_stops_releasing_the_card_and_withdrawing_its_sends() {
        let card = FakeHost::prepare();
        let net = FakeNet::new(&card);
        let log = net.clone();
        let bridge = started(Bridge::own().unwrap(), net);
        assert_eq!(bridge.channels(), (2, 2));
        let mut events = Vec::new();

        // A feed that fits; one that grows the card's inputs.
        let a = bridge
            .add_feed(FeedSpec::new("A", vec![Some(0), Some(1)]))
            .unwrap();
        assert_eq!(card.resizes_asked(), []);
        let b = bridge
            .add_feed(FeedSpec::new("B", vec![Some(4), Some(5)]))
            .unwrap();
        assert_eq!(card.resizes_asked(), [(6, 2)]);
        assert_eq!((bridge.channels(), card.channels()), ((6, 2), (6, 2)));
        // A send on the outputs there are; it is driven by the real-time
        // thread, a packet a millisecond.
        let s = bridge.add_send(SendSpec::new("S", vec![0, 1])).unwrap();
        wait_until("the send's packets", || packets(&bridge, s) > 3);
        // A send that grows the card's outputs, its inputs kept.
        let t = bridge.add_send(SendSpec::new("T", vec![6, 7])).unwrap();
        assert_eq!(card.resizes_asked(), [(6, 2), (6, 8)]);
        assert_eq!((bridge.channels(), card.channels()), ((6, 8), (6, 8)));
        wait_until("the second send's packets", || packets(&bridge, t) > 3);
        events.extend(bridge.events());
        let stale = events.iter().filter(|e| **e == Event::CardStale).count();
        let back = events.iter().filter(|e| **e == Event::Reattached).count();
        assert_eq!((stale, back), (2, 2), "{events:?}");
        assert!(bridge.send_description(s).is_some());

        // Removed: the send withdrawn once the real-time thread hands it
        // back; the feed off the card.
        bridge.remove_send(s).unwrap();
        wait_until("the removed send withdrawn", || logged(&log, "withdrawn S"));
        bridge.remove_feed(b).unwrap();
        assert_eq!(bridge.state().sends.len(), 1);
        assert_eq!(bridge.state().feeds.len(), 1);
        assert_eq!(bridge.state().feeds[0].0, a);
        assert_eq!(card.dropped(), (false, false));

        assert_eq!(bridge.stop(), Ok(()));
        assert_eq!(card.dropped(), (true, true));
        assert_eq!(
            log.sends(),
            ["opened S", "opened T", "withdrawn S", "withdrawn T"]
        );
        // The open send withdrawn, then the real-time side, then the owner side.
        assert_eq!(
            card.release_order(),
            ["withdrawn S", "withdrawn T", "io", "host"]
        );
    }

    #[test]
    fn a_card_that_comes_back_too_small_stops_the_bridge_and_is_released() {
        let card = FakeHost::prepare();
        let net = FakeNet::new(&card);
        let log = net.clone();
        let mut owned = Bridge::own().unwrap();
        owned.set_channels(4, 4).unwrap();
        let bridge = started(owned, net);
        bridge
            .add_feed(FeedSpec::new("A", vec![Some(2), Some(3)]))
            .unwrap();
        let s = bridge.add_send(SendSpec::new("S", vec![2, 3])).unwrap();
        wait_until("the send's packets", || packets(&bridge, s) > 3);

        // Another program makes it 2 in, 2 out.
        card.reattach_answers(vec![Reattached::Counts(2, 2)]);
        card.make_stale();
        let resized = Stopped::Resized {
            now: (2, 2),
            needs: (4, 4),
        };
        wait_until("the bridge stopped", || bridge.state().stopped.is_some());
        assert_eq!(bridge.state().stopped, Some(resized));
        assert!(bridge.events().contains(&Event::Stopped(resized)));
        // Released by the bridge itself, the send withdrawn.
        wait_until("the card released", || card.dropped() == (true, true));
        assert!(logged(&log, "withdrawn S"));
        assert_eq!(card.release_order(), ["withdrawn S", "io", "host"]);
        let stopped = BridgeError::Stopped {
            why: Some(resized),
            failed: None,
        };
        let t = SendSpec::new("T", vec![0, 1]);
        assert_eq!(bridge.add_send(t), Err(stopped.clone()));
        assert_eq!(bridge.set_channels(4, 4), Err(stopped));
        assert_eq!(card.resizes_asked(), [(4, 4)]);
        assert_eq!(bridge.stop(), Ok(()));
    }

    #[test]
    fn a_main_thread_that_panics_releases_the_card_and_withdraws_the_sends() {
        let card = FakeHost::prepare();
        let net = FakeNet::new(&card);
        let log = net.clone();
        let bridge = started(Bridge::own().unwrap(), net);
        let s = bridge.add_send(SendSpec::new("S", vec![0, 1])).unwrap();
        wait_until("the send's packets", || packets(&bridge, s) > 3);

        log.fail_passes();
        wait_until("the card released", || card.dropped() == (true, true));
        assert!(logged(&log, "withdrawn S"));
        assert_eq!(card.release_order(), ["withdrawn S", "io", "host"]);
        assert_eq!(bridge.state().stopped, Some(Stopped::Failed));
        assert_eq!(
            bridge.stop(),
            Err(BridgeError::Stopped {
                why: Some(Stopped::Failed),
                failed: Some(BridgeThread::Main),
            })
        );
    }

    #[test]
    fn a_real_time_thread_that_panics_releases_the_card_and_withdraws_the_sends() {
        let card = FakeHost::prepare();
        let net = FakeNet::new(&card);
        let log = net.clone();
        let bridge = started(Bridge::own().unwrap(), net);
        let s = bridge.add_send(SendSpec::new("S", vec![0, 1])).unwrap();
        wait_until("the send's packets", || packets(&bridge, s) > 3);

        log.fail_sends();
        wait_until("the card released", || card.dropped() == (true, true));
        assert!(logged(&log, "withdrawn S"));
        assert_eq!(card.release_order(), ["withdrawn S", "io", "host"]);
        wait_until("the bridge stopped", || bridge.state().stopped.is_some());
        assert_eq!(bridge.state().stopped, Some(Stopped::Failed));
        assert_eq!(bridge.events(), [Event::Stopped(Stopped::Failed)]);
        let failed = BridgeError::Stopped {
            why: Some(Stopped::Failed),
            failed: Some(BridgeThread::RealTime),
        };
        assert_eq!(bridge.remove_send(s), Err(failed.clone()));
        assert_eq!(bridge.stop(), Err(failed));
    }

    #[test]
    fn a_resize_the_card_accepts_but_never_makes_times_out_and_the_bridge_runs_on() {
        let card = FakeHost::prepare();
        let bridge = started(Bridge::own().unwrap(), FakeNet::new(&card));
        let s = bridge.add_send(SendSpec::new("S", vec![0, 1])).unwrap();
        card.ignore_resizes(true);
        resize_wait(&bridge, true);
        assert_eq!(
            bridge.set_channels(8, 8),
            Err(BridgeError::ResizeTimedOut {
                asked: (8, 8),
                grow: false
            })
        );
        // A grow for a feed, the same.
        assert_eq!(
            bridge.add_feed(FeedSpec::new("A", vec![Some(4), Some(5)])),
            Err(BridgeError::ResizeTimedOut {
                asked: (6, 2),
                grow: true
            })
        );
        assert_eq!(card.resizes_asked(), [(8, 8), (6, 2)]);
        assert_eq!((bridge.channels(), card.channels()), ((2, 2), (2, 2)));
        // Running on: the send still sent, and a card that lands sizes again.
        assert_eq!(bridge.state().stopped, None);
        let sent = packets(&bridge, s);
        wait_until("more packets", || packets(&bridge, s) > sent);
        card.ignore_resizes(false);
        resize_wait(&bridge, false);
        assert_eq!(bridge.set_channels(8, 8), Ok(()));
        assert_eq!(card.channels(), (8, 8));
        assert_eq!(bridge.stop(), Ok(()));
        assert_eq!(card.dropped(), (true, true));
    }

    /// `call`'s answer, on a thread of its own, if it comes within 10 s
    /// (as for [`wait_until`]): a call that would block for ever fails the
    /// test instead of holding it up.
    fn answered_within<T: Send + 'static>(
        what: &str,
        call: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (answer, answered) = mpsc::channel();
        std::thread::spawn(move || answer.send(call()));
        answered
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("{what} not answered in 10 s"))
    }

    #[test]
    fn a_card_unavailable_for_a_while_holds_up_no_host_call_and_the_engine_carries_on() {
        let card = FakeHost::prepare();
        let bridge = Arc::new(started(Bridge::own().unwrap(), FakeNet::new(&card)));
        let s = bridge.add_send(SendSpec::new("S", vec![0, 1])).unwrap();
        wait_until("the send's packets", || packets(&bridge, s) > 3);

        // Unavailable until told otherwise: waited for, not stopped.
        card.reattach_answers(vec![Reattached::Unavailable]);
        card.make_stale();
        wait_until("the bridge waiting for the card", || {
            let state = bridge.state();
            assert_eq!(state.stopped, None);
            state.waiting_for_card
        });
        // Meanwhile the host's calls are answered: an add, a rename, a
        // resize (which cannot land, and says so in its time), the state.
        let on = bridge.clone();
        let a = answered_within("an add", move || {
            on.add_feed(FeedSpec::new("A", vec![Some(0), Some(1)]))
        });
        assert!(a.is_ok());
        let on = bridge.clone();
        let named = answered_within("a rename", move || on.set_names(&[(1, "L".into())], &[]));
        assert_eq!(named, Ok(()));
        let on = bridge.clone();
        resize_wait(&bridge, true);
        assert_eq!(
            answered_within("a resize", move || on.set_channels(4, 4)),
            Err(BridgeError::ResizeTimedOut {
                asked: (4, 4),
                grow: false
            })
        );
        resize_wait(&bridge, false);
        assert!(bridge.state().waiting_for_card);
        assert_eq!(bridge.state().stopped, None);

        // It comes back, with the size asked meanwhile: the engine carries on.
        card.reattach_answers(Vec::new());
        wait_until("the card attached again", || {
            !bridge.state().waiting_for_card
        });
        assert_eq!(bridge.state().stopped, None);
        let sent = packets(&bridge, s);
        wait_until("more packets", || packets(&bridge, s) > sent);
        assert_eq!(bridge.channels(), (4, 4));
        let events = bridge.events();
        assert!(events.contains(&Event::CardStale), "{events:?}");
        assert!(events.contains(&Event::Reattached), "{events:?}");
        let bridge = Arc::into_inner(bridge).expect("no call holds it now");
        assert_eq!(answered_within("a stop", move || bridge.stop()), Ok(()));
        assert_eq!(card.dropped(), (true, true));

        // A stop while the card is unavailable is not held up either.
        let card = FakeHost::prepare();
        let bridge = started(Bridge::own().unwrap(), FakeNet::new(&card));
        card.reattach_answers(vec![Reattached::Unavailable]);
        card.make_stale();
        wait_until("the bridge waiting for the card", || {
            bridge.state().waiting_for_card
        });
        assert_eq!(answered_within("a stop", move || bridge.stop()), Ok(()));
        assert_eq!(card.dropped(), (true, true));
    }
}
