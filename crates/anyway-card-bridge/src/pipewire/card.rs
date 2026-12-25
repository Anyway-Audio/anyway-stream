// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The Linux bridge host: a sound card that exists only in PipeWire,
//! clocked by the network through the bridge ([`PwCard`], [`PwIo`]).
//! Linux, with the crate's `pipewire` feature.
//!
//! The card is two PipeWire streams in one node group, made on a thread
//! of its own that owns every PipeWire object:
//!
//! - its **inputs** are an `Audio/Source` (programs record from it: what
//!   the bridge's feeds put on the card), and that stream **drives** the
//!   group (`node.driver`, `priority.driver` 30000, above any real sound
//!   card's), so the graph's cycles are started by the bridge's real-time
//!   thread, through [`CardIo::tick`], when the card's frame count (the
//!   line the bridge publishes) reaches each cycle: programs run at the
//!   network's rate;
//! - its **outputs** are an `Audio/Sink` (programs play to it: what the
//!   bridge's sends send), in the same `node.group`, so the same driver
//!   runs it.
//!
//! A cycle is 5 packets of a millisecond (240 frames at 48 kHz); the card
//! reads its outputs and writes its inputs a cycle and two packets from
//! its present frame ([`CardIo::input_lead`], [`CardIo::output_lag`]).
//!
//! **When the bridge is off the card** (its real-time thread stopped for
//! a move, parked for a remake, attaching the card again, or not started
//! yet), nothing ticks: the card's thread then starts the cycles itself,
//! from a timer of half a cycle's period, paced by the line (the time and
//! frame of the real-time thread's last start, run on at the card's
//! rate), not by the timer's fires. The bridge says when it goes off
//! ([`CardIo::off_card`]); a stall that says nothing (no tick for two
//! cycles) hands over too. Only one side starts a cycle at a time, each
//! going on from the other's last frame ([`Handover`]). The group is never
//! without cycles for more than about two cycles (10 ms) while its driving
//! stream streams; the fallback's cycles carry silence to the programs
//! recording (counted as missing input), and what programs play goes
//! nowhere. The streams themselves are absent only while the card's
//! thread makes them again (a move, a remake, a resize), and the programs
//! using them are disconnected then anyway.
//!
//! **Rate mismatch.** The card offers every
//! rate a stream is sent at. Under match the bridge asks the host's survey
//! of PipeWire ([`CardHost::may_move`], on a thread of its own: the
//! bridge's passes never wait for it), then moves the card with its
//! real-time thread stopped ([`CardHost::set_rate`]): the streams are made
//! again at the new rate with `node.force-rate`, **which disconnects every
//! program recording from or playing to the card** ([`MATCH_DISCONNECTS`],
//! for the host's start line). The force is probed for 2 s from the
//! graph's first reading, and the card must stream within 5 s of being
//! made; if not, the card is made again without the force, with the
//! bridge's real-time thread parked ([`CardHost::remake`]), and that is
//! told ([`CardNews::NotTaken`], [`CardNews::NotStarted`]). A match lost
//! and regained, and a card that does not drive its graph, are told too.
//!
//! **Taking a stream down** (a move, a remake, a resize, the end), on the
//! card's thread: the timers go first (they hold a stream's pointer), then
//! the real-time side's pointer to the driving stream is cleared and the
//! thread waits until that side is out of any use of it, then each stream
//! is disconnected (PipeWire starts no `process` call on it from then on),
//! then its listener is dropped (its callbacks cleared under the data
//! loop's lock), then the stream.
//!
//! **Giving up.** When the card's thread does not answer the owner within
//! 5 s (a card being made, made again or resized before start), the card
//! is taken down: the
//! thread is asked to stop (it takes down anything it made, now or once it
//! gets to it), and the host's trouble says why from then on. So the
//! owner and the card's thread never disagree on the card's rate or rings,
//! and a card [`PwCard::new`] gave up on leaves nothing in PipeWire. Each
//! card's two nodes have a `node.group` of their own, so no two cards (a
//! retry, say) ever share one.
//!
//! What this host does not do yet: it shows no channel names (PipeWire
//! names a stream's ports by their positions; the names given are kept);
//! it does not come back after PipeWire restarts (its trouble says so);
//! it does not write PipeWire's driver clock (`spa_io_clock`: the graph's
//! followers see the trigger's time and a `rate_diff` of 1).
//!
//! What was run against a PipeWire daemon (1.6.12, by 2026-12-17; the
//! steps are in `docs/linux-sound-card.md`): the card made and taken down
//! (L1), a feed and a send with programs on it (L2), the move to a
//! stream's rate (B7), and the graph's rate that a driving stream reads
//! (`pw_time.rate`), which is the graph's own though the card writes no
//! clock (L3). Not run yet: a graph that stays at its rate (L3b), and the
//! remake and the resize with a sound card in the group (L4) and with a
//! send running (B4).

use std::cell::{BorrowMutError, Cell, RefCell, RefMut};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::task::Poll;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ::pipewire as pw;
use anyway_stream::net::local_now_ns;
use anyway_stream::ring::{ring, RingReader, RingWriter};
use pw::properties::properties;
use pw::spa;

use super::pacing::{quantum_for, CardTiming, Cursor, Cycler, Handover};
use super::probe::NotDriving;
use super::survey::FORCE_RATE;
use super::watch::{first_answer, survey_on_a_thread, HostWatch, SurveyAsk, Unmade};
use crate::host::{CardError, CardHost, CardNews, OwnError};
use crate::line::{CardHealth, CardIo, Reattach, Reattached, Stale};
use crate::rules::{MatchRefusal, CARD_RATE};

/// What a host program says at its start under
/// [`RateMismatch::Match`](crate::RateMismatch::Match) on this card,
/// where a move makes the card's streams again.
pub const MATCH_DISCONNECTS: &str = "Under --rate-mismatch match the card may move once, to \
     the first stream's rate: PipeWire's node is then made again, and every program \
     recording from or playing to the card is disconnected.";

/// Above any real sound card's, so this card starts the cycles of every
/// graph it is part of.
const PRIORITY: &str = "30000";

/// The most channels a side can have: one interleaved stream
/// (`SPA_AUDIO_MAX_CHANNELS`).
const MOST_CHANNELS: usize = 64;

/// Frames each of the card's rings holds: far more than a cycle and its
/// margins at any rate (1,344 at 192 kHz).
const RING_FRAMES: usize = 16_384;

/// The card's frame count before the first line is published.
const FIRST_FRAME: f64 = 1_048_576.0;

/// How long the card's thread has to make its streams: past this the card
/// is given up (see the module's notes).
const MADE_WAIT: Duration = Duration::from_secs(5);

/// How long one reattach waits for the card's thread (it waits again at
/// the next, see [`PwIo::reattach`]).
const REATTACH_WAIT: Duration = Duration::from_secs(1);

/// How long the card's thread has to stop once asked, before it is left
/// to stop on its own.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// Numbers each card of this process, for a `node.group` of its own.
static CARDS: AtomicU32 = AtomicU32::new(0);

