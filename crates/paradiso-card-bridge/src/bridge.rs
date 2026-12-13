// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! [`Bridge`]: the handle a long-lived host uses to drive the card's bridge
//! to the network, with feeds and sends added and removed while audio runs.
//!
//! [`Bridge::start`] owns the card, starts the PTP service its
//! [`ClockPolicy`] asks for, and spawns two threads: the real-time one
//! ("paradiso-card", [`run_engine`]) and an ordinary one
//! ("paradiso-card-main") that owns the [`Main`] of the main thread's rules.
//! Every 50 ms that thread does what a pass of `paradiso card` does
//! ([`Main::housekeeping`], [`Main::look_after`] each slot) and publishes
//! the [`BridgeState`] and the [`Event`]s behind a mutex only it and the
//! host touch; between passes it carries out the host's requests, which
//! come through a channel. The bridge finds no streams itself: the host
//! describes each feed's stream ([`Bridge::describe_feed`]). Nothing here
//! prints.

use std::net::Ipv4Addr;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, sync_channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use paradiso::clock::{ClockModel, ClockSource};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::ptp::ClockIdentity;
use paradiso::proto::sdp::StreamInfo;
use paradiso::ptp_service::{PtpOptions, PtpService};
use paradiso::receive_session::{ReceiveOptions, ReceiveSession};
use paradiso::send_session::{SendConfig, SendSession};
use paradiso_card::{control, AttachError, Card};

use crate::main_thread::{Main, Network};
use crate::rt::{
    queue_sizes, run_engine, take_peak, timebase, Clock, Engine, HandBack, Returned, RtCard,
    SendSlot, Shared,
};
use crate::rules::{settle_why, CardClock, SettleTimer, Stopped};
use crate::state::{
    clock_state, grow_for_feed, grow_for_send, holds_needs, BridgeConfig, BridgeError, BridgeState,
    ClockPolicy, Event, FeedId, FeedSpec, FeedState, SendId, SendSpec, SendState,
};

/// How often the main thread makes a pass.
const PASS_NS: i64 = 50_000_000;

/// How long the card may take to change its size.
const RESIZE_NS: i64 = 5_000_000_000;

/// Opens one send of the card's outputs (checked: consecutive, from
/// `spec.outputs[0]`) on `model`, under `ptp` if given; gives it and its
/// description.
pub fn open_send(
    interface: Ipv4Addr,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    spec: &SendSpec,
    model: ClockModel,
) -> Result<(SendSlot, StreamInfo), String> {
    let first = *spec.outputs.first().ok_or("a send needs outputs")? as usize;
    let channels = spec.outputs.len();
    let session = SendSession::open(
        interface,
        SendConfig {
            name: spec.name.clone(),
            destination: spec.destination,
            port: spec.port,
            channels: channels as u16,
            domain,
        },
        ptp,
        model,
    )
    .map_err(|error| error.to_string())?;
    let description = session.stream().clone();
    Ok((SendSlot::new(session, first, channels), description))
}

/// The network as the bridge's main thread uses it: the PTP service if
/// there is one, and the descriptions the host gave.
struct HostNet {
    interface: Ipv4Addr,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    described: Vec<Option<StreamInfo>>,
}

impl Network for HostNet {
    type Session = ReceiveSession;
    type Send = SendSlot;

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
        with_ptp: bool,
        options: ReceiveOptions,
    ) -> Result<ReceiveSession, String> {
        let ptp = self.ptp.clone().filter(|_| with_ptp);
        ReceiveSession::start(self.interface, stream, ptp, options).map_err(|e| e.to_string())
    }

    /// The host's sends are opened one by one ([`Network::open_send`]).
    fn open_sends(&mut self, _: ClockModel) -> Result<Vec<SendSlot>, String> {
        Ok(Vec::new())
    }

    fn open_send(
        &mut self,
        spec: &SendSpec,
        with_ptp: bool,
        model: ClockModel,
    ) -> Result<(SendSlot, StreamInfo), String> {
        let ptp = self.ptp.clone().filter(|_| with_ptp);
        open_send(self.interface, self.domain, ptp, spec, model)
    }
}