/// How often the card's thread looks at the graph's rate to keep the
/// cycle it forces in the graph's frames.
const QUANTUM_LOOK: Duration = Duration::from_millis(20);

/// How [`PwCard`] is made: its name, its channels, the rate it starts at,
/// and whether a move under match overrides other programs using
/// PipeWire (`--force-shared-rate`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PwCardConfig {
    /// What the desktop shows (`node.description`); the nodes are named
    /// from it, with " inputs" and " outputs".
    pub name: String,
    /// (inputs, outputs) at start.
    pub channels: (usize, usize),
    /// The rate it starts at, in Hz.
    pub rate: u32,
    /// A move under match goes ahead although other programs use
    /// PipeWire (the user's own `clock.force-rate` still wins).
    pub force_shared_rate: bool,
}

impl Default for PwCardConfig {
    /// "Anyway Card", 2 in and 2 out, at 48 kHz, not forcing a shared
    /// graph.
    fn default() -> PwCardConfig {
        PwCardConfig {
            name: "Anyway Card".into(),
            channels: (2, 2),
            rate: CARD_RATE,
            force_shared_rate: false,
        }
    }
}

impl PwCardConfig {
    /// The default, named `name`.
    pub fn named(name: impl Into<String>) -> PwCardConfig {
        PwCardConfig {
            name: name.into(),
            ..PwCardConfig::default()
        }
    }
}

/// What the card's thread is asked.
enum Ask {
    /// Make the streams again at `rate`, with `node.force-rate` if
    /// `force`; the same rings.
    Make {
        rate: u32,
        force: Option<u32>,
        reply: mpsc::Sender<Result<(), String>>,
    },
    /// Make the streams again at (inputs, outputs), with new rings whose
    /// real-time ends come back.
    Resize {
        width: (usize, usize),
        reply: mpsc::Sender<Result<IoEnds, String>>,
    },
    Stop,
}

/// The real-time side's ends of the card's rings.
struct IoEnds {
    /// The card's inputs, as the bridge writes them.
    inputs: RingWriter,
    /// The card's outputs, as the bridge reads them.
    outputs: RingReader,
}

/// What the host, its real-time side, the card's thread and PipeWire's
/// data thread share: atomics only, but for the trouble's words.
struct Shared {
    /// The driving stream while it streams; null otherwise. The card's
    /// thread clears it, then waits until the handover's claim is not
    /// held, before it frees the stream.
    driver: AtomicPtr<pw::sys::pw_stream>,
    /// Who starts the cycles, the claim to start one (held while the
    /// driving stream's pointer is used), and the cycle started last.
    handover: Handover,
    /// The graph's rate as the card last read it (0: not known).
    graph_rate: AtomicU32,
    /// The card's rate, cycle and margin.
    rate: AtomicU32,
    cycle: AtomicU32,
    margin: AtomicU32,
    /// Bumped by a resize after start: the real-time side is stale until
    /// it attaches again with the same.
    generation: AtomicU32,
    /// (inputs << 32 | outputs) asked last.
    width: AtomicU64,
    /// Input frames programs were handed before the bridge wrote them.
    input_missing: AtomicU64,
    /// The card drives its graph (no run of cycles without).
    driving: AtomicBool,
    /// A run of cycles not driving was reached, not yet told.
    not_driving_news: AtomicBool,
    /// The card was given up: its trouble stays.
    dead: AtomicBool,
    /// A remake asked through `PwCardHooks::ask_remake` (feature
    /// `test-support`), not made yet.
    remake_asked: AtomicBool,
    /// What is wrong with the card, in words.
    trouble: Mutex<Option<String>>,
}

impl Shared {
    fn new(config: &PwCardConfig) -> Shared {
        let timing = CardTiming::at(config.rate);
        Shared {
            driver: AtomicPtr::new(std::ptr::null_mut()),
            handover: Handover::default(),
            graph_rate: AtomicU32::new(0),
            rate: AtomicU32::new(config.rate),
            cycle: AtomicU32::new(timing.cycle),
            margin: AtomicU32::new(timing.margin),
            generation: AtomicU32::new(0),
            width: AtomicU64::new(pack(config.channels)),
            input_missing: AtomicU64::new(0),
            driving: AtomicBool::new(true),
            not_driving_news: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            remake_asked: AtomicBool::new(false),
            trouble: Mutex::new(None),
        }
    }

    /// Says what is wrong, unless the card was given up: then why it was
    /// stays (looked at under the trouble's lock, as [`Shared::give_up`]
    /// sets it).
    fn set_trouble_unless_dead(&self, words: String) {
        let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.dead.load(Ordering::SeqCst) {
            *trouble = Some(words);
        }
    }

    /// Clears the trouble, unless the card was given up (looked at under
    /// the same lock its words are set under, so a late success on the
    /// card's thread never clears why it was).
    fn clear_trouble(&self) {
        let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.dead.load(Ordering::SeqCst) {
            *trouble = None;
        }
    }

    /// Gives the card up: its trouble says `words` from now on.
    fn give_up(&self, words: String) {
        let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.dead.swap(true, Ordering::SeqCst) {
            *trouble = Some(words);
        }
    }

    fn trouble(&self) -> Option<String> {
        self.trouble
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Takes the driving stream from the real-time side: once this
    /// returns, that side is not using it and will not again.
    fn withdraw_driver(&self) {
        self.driver.store(std::ptr::null_mut(), Ordering::SeqCst);
        while self.handover.claimed() {
            std::hint::spin_loop();
        }
    }
}

fn pack((inputs, outputs): (usize, usize)) -> u64 {
    ((inputs as u64) << 32) | (outputs as u64 & 0xffff_ffff)
}

fn unpack(packed: u64) -> (usize, usize) {
    ((packed >> 32) as usize, (packed & 0xffff_ffff) as usize)
}

/// The Linux bridge host: the card's owner side, a handle to the card's
/// thread (see the module's notes). Made with [`PwCard::new`], or
/// [`CardHost::own`] for the default [`PwCardConfig`].
pub struct PwCard {
    shared: Arc<Shared>,
    asks: pw::channel::Sender<Ask>,
    thread: Option<JoinHandle<()>>,
    channels: (usize, usize),
    /// The real-time side's ends of the rings, until [`CardHost::io`].
    ends: Option<IoEnds>,
    handed: bool,
    /// (side: 'i' or 'o', channel from 1) to name: kept, not shown.
    names: BTreeMap<(char, u32), String>,
    force_shared_rate: bool,
    survey: SurveyAsk,
    /// What the last survey's yes overrode, told after the move.
    overridden: Vec<String>,
    watch: HostWatch,
    remakes: u64,
}

impl std::fmt::Debug for PwCard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PwCard")
            .field("channels", &self.channels)
            .field("rate", &self.shared.rate.load(Ordering::Relaxed))
            .field("remakes", &self.remakes)
            .finish_non_exhaustive()
    }
}

/// A handle on a [`PwCard`] that stays with the caller once the card is
/// owned by a bridge ([`PwCard::hooks`]), for a bench: the fallback's
/// count, and a remake on demand. Feature `test-support`: outside the
/// crate's stability promise.
#[cfg(feature = "test-support")]
#[derive(Clone)]
pub struct PwCardHooks {
    shared: Arc<Shared>,
}

#[cfg(feature = "test-support")]
impl std::fmt::Debug for PwCardHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PwCardHooks")
            .field("fallback_cycles", &self.fallback_cycles())
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "test-support")]
impl PwCardHooks {
    /// As [`PwCard::fallback_cycles`].
    pub fn fallback_cycles(&self) -> u64 {
        self.shared.handover.fallback_cycles()
    }

    /// Asks for the card to be made again, as after a force the graph did
    /// not take: the bridge parks its real-time thread (its sends and
    /// feeds kept: to them it is a stall), the card's streams are made
    /// again at its rate **without** a force (a forced card's force goes,
    /// and its match is no longer probed nor told: no force is set without
    /// a survey), and the bridge goes on; counted in
    /// [`BridgeState::remakes`](crate::BridgeState::remakes). Every program
    /// using the card is disconnected. Made on a later pass of the
    /// bridge's main thread; asked twice before then, made once.
    pub fn ask_remake(&self) {
        self.shared.remake_asked.store(true, Ordering::SeqCst);
    }
}

impl PwCard {
    /// Makes the card in PipeWire as `config` says, on a thread of its
    /// own, and waits (up to 5 s) until its streams exist.
    /// [`OwnError::Missing`] when PipeWire cannot be reached.
    pub fn new(config: PwCardConfig) -> Result<PwCard, OwnError> {
        if config.channels.0 > MOST_CHANNELS || config.channels.1 > MOST_CHANNELS {
            return Err(OwnError::Other(format!(
                "the card has at most {MOST_CHANNELS} channels a side"
            )));
        }
        let shared = Arc::new(Shared::new(&config));
        let (asks, asked) = pw::channel::channel::<Ask>();
        let (first, made) = mpsc::channel();
        let plan = Plan {
            name: config.name.clone(),
            group: format!(
                "anyway-card-{}-{}",
                std::process::id(),
                CARDS.fetch_add(1, Ordering::Relaxed)
            ),
            rate: config.rate,
            force: None,
            width: config.channels,
        };
        let thread = std::thread::Builder::new()
            .name("anyway-pw-card".into())
            .spawn({
                let shared = shared.clone();
                move || run(plan, shared, asked, first)
            })
            .map_err(|error| OwnError::Other(error.to_string()))?;
        let mut thread = Some(thread);
        let ends = first_answer(&made, MADE_WAIT, || {
            stop_thread(&asks, thread.take());
        })?;
        Ok(PwCard {
            shared,
            asks,
            thread,
            channels: config.channels,
            ends: Some(ends),
            handed: false,
            names: BTreeMap::new(),
            force_shared_rate: config.force_shared_rate,
            survey: SurveyAsk::default(),
            overridden: Vec::new(),
            watch: HostWatch::default(),
            remakes: 0,
        })
    }

    /// The names given to the card's channels, kept (not shown in
    /// PipeWire yet): ('i' or 'o', channel from 1) to name.
    pub fn names(&self) -> &BTreeMap<(char, u32), String> {
        &self.names
    }

    /// Cycles the card's thread started itself while the bridge was off
    /// the card (see the module's notes).
    pub fn fallback_cycles(&self) -> u64 {
        self.shared.handover.fallback_cycles()
    }

    /// A handle that stays with the caller once the card is owned by a
    /// bridge, for a bench: its counts, and a remake on demand. Feature
    /// `test-support`: outside the crate's stability promise.
    #[cfg(feature = "test-support")]
    pub fn hooks(&self) -> PwCardHooks {
        PwCardHooks {
            shared: self.shared.clone(),
        }
    }

    /// Asks the card's thread to make the streams again at `rate`, forced
    /// or not, and waits for it; gives the card up if it does not answer.
    fn make(&self, rate: u32, force: Option<u32>) -> Result<(), CardError> {
        let (reply, made) = mpsc::channel();
        ask(
            &self.shared,
            &self.asks,
            Ask::Make { rate, force, reply },
            &made,
        )
    }

    /// Reads the card's graph and its driving into the watch.
    fn look(&mut self) {
        let graph = self.shared.graph_rate.load(Ordering::Relaxed);
        self.watch.see(local_now_ns(), graph);
        if self.shared.not_driving_news.swap(false, Ordering::Relaxed) {
            self.watch.not_driving();
        }
    }
}

impl Drop for PwCard {
    fn drop(&mut self) {
        stop_thread(&self.asks, self.thread.take());
    }
}

/// Asks the card's thread to stop, and joins it if it does within
/// [`STOP_WAIT`]; otherwise it is left to stop on its own, which it does
/// (taking down anything it made) once it gets to the ask.
fn stop_thread(asks: &pw::channel::Sender<Ask>, thread: Option<JoinHandle<()>>) {
    let _ = asks.send(Ask::Stop);
    let Some(thread) = thread else {
        return;
    };
    let since = Instant::now();
    while !thread.is_finished() && since.elapsed() < STOP_WAIT {
        std::thread::sleep(Duration::from_millis(2));
    }
    if thread.is_finished() {
        let _ = thread.join();
    }
}

/// Sends `asked` to the card's thread and waits for its answer on `made`.
/// A card already given up refuses at once; one whose thread does not
/// answer within [`MADE_WAIT`] is given up (see the module's notes), and
/// its thread asked to stop.
fn ask<T>(
    shared: &Shared,
    asks: &pw::channel::Sender<Ask>,
    asked: Ask,
    made: &mpsc::Receiver<Result<T, String>>,
) -> Result<T, CardError> {
    if shared.dead.load(Ordering::SeqCst) {
        return Err(CardError::other(
            shared
                .trouble()
                .unwrap_or_else(|| "the card was taken down".into()),
        ));
    }
    if asks.send(asked).is_err() {
        shared.give_up("the card's thread stopped".into());
        return Err(CardError::other("the card's thread stopped"));
    }
    match made.recv_timeout(MADE_WAIT) {
        Ok(Ok(made)) => Ok(made),
        Ok(Err(words)) => Err(CardError::other(words)),
        Err(_) => {
            let words = format!(
                "PipeWire did not make the card again within {} s, so the card was taken down",
                MADE_WAIT.as_secs()
            );
            shared.give_up(words.clone());
            let _ = asks.send(Ask::Stop);
            Err(CardError::other(words))
        }
    }
}

impl CardHost for PwCard {
    type Io = PwIo;

    /// The default [`PwCardConfig`].
    fn own() -> Result<PwCard, OwnError> {
        PwCard::new(PwCardConfig::default())
    }

    fn channels(&self) -> (usize, usize) {
        self.channels
    }