/// A host's request, with where its answer goes.
enum Request {
    AddFeed(FeedSpec, Sender<Result<FeedId, BridgeError>>),
    DescribeFeed(FeedId, Option<StreamInfo>, Sender<Result<(), BridgeError>>),
    RemoveFeed(FeedId, Sender<Result<(), BridgeError>>),
    AddSend(SendSpec, Sender<Result<SendId, BridgeError>>),
    RemoveSend(SendId, Sender<Result<(), BridgeError>>),
    Stop,
}

/// What the main thread publishes for the host.
#[derive(Default)]
struct Published {
    state: BridgeState,
    events: Vec<Event>,
    /// Each open send's description.
    sends: Vec<(SendId, StreamInfo)>,
}

fn lock(published: &Mutex<Published>) -> MutexGuard<'_, Published> {
    published.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock_engine(engine: &EngineThread) -> MutexGuard<'_, Option<JoinHandle<Engine<RtCard>>>> {
    engine.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The answer to a request the main thread can no longer take.
fn gone() -> BridgeError {
    BridgeError::Card("the bridge has stopped".into())
}

/// The bridge between the Paradiso sound card and the network, driven by a
/// host. Dropping it stops it, as [`Bridge::stop`] does.
pub struct Bridge {
    requests: Sender<Request>,
    published: Arc<Mutex<Published>>,
    shared: Arc<Shared>,
    /// The real-time thread, until the main thread (or, if that failed,
    /// [`Bridge::stop`]) has joined it.
    engine: EngineThread,
    main: Option<JoinHandle<Result<(), BridgeError>>>,
}

/// The real-time thread's handle, where both the main thread and the
/// host's [`Bridge`] can reach it.
type EngineThread = Arc<Mutex<Option<JoinHandle<Engine<RtCard>>>>>;

/// Stops the real-time thread if it is still there and joins it: it drops
/// the sends (withdrawing them) and hands back the engine, which releases
/// the card as it drops. Whether there was a thread and it had failed.
fn stop_engine(shared: &Shared, engine: &EngineThread) -> bool {
    shared.stop.store(true, Ordering::Relaxed);
    let thread = lock_engine(engine).take();
    match thread.map(JoinHandle::join) {
        Some(Ok(engine)) => {
            drop(engine);
            false
        }
        Some(Err(_)) => true,
        None => false,
    }
}

impl Bridge {
    /// Owns the card, settles its clock as `config.policy` says (under
    /// [`ClockPolicy::Ptp`], waiting up to `lock_wait_secs` for a lock,
    /// the card's heartbeat kept up meanwhile) and starts the bridge's
    /// threads, with room for `config.capacity`. No feed or send yet.
    pub fn start(config: BridgeConfig) -> Result<Bridge, BridgeError> {
        if !control::installed() {
            return Err(BridgeError::NotInstalled);
        }
        let card = Card::own().map_err(attach_error)?;
        // Until the real-time thread runs, the heartbeat is kept up by
        // hand: another program may take a card whose owner is silent for 2 s.
        card.publish_clock(1.0);
        let (ptp, ptp_error) = start_ptp(&config)?;
        card.publish_clock(1.0);
        let (clock, engine_clock, mac_model) = match (config.policy, &ptp) {
            (ClockPolicy::Ptp { .. }, Some(ptp)) => {
                if wait_for_lock(&card, ptp, config.lock_wait_secs).is_none() {
                    return Err(BridgeError::NoMaster);
                }
                (CardClock::Ptp, Clock::Source(ptp.clone()), None)
            }
            (ClockPolicy::Ptp { .. }, None) => return Err(BridgeError::NoMaster),
            (ClockPolicy::PtpOrMac { .. }, _) => {
                let model = ClockModel::fixed(local_now_ns(), net::system_tai_ns());
                (CardClock::Mac, Clock::Fixed(model), Some(model))
            }
            (ClockPolicy::StreamClock, _) => (CardClock::Waiting, Clock::None, None),
        };
        card.publish_clock(1.0);

        timebase();
        let capacity = config.capacity;
        let channels = Card::channels(&card);
        let shared = Arc::new(Shared::new(capacity));
        shared.set_channels(channels);
        let engine = Engine::new(RtCard::new(card), engine_clock, capacity, shared.clone());
        let (commands_room, back_room) = queue_sizes(capacity);
        let (to_engine, commands) = sync_channel(commands_room);
        let (back, returned) = sync_channel(back_room);
        let back = HandBack::new(back, capacity);
        let engine = std::thread::Builder::new()
            .name("paradiso-card".into())
            .spawn(move || run_engine(engine, Vec::new(), commands, back))
            .map_err(|error| BridgeError::Card(error.to_string()))?;
        let engine = Arc::new(Mutex::new(Some(engine)));

        let mut main = Main::new(
            HostNet {
                interface: config.interface,
                domain: config.domain,
                ptp,
                described: Vec::new(),
            },
            config.domain,
            ReceiveOptions {
                stream_clock: config.policy == ClockPolicy::StreamClock,
                hold_delay: config.hold_delay,
                read_behind_frames: config.link_offset_ms.map(|ms| (ms * 48.0).round() as u32),
            },
            clock,
            Vec::new(),
            to_engine,
            false,
        );
        main.capacity = capacity;
        main.card_channels = channels;
        main.mac_model = mac_model;
        let mut first = Published::default();
        first.state.ptp_error = ptp_error;
        let published = Arc::new(Mutex::new(first));
        let (requests, from_host) = mpsc::channel();
        let thread = MainThread {
            main,
            shared: shared.clone(),
            returned,
            requests: from_host,
            published: published.clone(),
            settle: SettleTimer::default(),
            stale_told: false,
            reattaches: 0,
            engine: engine.clone(),
        };
        let main = std::thread::Builder::new()
            .name("paradiso-card-main".into())
            .spawn(move || thread.run());
        let main = match main {
            Ok(main) => main,
            Err(error) => {
                stop_engine(&shared, &engine);
                return Err(BridgeError::Card(error.to_string()));
            }
        };
        Ok(Bridge {
            requests,
            published,
            shared,
            engine,
            main: Some(main),
        })
    }