    /// 64 (one interleaved stream a side).
    fn most_channels(&self) -> usize {
        MOST_CHANNELS
    }

    /// Before start the streams are made again at the size, waited for
    /// (5 s); after start the real-time side goes stale at once and makes
    /// them again as it attaches again.
    fn set_channels(&mut self, inputs: usize, outputs: usize) -> Result<(), CardError> {
        if inputs > MOST_CHANNELS || outputs > MOST_CHANNELS {
            return Err(CardError::refused(format!(
                "the card has at most {MOST_CHANNELS} channels a side"
            )));
        }
        let width = (inputs, outputs);
        self.shared.width.store(pack(width), Ordering::SeqCst);
        if self.handed {
            self.shared.generation.fetch_add(1, Ordering::SeqCst);
            self.channels = width;
            return Ok(());
        }
        let (reply, made) = mpsc::channel();
        match ask(
            &self.shared,
            &self.asks,
            Ask::Resize { width, reply },
            &made,
        ) {
            Ok(ends) => {
                self.ends = Some(ends);
                self.channels = width;
                Ok(())
            }
            Err(error) => {
                if self.shared.dead.load(Ordering::SeqCst) {
                    self.ends = None;
                }
                Err(error)
            }
        }
    }

    /// Kept, and not shown in PipeWire yet (see the module's notes).
    fn set_names(
        &mut self,
        inputs: &[(u32, String)],
        outputs: &[(u32, String)],
    ) -> Result<(), CardError> {
        for (side, named) in [('i', inputs), ('o', outputs)] {
            for (channel, name) in named {
                match name.is_empty() {
                    true => self.names.remove(&(side, *channel)),
                    false => self.names.insert((side, *channel), name.clone()),
                };
            }
        }
        Ok(())
    }

    fn clear_names(&mut self) -> Result<(), CardError> {
        self.names.clear();
        Ok(())
    }

    fn rate(&self) -> u32 {
        self.shared.rate.load(Ordering::Relaxed)
    }

    /// Makes the streams again at `rate`: before start without forcing
    /// the graph (`node.rate` asks for it); at a move after start with
    /// `node.force-rate`, probed from then on, and counted as a remake
    /// (the programs using the card are disconnected). If the streams
    /// cannot be made at `rate`, they are made again at the rate they had
    /// and the error says why ([`CardError::Other`]); if the card's thread
    /// does not answer, the card is given up (see the module's notes).
    fn set_rate(&mut self, rate: u32) -> Result<(), CardError> {
        let was = self.rate();
        if rate == was {
            return Ok(());
        }
        if !self.offers(rate) {
            return Err(CardError::refused(format!(
                "the card does not run at {rate} Hz"
            )));
        }
        let force = self.handed.then_some(rate);
        let overridden = std::mem::take(&mut self.overridden);
        match self.make(rate, force) {
            Ok(()) => {
                if self.handed {
                    self.remakes += 1;
                    self.watch.forced(rate, local_now_ns());
                    self.watch.overridden(overridden);
                }
                Ok(())
            }
            Err(error) => {
                self.watch.unforced();
                // The thread answered no: the card is made again at the
                // rate it had (which disconnects its programs too). A card
                // given up is not.
                if !self.shared.dead.load(Ordering::SeqCst)
                    && self.make(was, None).is_ok()
                    && self.handed
                {
                    self.remakes += 1;
                }
                Err(error)
            }
        }
    }

    /// Every rate a stream is sent at: whether PipeWire takes it is
    /// probed after the move.
    fn offers(&self, rate: u32) -> bool {
        anyway_stream::send_session::SEND_RATES.contains(&rate)
    }

    /// The survey of PipeWire, on a thread of its own: pending until it
    /// answers (up to 2 s), then its answer, once. What a yes overrode
    /// (`force_shared_rate`) is told after the move
    /// ([`CardNews::SharedGraphOverridden`]).
    fn may_move(&mut self, rate: u32) -> Poll<Result<(), MatchRefusal>> {
        // A yes not followed by its move is not told with a later one.
        self.overridden.clear();
        let force_shared = self.force_shared_rate;
        let answer = self.survey.poll(rate, local_now_ns(), || {
            survey_on_a_thread(move || super::judge(force_shared))
        });
        answer.map(|answer| {
            answer.map(|overridden| {
                self.overridden = overridden;
            })
        })
    }

    /// After a move whose force the graph did not take within 2 s, or a
    /// card that did not start within 5 s. If the bridge has stopped by
    /// itself it is never asked: the forced card stays (its cycles started
    /// by the card's own thread) until the host is dropped.
    /// Also when a bench asked for one (`PwCardHooks::ask_remake`).
    fn remake_due(&mut self) -> bool {
        self.look();
        self.watch.remake_due() || self.shared.remake_asked.load(Ordering::SeqCst)
    }

    /// Makes the streams again at the card's rate without the force,
    /// whatever asked for it (a remake a bench asked for too: a force is
    /// set only after a survey said yes, at a move).
    fn remake(&mut self) -> Result<(), CardError> {
        self.shared.remake_asked.store(false, Ordering::SeqCst);
        match self.make(self.rate(), None) {
            Ok(()) => {
                self.remakes += 1;
                // A remake due is told; one asked by a bench of a forced
                // card ends its probe, as the force is gone.
                self.watch.remade();
                Ok(())
            }
            Err(error) => {
                self.watch.remake_failed();
                self.shared.set_trouble_unless_dead(format!(
                    "the card could not be made again without the force: {error}"
                ));
                Err(error)
            }
        }
    }

    fn remakes(&self) -> u64 {
        self.remakes
    }

    fn news(&mut self) -> Option<CardNews> {
        self.look();
        self.watch.news()
    }

    fn io(&mut self) -> Result<PwIo, CardError> {
        let ends = self
            .ends
            .take()
            .ok_or_else(|| CardError::other("the card was handed over already"))?;
        self.handed = true;
        Ok(PwIo {
            shared: self.shared.clone(),
            asks: self.asks.clone(),
            generation: self.shared.generation.load(Ordering::SeqCst),
            channels: self.channels,
            inputs: RefCell::new(ends.inputs),
            outputs: RefCell::new(ends.outputs),
            line: Cell::new((local_now_ns(), FIRST_FRAME, 1.0)),
            rate: Cell::new(self.rate()),
            cycler: Cell::new(Cycler::default()),
            not_driving: Cell::new(NotDriving::default()),
            pending: None,
        })
    }

    fn trouble(&mut self) -> Option<CardError> {
        self.shared.trouble().map(CardError::other)
    }
}

/// The card's real-time side ([`CardIo`]): its frame count is the line
/// the bridge publishes, and it starts PipeWire's cycles from it.
pub struct PwIo {
    shared: Arc<Shared>,
    /// To the card's thread: only to attach again, off real time.
    asks: pw::channel::Sender<Ask>,
    generation: u32,
    channels: (usize, usize),
    inputs: RefCell<RingWriter>,
    outputs: RefCell<RingReader>,
    /// The line it follows: (local ns, frame, ratio).
    line: Cell<(i64, f64, f64)>,
    /// The rate its frames were counted at last.
    rate: Cell<u32>,
    cycler: Cell<Cycler>,
    not_driving: Cell<NotDriving>,
    /// A reattach the card's thread has not answered yet: where its
    /// answer comes, the size and the generation it was asked for.
    pending: Option<Pending>,
}

/// A resize asked by a reattach, not answered yet.
struct Pending {
    answer: mpsc::Receiver<Result<IoEnds, String>>,
    width: (usize, usize),
    generation: u32,
}

impl std::fmt::Debug for PwIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PwIo")
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

impl PwIo {
    fn stale(&self) -> bool {
        self.shared.generation.load(Ordering::Acquire) != self.generation
    }
}

impl CardIo for PwIo {
    fn channels(&self) -> (usize, usize) {
        self.channels
    }

    /// A cycle and two packets.
    fn input_lead(&self) -> u32 {
        self.shared.margin.load(Ordering::Relaxed)
    }

    /// A cycle and two packets.
    fn output_lag(&self) -> u32 {
        self.shared.margin.load(Ordering::Relaxed)
    }

    /// Starts PipeWire's cycle when the card's frame count reaches it,
    /// while the driving stream streams and drives its graph, if it gets
    /// the claim to (see the module's notes: not while the fallback starts one,
    /// nor within a cycle of the fallback's last, when the cycle stays
    /// due); after the bridge was off the card, takes up the cycles from
    /// the frame after the fallback's last. Counts a run of cycles on
    /// which it streams and does not drive. Wait-free: a compare-exchange,
    /// no lock, no memory asked for.
    fn tick(&self, now_local_ns: u64) {
        let now = now_local_ns as i64;
        let cycle = self.shared.cycle.load(Ordering::Relaxed);
        let handover = &self.shared.handover;
        let mut cycler = self.cycler.get();
        if let Some(next) = handover.rt_back(now, cycle) {
            cycler.resume(next);
        }
        let present = self.frame_at(now);
        let mut ticked = cycler;
        let Some(start) = ticked.due(present, cycle) else {
            self.cycler.set(ticked);
            return;
        };
        let rate = i64::from(self.shared.rate.load(Ordering::Relaxed).max(1));
        let Some(claim) = handover.rt_claim(now, i64::from(cycle) * 1_000_000_000 / rate) else {
            // The cycle stays due.
            self.cycler.set(cycler);
            return;
        };
        self.cycler.set(ticked);
        // Published before the trigger: the `process` call it starts reads
        // this cycle's frame.
        claim.publish(start);
        let stream = self.shared.driver.load(Ordering::SeqCst);
        let streaming = !stream.is_null();
        // SAFETY: the card's thread frees the stream only after it has
        // cleared `driver` and seen the claim not held (`withdraw_driver`),
        // both sequentially consistent against the claim's compare-exchange
        // and this load: so the pointer loaded here is live until the claim
        // is let go below. PipeWire allows a driving stream to be triggered
        // from another thread ("RT safe").
        let driving = streaming && unsafe { pw::sys::pw_stream_is_driving(stream) };
        if driving {
            // SAFETY: as above.
            unsafe { pw::sys::pw_stream_trigger_process(stream) };
        }
        claim.started(now, present.max(0.0) as u64);
        let mut counter = self.not_driving.get();
        if counter.cycle(streaming, driving) {
            self.shared.not_driving_news.store(true, Ordering::Relaxed);
        }
        self.not_driving.set(counter);
        self.shared.driving.store(!counter.now(), Ordering::Relaxed);
    }

    /// The bridge is off the card from now: the card's thread starts the
    /// cycles until the next tick.
    fn off_card(&self) {
        self.shared.handover.rt_off();
    }

    /// The card's frame count, on the line last published; at a new rate
    /// it goes on from where it was.
    fn frame_at(&self, local_ns: i64) -> f64 {
        let rate = self.shared.rate.load(Ordering::Relaxed);
        let (at, frame, ratio) = self.line.get();
        let counted = self.rate.get();
        let here = frame + (local_ns - at) as f64 * counted as f64 * 1e-9 * ratio;
        if rate != counted {
            self.line.set((local_ns, here, 1.0));
            self.rate.set(rate);
        }
        here
    }

    fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
        self.line.set((local_ns, frame, ratio));
    }

    fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
        if self.stale() {
            return Err(Stale);
        }
        if self.channels.0 > 0 {
            if let Ok(mut inputs) = self.inputs.try_borrow_mut() {
                inputs.put(frame as u32, samples);
            }
        }
        Ok(())
    }

    fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
        if self.stale() {
            return Err(Stale);
        }
        let width = self.channels.1;
        if width == 0 {
            return Ok(0);
        }
        let Ok(mut outputs) = self.outputs.try_borrow_mut() else {
            out.fill(0.0);
            return Ok(0);
        };
        outputs.read(frame as u32, out);
        let frames = out.len() / width;
        let real = outputs.head().map_or(0, |head| {
            (head.wrapping_sub(frame as u32) as i32).clamp(0, frames as i32) as usize
        });
        Ok(real)
    }

    fn oldest_output(&self, near: u64) -> u64 {
        let outputs = self.outputs.try_borrow();
        let Some(oldest) = outputs.ok().and_then(|outputs| outputs.oldest()) else {
            return 0;
        };
        near.saturating_add_signed(i64::from(oldest.wrapping_sub(near as u32) as i32))
    }

    fn health(&self) -> CardHealth {
        CardHealth::new(self.shared.input_missing.load(Ordering::Relaxed), false)
            .with_driven(self.shared.driving.load(Ordering::Relaxed))
    }
}

impl Reattach for PwIo {
    /// Asks the card's thread to make the streams again at the size asked
    /// last, with new rings, and waits up to 1 s for them. A slow answer
    /// is not given up on: it is unavailable for now, and the next
    /// reattach (100 ms on) waits for the same answer again rather than
    /// asking anew, so the card's thread and this side never hold
    /// different rings. A card given up by its owner is unavailable.
    fn reattach(&mut self) -> Reattached {
        if self.shared.dead.load(Ordering::SeqCst) {
            self.pending = None;
            return Reattached::Unavailable;
        }
        let pending = match self.pending.take() {
            Some(pending) => pending,
            None => {
                let generation = self.shared.generation.load(Ordering::SeqCst);
                let width = unpack(self.shared.width.load(Ordering::SeqCst));
                let (reply, answer) = mpsc::channel();
                if self.asks.send(Ask::Resize { width, reply }).is_err() {
                    return Reattached::Unavailable;
                }
                Pending {
                    answer,
                    width,
                    generation,
                }
            }
        };
        match pending.answer.recv_timeout(REATTACH_WAIT) {
            Ok(Ok(ends)) => {
                self.inputs = RefCell::new(ends.inputs);
                self.outputs = RefCell::new(ends.outputs);
                self.channels = pending.width;
                self.generation = pending.generation;
                self.cycler.set(Cycler::default());
                Reattached::Counts(pending.width.0, pending.width.1)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending = Some(pending);
                Reattached::Unavailable
            }
            // It could not, or its thread is gone: asked anew next time.
            Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => Reattached::Unavailable,
        }
    }
}