    /// Sends a request to the main thread and waits for its answer.
    fn ask<T>(
        &self,
        request: impl FnOnce(Sender<Result<T, BridgeError>>) -> Request,
    ) -> Result<T, BridgeError> {
        let (answer, answered) = mpsc::channel();
        self.requests.send(request(answer)).map_err(|_| gone())?;
        answered.recv().unwrap_or_else(|_| Err(gone()))
    }

    /// Adds a feed: its stream onto the card inputs its map names, joined
    /// once described. A card too small for the map grows first (its
    /// outputs kept), and the feeds and sends carry on once it is attached
    /// again. [`BridgeError::Full`] past the capacity, and
    /// [`BridgeError::Map`] for an input past the most the card can have
    /// (256). The call may take up to 5 s when the card has to grow.
    pub fn add_feed(&self, spec: FeedSpec) -> Result<FeedId, BridgeError> {
        self.ask(|answer| Request::AddFeed(spec, answer))
    }

    /// Gives feed `id` its stream's description now (none: not found); a
    /// stream received under another description is left and joined again.
    pub fn describe_feed(
        &self,
        id: FeedId,
        description: Option<StreamInfo>,
    ) -> Result<(), BridgeError> {
        self.ask(|answer| Request::DescribeFeed(id, description, answer))
    }

    /// Takes feed `id` off the card and leaves its stream.
    pub fn remove_feed(&self, id: FeedId) -> Result<(), BridgeError> {
        self.ask(|answer| Request::RemoveFeed(id, answer))
    }

    /// Adds a send, opened on the clock in force (or once there is one). A
    /// card too small for its outputs grows first, as for
    /// [`Bridge::add_feed`]. [`BridgeError::Full`] past the capacity,
    /// [`BridgeError::SendOutputs`] for outputs that are not consecutive or
    /// past the most the card can have (256), and
    /// [`BridgeError::Send`] for an open that failed. The call may take up
    /// to 5 s when the card has to grow.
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

    /// What happened since last asked, in order.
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

    /// Sizes the card, waiting (up to 5 s) for the change to land.
    /// [`BridgeError::TooSmall`] below what the feeds and sends need, and
    /// the card is left as it is. (A card resized below them by another
    /// program stops the bridge: [`Stopped::Resized`].)
    pub fn set_channels(&self, inputs: u32, outputs: u32) -> Result<(), BridgeError> {
        let want = (inputs as usize, outputs as usize);
        if self.channels() == want {
            return Ok(());
        }
        holds_needs((inputs, outputs), self.shared.needs())?;
        control::set_channels(inputs, outputs).map_err(|e| BridgeError::Card(e.to_string()))?;
        let give_up = local_now_ns() + RESIZE_NS;
        while local_now_ns() < give_up {
            std::thread::sleep(Duration::from_millis(50));
            if self.channels() == want {
                return Ok(());
            }
        }
        Err(BridgeError::Card(format!(
            "the card did not take {inputs} in, {outputs} out within 5 s"
        )))
    }