/// What the card's thread makes.
struct Plan {
    name: String,
    /// The card's own `node.group`.
    group: String,
    rate: u32,
    force: Option<u32>,
    width: (usize, usize),
}

/// State the card's thread makes and PipeWire's data thread uses, in a
/// stream's `process` callback. It is not `Send`, and is reached from the
/// data thread all the same: sound only by this rule, which the type
/// system does not check and every use here keeps. **The card's thread
/// neither borrows a `DataSide`, nor shares or drops a copy of it, while a
/// stream whose callback holds a copy is connected**: copies are made
/// ([`DataSide::share`]) before the stream connects, and dropped, with
/// the stream's listener, after it is disconnected. The data thread only
/// borrows (`try_borrow_mut`, never waiting).
struct DataSide<T>(Rc<RefCell<T>>);

impl<T> DataSide<T> {
    fn new(value: T) -> DataSide<T> {
        DataSide(Rc::new(RefCell::new(value)))
    }

    /// Another copy, for a stream's callback.
    ///
    /// # Safety
    ///
    /// Called on the card's thread while no stream holding a copy is
    /// connected (see [`DataSide`]).
    unsafe fn share(&self) -> DataSide<T> {
        DataSide(Rc::clone(&self.0))
    }

    /// The state, unless it is in use: never waits.
    fn try_borrow_mut(&self) -> Result<RefMut<'_, T>, BorrowMutError> {
        self.0.try_borrow_mut()
    }
}

/// The data thread's end of the card's inputs.
struct SourceSide {
    reader: RingReader,
    cursor: Cursor,
}

/// The data thread's end of the card's outputs.
struct SinkSide {
    writer: RingWriter,
    cursor: Cursor,
}

/// New rings at `width`: the data thread's ends, and the real-time side's.
fn rings(width: (usize, usize)) -> (DataSide<SourceSide>, DataSide<SinkSide>, IoEnds) {
    let (inputs, reader) = ring(width.0.max(1), RING_FRAMES);
    let (writer, outputs) = ring(width.1.max(1), RING_FRAMES);
    (
        DataSide::new(SourceSide {
            reader,
            cursor: Cursor::default(),
        }),
        DataSide::new(SinkSide {
            writer,
            cursor: Cursor::default(),
        }),
        IoEnds { inputs, outputs },
    )
}

/// A reply to send once the streams are made, or why not.
type Reply = Box<dyn FnOnce(Result<(), String>)>;

/// The card's thread: connects to PipeWire, makes the streams as `plan`
/// says (saying so on `first`), and makes them again as asked until asked
/// to stop.
fn run(
    mut plan: Plan,
    shared: Arc<Shared>,
    asked: pw::channel::Receiver<Ask>,
    first: mpsc::Sender<Result<IoEnds, Unmade>>,
) {
    pw::init();
    let connected = (|| {
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_rc(None)?;
        Ok::<_, pw::Error>((mainloop, context, core))
    })();
    let (mainloop, _context, core) = match connected {
        Ok(connected) => connected,
        Err(_) => {
            let _ = first.send(Err(Unmade::NoServer));
            return;
        }
    };
    let _core_listener = core
        .add_listener_local()
        .error({
            let shared = shared.clone();
            move |id, _, _, message| {
                if id == pw::core::PW_ID_CORE {
                    shared.set_trouble_unless_dead(format!("PipeWire: {message}"));
                }
            }
        })
        .register();
    let queue: Rc<RefCell<VecDeque<Ask>>> = Rc::new(RefCell::new(VecDeque::new()));
    let _asked = asked.attach(mainloop.loop_(), {
        let queue = queue.clone();
        let mainloop = mainloop.clone();
        move |ask| {
            queue.borrow_mut().push_back(ask);
            mainloop.quit();
        }
    });
    let (mut source, mut sink, ends) = rings(plan.width);
    let mut reply: Option<Reply> = Some(Box::new(move |made: Result<(), String>| {
        let _ = first.send(made.map(|()| ends).map_err(Unmade::Failed));
    }));
    let mut made = true;
    loop {
        if made {
            let context = Context {
                core: &core,
                mainloop: &mainloop,
                shared: &shared,
                queue: &queue,
            };
            if let Err(words) = make_and_run(&plan, &source, &sink, &context, reply.take()) {
                shared.set_trouble_unless_dead(words);
            }
        }
        if queue.borrow().is_empty() {
            mainloop.run();
        }
        let next = queue.borrow_mut().pop_front();
        match next {
            Some(Ask::Make {
                rate,
                force,
                reply: to,
            }) => {
                plan.rate = rate;
                plan.force = force;
                reply = Some(Box::new(move |done| {
                    let _ = to.send(done);
                }));
                made = true;
            }
            Some(Ask::Resize { width, reply: to }) => {
                plan.width = width;
                let (new_source, new_sink, ends) = rings(width);
                (source, sink) = (new_source, new_sink);
                reply = Some(Box::new(move |done: Result<(), String>| {
                    let _ = to.send(done.map(|()| ends));
                }));
                made = true;
            }
            Some(Ask::Stop) => return,
            // Woken with nothing asked: the streams stay as they are.
            None => made = false,
        }
    }
}

/// What [`make_and_run`] works in.
struct Context<'a> {
    core: &'a pw::core::CoreRc,
    mainloop: &'a pw::main_loop::MainLoopRc,
    shared: &'a Arc<Shared>,
    queue: &'a Rc<RefCell<VecDeque<Ask>>>,
}

/// The properties both streams carry.
fn common_props(
    plan: &Plan,
    class: &str,
    node: &str,
    timing: CardTiming,
) -> pw::properties::PropertiesBox {
    let rate = plan.rate;
    let cycle = timing.cycle;
    properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => class,
        *pw::keys::NODE_NAME => node,
        *pw::keys::NODE_DESCRIPTION => plan.name.as_str(),
        *pw::keys::NODE_LATENCY => format!("{cycle}/{rate}"),
        // Asked, not forced: the graph takes it only if PipeWire allows it.
        "node.rate" => format!("1/{rate}"),
        *pw::keys::NODE_ALWAYS_PROCESS => "true",
        // One driver for both, the inputs' stream; no other card's.
        "node.group" => plan.group.as_str(),
    }
}