    /// Names the card's channels (from 1; an empty name clears one).
    pub fn set_names(
        &self,
        inputs: &[(u32, String)],
        outputs: &[(u32, String)],
    ) -> Result<(), BridgeError> {
        control::set_names(inputs, outputs).map_err(|e| BridgeError::Card(e.to_string()))
    }

    /// Stops the bridge: the sends withdrawn, the streams left, the card
    /// released.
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
        match joined {
            Ok(result) if !engine_failed => result,
            _ => {
                let mut published = lock(&self.published);
                if published.state.stopped.is_none() {
                    published.state.stopped = Some(Stopped::Failed);
                    published.events.push(Event::Stopped(Stopped::Failed));
                }
                Err(BridgeError::Card("a thread of the bridge failed".into()))
            }
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

fn attach_error(error: AttachError) -> BridgeError {
    match error {
        AttachError::NotInstalled => BridgeError::NotInstalled,
        AttachError::Busy { pid } => BridgeError::Owned { pid },
        error => BridgeError::Card(error.to_string()),
    }
}

/// The PTP service the policy asks for. Under [`ClockPolicy::PtpOrMac`] a
/// service that cannot start is done without.
/// Gives the service, and why it could not start when done without.
fn start_ptp(
    config: &BridgeConfig,
) -> Result<(Option<Arc<PtpService>>, Option<String>), BridgeError> {
    let priority = match config.policy {
        ClockPolicy::Ptp {
            grandmaster_priority1,
        }
        | ClockPolicy::PtpOrMac {
            grandmaster_priority1,
        } => grandmaster_priority1,
        ClockPolicy::StreamClock => return Ok((None, None)),
    };
    let options = PtpOptions {
        domain: config.domain,
        grandmaster: priority.is_some(),
        priority1: priority.unwrap_or(255),
        identity: config.clock_id.map(ClockIdentity),
    };
    match (PtpService::start(config.interface, options), config.policy) {
        (Ok(ptp), _) => Ok((Some(Arc::new(ptp)), None)),
        (Err(error), ClockPolicy::PtpOrMac { .. }) => Ok((None, Some(error.to_string()))),
        (Err(error), _) => Err(BridgeError::Ptp(error.to_string())),
    }
}

/// Waits up to `seconds` for a PTP lock, keeping the card's heartbeat up.
fn wait_for_lock(card: &Card, ptp: &PtpService, seconds: u64) -> Option<ClockModel> {
    let give_up = local_now_ns() + seconds as i64 * 1_000_000_000;
    loop {
        card.publish_clock(1.0);
        if let Some(model) = ptp.clock() {
            return Some(model);
        }
        if local_now_ns() >= give_up {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The bridge's main thread.
struct MainThread {
    main: Main<HostNet>,
    shared: Arc<Shared>,
    returned: Receiver<Returned>,
    requests: Receiver<Request>,
    published: Arc<Mutex<Published>>,
    settle: SettleTimer,
    /// The card going stale was told, and its reattach not yet.
    stale_told: bool,
    /// The reattaches told.
    reattaches: u64,
    engine: EngineThread,
}

impl MainThread {
    /// Passes every 50 ms, the host's requests between them, until told
    /// to stop (or the host is gone, or the real-time thread ended); then
    /// stops the real-time thread, lets go of the old sends, leaves the
    /// streams and releases the card.
    fn run(mut self) -> Result<(), BridgeError> {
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
        self.main.card_channels = self.shared.channels();
        self.main.housekeeping(&self.returned, now);
        for slot in 0..self.main.receives.len() {
            self.main.look_after(slot, now);
        }
        self.publish(now);
        if let Some(stopped) = self.shared.stopped() {
            let mut published = lock(&self.published);
            if published.state.stopped.is_none() {
                published.state.stopped = Some(stopped);
                published.events.push(Event::Stopped(stopped));
            }
            return true;
        }
        lock_engine(&self.engine)
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
    }

    /// Asks the card for `to` (inputs, outputs), if given, and waits (up
    /// to 5 s, passes going on) until the real-time thread has attached it
    /// again with at least those.
    fn grow(&mut self, to: Option<(u32, u32)>) -> Result<(), BridgeError> {
        let Some((inputs, outputs)) = to else {
            return Ok(());
        };
        control::set_channels(inputs, outputs).map_err(|e| BridgeError::Card(e.to_string()))?;
        let give_up = local_now_ns() + RESIZE_NS;
        loop {
            let (now_in, now_out) = self.shared.channels();
            if now_in >= inputs as usize && now_out >= outputs as usize {
                self.main.card_channels = (now_in, now_out);
                return Ok(());
            }
            let now = local_now_ns();
            if now >= give_up {
                return Err(BridgeError::Card(format!(
                    "the card did not grow to {inputs} in, {outputs} out within 5 s"
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
            if self.pass(local_now_ns()) {
                return Err(gone());
            }
        }
    }

    /// A host's feed, the card grown for it first if it must.
    fn add_feed(&mut self, spec: FeedSpec) -> Result<FeedId, BridgeError> {
        self.main.room_for_feed()?;
        let to = grow_for_feed(self.shared.channels(), &spec.map)?;
        self.grow(to)?;
        let result = self.main.add_feed(spec);
        self.shared.set_needs(self.main.needs());
        result
    }

    /// A host's send, the card grown for it first if it must.
    fn add_send(&mut self, spec: SendSpec) -> Result<SendId, BridgeError> {
        self.main.room_for_send()?;
        let to = grow_for_send(self.shared.channels(), &spec.outputs)?;
        self.grow(to)?;
        let result = self.main.add_send(spec);
        self.shared.set_needs(self.main.needs());
        result
    }

    /// Carries out a host's request, publishes what it changed, then
    /// answers: the state the host reads next holds the change.
    fn answer(&mut self, request: Request) {
        self.main.card_channels = self.shared.channels();
        match request {
            Request::AddFeed(spec, answer) => {
                let result = self.add_feed(spec);
                self.reply(answer, result);
            }
            Request::DescribeFeed(id, description, answer) => {
                let result = self.main.describe_feed(id, description);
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
            Request::Stop => {}
        }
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
        let status = main.net.ptp.as_ref().map(|ptp| ptp.status());
        let jitter_ns = status.as_ref().map(|status| status.follower.jitter_ns);
        let ptp = status.as_ref().map(|status| {
            let grandmaster = status.grandmaster().unwrap_or_default().to_string();
            (grandmaster, status.follower.jitter_ns)
        });
        let why = settle_why(
            shared.card_idle.load(Ordering::Relaxed),
            main.clock,
            jitter_ns,
        );
        let owner = main
            .clock_owner
            .and_then(|slot| main.receives.get(slot))
            .and_then(|receive| receive.id);
        let clock = clock_state(line_state, main.clock, settling_for, why, ptp, owner);
        let lead = shared.lead_min.swap(i64::MAX, Ordering::Relaxed);
        let mut feeds = Vec::new();
        for (slot, receive) in main.receives.iter().enumerate() {
            let peak = shared.receive_peaks.get(slot).map_or(0.0, take_peak);
            let Some(id) = receive.id else {
                continue;
            };
            let state = match &receive.running {
                Some(running) if running.fed => {
                    let stats = running.session.stats();
                    FeedState::Receiving {
                        packets: stats.packets,
                        lost: stats.lost,
                        late: stats.too_late,
                        peak,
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
                    error: host.error.clone(),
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
        published.state = BridgeState {
            clock,
            resyncs: shared.resyncs.load(Ordering::Relaxed),
            input_missing: shared.input_missing.load(Ordering::Relaxed),
            lead_frames,
            feeds,
            sends,
            waiting_for_card,
            realtime_refused: shared.realtime_refused.load(Ordering::Relaxed),
            stopped: published.state.stopped,
            ptp_error: published.state.ptp_error.clone(),
        };
        published.sends = descriptions;
    }

    fn finish(mut self) -> Result<(), BridgeError> {
        // Stop the real-time thread (it drops the sends, withdrawing their
        // announcements, and the card is released as its engine drops),
        // then leave the streams.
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
            let mut published = lock(&self.published);
            published.state.stopped = Some(Stopped::Failed);
            published.events.push(Event::Stopped(Stopped::Failed));
            return Err(BridgeError::Card(
                "the card's thread failed; the card is released".into(),
            ));
        }
        Ok(())
    }
}