/// The stream's format: 32-bit float at the plan's rate, `channels` wide.
fn format_pod(rate: u32, channels: usize) -> Result<Vec<u8>, pw::Error> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(rate);
    info.set_channels(channels as u32);
    let mut places = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    match channels {
        1 => places[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO,
        2 => {
            places[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            places[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        }
        _ => {
            for (index, place) in places.iter_mut().take(channels).enumerate() {
                *place = spa::sys::SPA_AUDIO_CHANNEL_START_Aux + index as u32;
            }
        }
    }
    info.set_position(places);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    Ok(spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map_err(|_| pw::Error::CreationFailed)?
    .0
    .into_inner())
}

/// The graph's rate this cycle, from the stream's own copy of the graph's
/// position: real-time safe.
fn read_graph_rate(stream: &pw::stream::Stream) -> Option<u32> {
    let mut time = std::mem::MaybeUninit::<pw::sys::pw_time>::zeroed();
    // SAFETY: the stream is the one the callback runs for, and the size
    // given is the struct's own.
    let read = unsafe {
        pw::sys::pw_stream_get_time_n(
            stream.as_raw_ptr(),
            time.as_mut_ptr(),
            std::mem::size_of::<pw::sys::pw_time>(),
        )
    };
    if read < 0 {
        return None;
    }
    // SAFETY: zeroed, then filled by PipeWire.
    let rate = unsafe { time.assume_init_ref() }.rate;
    (rate.num == 1 && rate.denom > 0).then_some(rate.denom)
}

/// Makes the card's two streams as `plan` says, replies once they are
/// connected (or with why not), runs the loop until something is asked,
/// and takes them down in order (see the module's notes).
fn make_and_run(
    plan: &Plan,
    source_side: &DataSide<SourceSide>,
    sink_side: &DataSide<SinkSide>,
    context: &Context<'_>,
    reply: Option<Reply>,
) -> Result<(), String> {
    let shared = context.shared;
    let timing = CardTiming::at(plan.rate);
    // The last stream's reading is not the new one's: cleared here, on
    // this thread, before the new stream is made.
    shared.graph_rate.store(0, Ordering::Relaxed);
    let made = make_streams(plan, source_side, sink_side, context, timing);
    let (source, sink, source_listener, sink_listener) = match made {
        Ok(made) => made,
        Err(error) => {
            let words = format!("PipeWire could not make the card: {error}");
            if let Some(reply) = reply {
                reply(Err(words.clone()));
            }
            return Err(words);
        }
    };
    if shared.rate.swap(plan.rate, Ordering::Relaxed) != plan.rate {
        // A move: the fallback's line was at the old rate.
        shared.handover.reanchor();
    }
    shared.cycle.store(timing.cycle, Ordering::Relaxed);
    shared.margin.store(timing.margin, Ordering::Relaxed);
    shared.clear_trouble();
    if let Some(reply) = reply {
        reply(Ok(()));
    }

    // The cycle forced is counted in the graph's frames, so that a cycle
    // lasts as long as the card's at another graph rate: looked at every
    // 20 ms, on this thread, and set again when it differs.
    let raw = source.as_raw_ptr();
    let forced = Cell::new(timing.cycle);
    let timer = context.mainloop.loop_().add_timer({
        let shared = shared.clone();
        let rate = plan.rate;
        move |_| {
            let graph = shared.graph_rate.load(Ordering::Relaxed);
            let quantum = quantum_for(rate, timing.cycle, graph);
            if quantum == forced.get() {
                return;
            }
            forced.set(quantum);
            let props = properties! { "node.force-quantum" => quantum.to_string() };
            // SAFETY: the stream outlives the timer (dropped first, below),
            // and this runs on this thread, where the stream is used.
            unsafe {
                pw::sys::pw_stream_update_properties(raw, props.dict().as_raw_ptr());
            }
        }
    });
    let _ = timer.update_timer(Some(QUANTUM_LOOK), Some(QUANTUM_LOOK));

    // The cycles while the bridge is off the card (see the module's
    // notes): every half cycle, the cycle the line has reached is started
    // here if the handover gives the claim (the real-time thread off, or
    // no tick for two cycles; spaced from the last start). Every time
    // compared is `local_now_ns` (CLOCK_MONOTONIC_RAW), the line's clock;
    // this timer runs on CLOCK_MONOTONIC and only wakes the fallback, so
    // its period and any slew of its clock never decide what is started.
    let cycle_ns = i64::from(timing.cycle) * 1_000_000_000 / i64::from(plan.rate);
    let fallback = context.mainloop.loop_().add_timer({
        let shared = shared.clone();
        let cycle = timing.cycle;
        let rate = plan.rate;
        move |_| {
            let stream = shared.driver.load(Ordering::SeqCst);
            // SAFETY: this thread is the one that frees the stream, and it
            // drops this timer first; a non-null `driver` is the stream
            // made here, streaming.
            if stream.is_null() || !unsafe { pw::sys::pw_stream_is_driving(stream) } {
                return;
            }
            let now = local_now_ns();
            let Some((claim, frame)) = shared.handover.fallback_claim(now, cycle, cycle_ns, rate)
            else {
                return;
            };
            // Published before the trigger, as on the real-time side.
            claim.publish(frame);
            // SAFETY: as above.
            unsafe { pw::sys::pw_stream_trigger_process(stream) };
            claim.fallback_started(now);
        }
    });
    let every = Duration::from_nanos(cycle_ns as u64 / 2);
    let _ = fallback.update_timer(Some(every), Some(every));
    if context.queue.borrow().is_empty() {
        context.mainloop.run();
    }

    // Taken down in this order: see the module's notes.
    drop(fallback);
    drop(timer);
    shared.withdraw_driver();
    let _ = source.disconnect();
    let _ = sink.disconnect();
    drop(source_listener);
    drop(sink_listener);
    drop(source);
    drop(sink);
    Ok(())
}

type Made<'c> = (
    pw::stream::StreamBox<'c>,
    pw::stream::StreamBox<'c>,
    pw::stream::StreamListener<()>,
    pw::stream::StreamListener<()>,
);

/// The two streams, listened to and connected.
fn make_streams<'c>(
    plan: &Plan,
    source_side: &DataSide<SourceSide>,
    sink_side: &DataSide<SinkSide>,
    context: &Context<'c>,
    timing: CardTiming,
) -> Result<Made<'c>, pw::Error> {
    let shared = context.shared;
    let (in_width, out_width) = (plan.width.0.max(1), plan.width.1.max(1));
    let cycle = timing.cycle;

    let mut source_props = common_props(
        plan,
        "Audio/Source",
        &format!("{} inputs", plan.name),
        timing,
    );
    source_props.insert(*pw::keys::NODE_DRIVER, "true");
    source_props.insert(*pw::keys::PRIORITY_DRIVER, PRIORITY);
    source_props.insert("node.force-quantum", cycle.to_string());
    // Under match, with the survey's leave: the explicit rate, never 0,
    // set only at creation.
    if let Some(force) = plan.force {
        source_props.insert(FORCE_RATE, force.to_string());
    }
    let source = pw::stream::StreamBox::new(context.core, "anyway-card", source_props)?;
    let sink_props = common_props(
        plan,
        "Audio/Sink",
        &format!("{} outputs", plan.name),
        timing,
    );
    let sink = pw::stream::StreamBox::new(context.core, "anyway-card", sink_props)?;

    // Runs on PipeWire's data thread: no locks, no memory asked for. The
    // `DataSide`s are reached from there by their rule.
    let raw_source = source.as_raw_ptr();
    let source_listener = source
        .add_local_listener_with_user_data(())
        .state_changed({
            let shared = shared.clone();
            move |_, _, _, state| match state {
                pw::stream::StreamState::Streaming => {
                    shared.driver.store(raw_source, Ordering::SeqCst);
                }
                state => {
                    shared.withdraw_driver();
                    if let pw::stream::StreamState::Error(words) = state {
                        shared.set_trouble_unless_dead(format!("PipeWire: {words}"));
                    }
                }
            }
        })
        .process({
            let shared = shared.clone();
            // SAFETY: before the stream connects (see `DataSide`).
            let side = unsafe { source_side.share() };
            let mut scratch: Vec<f32> = vec![0.0; 8192 * in_width];
            move |stream, _| {
                if let Some(rate) = read_graph_rate(stream) {
                    shared.graph_rate.store(rate, Ordering::Relaxed);
                }
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let requested = buffer.requested();
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let Ok(mut side) = side.try_borrow_mut() else {
                    return;
                };
                let stride = 4 * in_width;
                let want = match requested {
                    0 => cycle as usize,
                    asked => asked as usize,
                };
                let frames = match data.data() {
                    Some(bytes) => {
                        let frames = (bytes.len() / stride)
                            .min(want)
                            .min(scratch.len() / in_width);
                        let at =
                            side.cursor
                                .take(shared.handover.cycle_frame(), frames as u32, cycle);
                        let block = &mut scratch[..frames * in_width];
                        side.reader.read(at as u32, block);
                        shared
                            .input_missing
                            .store(side.reader.underrun_frames(), Ordering::Relaxed);
                        let whole = bytes.as_chunks_mut::<4>().0;
                        for (bytes, sample) in whole.iter_mut().zip(block.iter()) {
                            *bytes = sample.to_le_bytes();
                        }
                        frames
                    }
                    None => 0,
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = stride as i32;
                *chunk.size_mut() = (frames * stride) as u32;
            }
        })
        .register()?;
    let sink_listener = sink
        .add_local_listener_with_user_data(())
        .process({
            let shared = shared.clone();
            // SAFETY: before the stream connects (see `DataSide`).
            let side = unsafe { sink_side.share() };
            let mut scratch: Vec<f32> = vec![0.0; 8192 * out_width];
            move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let Ok(mut side) = side.try_borrow_mut() else {
                    return;
                };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data().and_then(|d| d.get(offset..offset + size)) else {
                    return;
                };
                let mut samples = 0;
                for (bytes, sample) in bytes.as_chunks::<4>().0.iter().zip(scratch.iter_mut()) {
                    *sample = f32::from_le_bytes(*bytes);
                    samples += 1;
                }
                let frames = samples / out_width;
                let at = side
                    .cursor
                    .take(shared.handover.cycle_frame(), frames as u32, cycle);
                side.writer.put(at as u32, &scratch[..frames * out_width]);
            }
        })
        .register()?;

    let source_format = format_pod(plan.rate, in_width)?;
    let sink_format = format_pod(plan.rate, out_width)?;
    let mut source_params =
        [spa::pod::Pod::from_bytes(&source_format).ok_or(pw::Error::CreationFailed)?];
    let mut sink_params =
        [spa::pod::Pod::from_bytes(&sink_format).ok_or(pw::Error::CreationFailed)?];
    source.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::DRIVER
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut source_params,
    )?;
    sink.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
        &mut sink_params,
    )?;
    Ok((source, sink, source_listener, sink_listener))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_pack_and_unpack() {
        assert_eq!(unpack(pack((64, 3))), (64, 3));
        assert_eq!(unpack(pack((0, 0))), (0, 0));
    }

    /// The oldest frame the card says it has is a ring behind its newest,
    /// about its present, once it ran for longer than the ring holds. In
    /// the PipeWire daemon the environment names.
    #[test]
    #[ignore = "makes nodes in the real PipeWire graph: run by hand on a bench"]
    fn the_card_says_what_its_ring_has_lost() {
        let mut card = PwCard::new(PwCardConfig::named("Anyway Card ring")).unwrap();
        card.set_rate(192_000).unwrap();
        let io = card.io().unwrap();
        for _ in 0..1_000 {
            io.tick(local_now_ns() as u64);
            std::thread::sleep(Duration::from_millis(1));
        }
        let present = io.frame_at(local_now_ns()) as i64;
        let cycle = i64::from(io.shared.cycle.load(Ordering::Relaxed));
        for near in [present - 40_000, present] {
            let oldest = io.oldest_output(near as u64) as i64;
            let ahead = oldest + RING_FRAMES as i64 - present;
            println!("measured: the newest is {ahead} frames ahead of the present, cycle {cycle}");
            assert!(ahead.abs() <= 4 * cycle, "{ahead}");
        }
    }

    /// With no program playing to it, the card's outputs are silence that it
    /// has, not frames it misses: its sends are not told as without audio
    /// (`SendState::without_audio`). In the PipeWire daemon the environment
    /// names; it needs a session manager.
    #[test]
    #[ignore = "makes nodes in the real PipeWire graph: run by hand on a bench"]
    fn a_card_nobody_plays_to_misses_no_frames() {
        let mut card = PwCard::new(PwCardConfig::named("Anyway Card unplayed")).unwrap();
        let io = card.io().unwrap();
        let lag = u64::from(io.output_lag());
        let mut out = [9.0f32; 2 * 48];
        let (mut real, mut asked) = (0, 0);
        for ms in 0..4_000 {
            let now = local_now_ns();
            io.tick(now as u64);
            // The first second starts the streams.
            if ms >= 1_000 {
                let from = (io.frame_at(now) as u64).saturating_sub(lag + 48);
                real += io.read_output(from, &mut out).unwrap();
                asked += 48;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let head = io.outputs.borrow().head();
        println!("measured: {real} of {asked} frames, the newest {head:?}, lag {lag}");
        assert!(real * 100 >= asked * 99, "{real} of {asked}");
    }

    /// The card against the PipeWire daemon of the machine running the
    /// tests: it makes two nodes in the real graph (at 48 kHz, no force),
    /// so it is not run (`--ignored` by hand, on a bench; see
    /// `docs/linux-sound-card.md`).
    #[test]
    #[ignore = "makes nodes in the real PipeWire graph: run by hand on a bench"]
    fn the_card_is_made_and_taken_down() {
        let mut card = PwCard::new(PwCardConfig::named("Anyway Card test")).unwrap();
        assert_eq!(card.channels(), (2, 2));
        card.set_channels(4, 2).unwrap();
        assert_eq!(card.channels(), (4, 2));
        let io = card.io().unwrap();
        assert_eq!(io.channels(), (4, 2));
        drop(io);
        drop(card);
    }
}
