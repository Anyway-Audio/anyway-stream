// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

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
//! **Rate mismatch (resampler-design §4.2, §5).** The card offers every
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
//! card's thread: the timer goes first (it holds a stream's pointer), then
//! the real-time side's pointer to the driving stream is cleared and the
//! thread waits until that side is out of any use of it, then each stream
//! is disconnected (PipeWire starts no `process` call on it from then on),
//! then its listener is dropped (its callbacks cleared under the data
//! loop's lock), then the stream.
//!
//! What this host does not do yet: it shows no channel names (PipeWire
//! names a stream's ports by their positions; the names given are kept);
//! it does not come back after PipeWire restarts (its trouble says so);
//! it does not write PipeWire's driver clock (`spa_io_clock`: the graph's
//! followers see the trigger's time and a `rate_diff` of 1, Linux sketch
//! §3). None of it was run against a PipeWire daemon: see
//! `docs/linux-sound-card.md` for the bench steps.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::task::Poll;
use std::thread::JoinHandle;
use std::time::Duration;

use ::pipewire as pw;
use paradiso::net::local_now_ns;
use paradiso::ring::{ring, RingReader, RingWriter};
use pw::properties::properties;
use pw::spa;

use super::pacing::{quantum_for, CardTiming, Cursor, Cycler};
use super::probe::NotDriving;
use super::survey::FORCE_RATE;
use super::watch::{HostWatch, Judged, SurveyAsk};
use crate::host::{CardError, CardHost, CardNews, OwnError};
use crate::line::{CardHealth, CardIo, Reattach, Reattached, Stale};
use crate::rules::{MatchRefusal, CARD_RATE};

/// What a host program says at its start under
/// [`RateMismatch::Match`](crate::RateMismatch::Match) on this card
/// (resampler-design §4.2): a move makes the card's streams again.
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

/// How long the card's thread has to make its streams.
const MADE_WAIT: Duration = Duration::from_secs(5);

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
    /// "Paradiso bridge", 2 in and 2 out, at 48 kHz, not forcing a shared
    /// graph.
    fn default() -> PwCardConfig {
        PwCardConfig {
            name: "Paradiso bridge".into(),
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
    /// thread clears it, then waits for `in_trigger` to be false, before
    /// it frees the stream.
    driver: AtomicPtr<pw::sys::pw_stream>,
    /// Set by the real-time side while it uses `driver`.
    in_trigger: AtomicBool,
    /// The graph's rate as the card last read it (0: not known).
    graph_rate: AtomicU32,
    /// The card's rate, cycle and margin.
    rate: AtomicU32,
    cycle: AtomicU32,
    margin: AtomicU32,
    /// The first frame of the cycle started last.
    cycle_frame: AtomicU64,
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
    /// What is wrong with the card, in words.
    trouble: Mutex<Option<String>>,
}

impl Shared {
    fn new(config: &PwCardConfig) -> Shared {
        let timing = CardTiming::at(config.rate);
        Shared {
            driver: AtomicPtr::new(std::ptr::null_mut()),
            in_trigger: AtomicBool::new(false),
            graph_rate: AtomicU32::new(0),
            rate: AtomicU32::new(config.rate),
            cycle: AtomicU32::new(timing.cycle),
            margin: AtomicU32::new(timing.margin),
            cycle_frame: AtomicU64::new(0),
            generation: AtomicU32::new(0),
            width: AtomicU64::new(pack(config.channels)),
            input_missing: AtomicU64::new(0),
            driving: AtomicBool::new(true),
            not_driving_news: AtomicBool::new(false),
            trouble: Mutex::new(None),
        }
    }

    fn set_trouble(&self, words: Option<String>) {
        *self.trouble.lock().unwrap_or_else(PoisonError::into_inner) = words;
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
        while self.in_trigger.load(Ordering::SeqCst) {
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
            rate: config.rate,
            force: None,
            width: config.channels,
        };
        let thread = std::thread::Builder::new()
            .name("paradiso-pw-card".into())
            .spawn({
                let shared = shared.clone();
                move || run(plan, shared, asked, first)
            })
            .map_err(|error| OwnError::Other(error.to_string()))?;
        let ends = match made.recv_timeout(MADE_WAIT) {
            Ok(Ok(ends)) => ends,
            Ok(Err(Unmade::NoServer)) => return Err(OwnError::Missing),
            Ok(Err(Unmade::Failed(words))) => return Err(OwnError::Other(words)),
            Err(_) => {
                return Err(OwnError::Other(
                    "PipeWire did not make the card within 5 s".into(),
                ))
            }
        };
        Ok(PwCard {
            shared,
            asks,
            thread: Some(thread),
            channels: config.channels,
            ends: Some(ends),
            handed: false,
            names: BTreeMap::new(),
            force_shared_rate: config.force_shared_rate,
            survey: SurveyAsk::default(),
            watch: HostWatch::default(),
            remakes: 0,
        })
    }

    /// The names given to the card's channels, kept (not shown in
    /// PipeWire yet): ('i' or 'o', channel from 1) to name.
    pub fn names(&self) -> &BTreeMap<(char, u32), String> {
        &self.names
    }

    /// Asks the card's thread to make the streams again at `rate`, forced
    /// or not, and waits for it.
    fn make(&self, rate: u32, force: Option<u32>) -> Result<(), CardError> {
        let (reply, made) = mpsc::channel();
        self.asks
            .send(Ask::Make { rate, force, reply })
            .map_err(|_| CardError::other("the card's thread stopped"))?;
        match made.recv_timeout(MADE_WAIT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(words)) => Err(CardError::other(words)),
            Err(_) => Err(CardError::other(
                "PipeWire did not make the card again within 5 s",
            )),
        }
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
        let _ = self.asks.send(Ask::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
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
        self.asks
            .send(Ask::Resize { width, reply })
            .map_err(|_| CardError::other("the card's thread stopped"))?;
        match made.recv_timeout(MADE_WAIT) {
            Ok(Ok(ends)) => {
                self.ends = Some(ends);
                self.channels = width;
                Ok(())
            }
            Ok(Err(words)) => Err(CardError::other(words)),
            Err(_) => Err(CardError::timed_out()),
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
    /// and the error says why ([`CardError::Other`]).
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
        match self.make(rate, force) {
            Ok(()) => {
                if self.handed {
                    self.remakes += 1;
                    self.watch.forced(rate, local_now_ns());
                }
                Ok(())
            }
            Err(error) => {
                let _ = self.make(was, None);
                self.watch.unforced();
                Err(error)
            }
        }
    }

    /// Every rate a stream is sent at: whether PipeWire takes it is
    /// probed after the move.
    fn offers(&self, rate: u32) -> bool {
        paradiso::send_session::SEND_RATES.contains(&rate)
    }

    /// The survey of PipeWire (§5.2), on a thread of its own: pending
    /// until it answers (up to 2 s), then its answer, once.
    fn may_move(&mut self, rate: u32) -> Poll<Result<(), MatchRefusal>> {
        let force_shared = self.force_shared_rate;
        self.survey.poll(rate, local_now_ns(), || {
            let (answer, answers) = mpsc::channel::<Judged>();
            let _ = std::thread::Builder::new()
                .name("paradiso-pw-survey".into())
                .spawn(move || {
                    let _ = answer.send(super::judge(force_shared));
                });
            answers
        })
    }

    /// After a move whose force the graph did not take within 2 s, or a
    /// card that did not start within 5 s (§5.4, PM ruling on review I3).
    fn remake_due(&mut self) -> bool {
        self.look();
        self.watch.remake_due()
    }

    /// Makes the streams again at the card's rate without the force.
    fn remake(&mut self) -> Result<(), CardError> {
        match self.make(self.rate(), None) {
            Ok(()) => {
                self.remakes += 1;
                self.watch.remade();
                Ok(())
            }
            Err(error) => {
                self.watch.remake_failed();
                self.shared.set_trouble(Some(format!(
                    "the card could not be made again without the force: {error}"
                )));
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
    /// while the driving stream streams and drives its graph; counts a
    /// run of cycles on which it streams and does not drive.
    fn tick(&self, now_local_ns: u64) {
        let present = self.frame_at(now_local_ns as i64);
        let cycle = self.shared.cycle.load(Ordering::Relaxed);
        let mut cycler = self.cycler.get();
        let due = cycler.due(present, cycle);
        self.cycler.set(cycler);
        let Some(start) = due else {
            return;
        };
        self.shared.cycle_frame.store(start, Ordering::Release);
        self.shared.in_trigger.store(true, Ordering::SeqCst);
        let stream = self.shared.driver.load(Ordering::SeqCst);
        let streaming = !stream.is_null();
        // SAFETY: the card's thread frees the stream only after it has
        // cleared `driver` and seen `in_trigger` false (`withdraw_driver`),
        // both sequentially consistent: so the pointer loaded here is live
        // until `in_trigger` is cleared below. PipeWire allows a driving
        // stream to be triggered from another thread ("RT safe").
        let driving = streaming && unsafe { pw::sys::pw_stream_is_driving(stream) };
        if driving {
            // SAFETY: as above.
            unsafe { pw::sys::pw_stream_trigger_process(stream) };
        }
        self.shared.in_trigger.store(false, Ordering::SeqCst);
        let mut counter = self.not_driving.get();
        if counter.cycle(streaming, driving) {
            self.shared.not_driving_news.store(true, Ordering::Relaxed);
        }
        self.not_driving.set(counter);
        self.shared.driving.store(!counter.now(), Ordering::Relaxed);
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

    fn health(&self) -> CardHealth {
        CardHealth::new(self.shared.input_missing.load(Ordering::Relaxed), false)
            .with_driven(self.shared.driving.load(Ordering::Relaxed))
    }
}

impl Reattach for PwIo {
    /// Asks the card's thread to make the streams again at the size asked
    /// last, with new rings, and waits (up to 5 s); unavailable if it
    /// could not.
    fn reattach(&mut self) -> Reattached {
        let generation = self.shared.generation.load(Ordering::SeqCst);
        let width = unpack(self.shared.width.load(Ordering::SeqCst));
        let (reply, made) = mpsc::channel();
        if self.asks.send(Ask::Resize { width, reply }).is_err() {
            return Reattached::Unavailable;
        }
        match made.recv_timeout(MADE_WAIT) {
            Ok(Ok(ends)) => {
                self.inputs = RefCell::new(ends.inputs);
                self.outputs = RefCell::new(ends.outputs);
                self.channels = width;
                self.generation = generation;
                self.cycler.set(Cycler::default());
                Reattached::Counts(width.0, width.1)
            }
            _ => Reattached::Unavailable,
        }
    }
}

/// What the card's thread makes.
struct Plan {
    name: String,
    rate: u32,
    force: Option<u32>,
    width: (usize, usize),
}

/// Why the card's thread could not make the card at first.
enum Unmade {
    NoServer,
    Failed(String),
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
fn rings(width: (usize, usize)) -> (Rc<RefCell<SourceSide>>, Rc<RefCell<SinkSide>>, IoEnds) {
    let (inputs, reader) = ring(width.0.max(1), RING_FRAMES);
    let (writer, outputs) = ring(width.1.max(1), RING_FRAMES);
    (
        Rc::new(RefCell::new(SourceSide {
            reader,
            cursor: Cursor::default(),
        })),
        Rc::new(RefCell::new(SinkSide {
            writer,
            cursor: Cursor::default(),
        })),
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
                    shared.set_trouble(Some(format!("PipeWire: {message}")));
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
                shared.set_trouble(Some(words));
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
        // One driver for both: the inputs' stream.
        "node.group" => format!("paradiso-bridge-{}", std::process::id()),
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
    source_side: &Rc<RefCell<SourceSide>>,
    sink_side: &Rc<RefCell<SinkSide>>,
    context: &Context<'_>,
    reply: Option<Reply>,
) -> Result<(), String> {
    let shared = context.shared;
    let timing = CardTiming::at(plan.rate);
    // Review M11: the last stream's reading is not the new one's, cleared
    // here, before the new stream is made.
    shared.graph_rate.store(0, Ordering::Relaxed);
    shared.rate.store(plan.rate, Ordering::Relaxed);
    shared.cycle.store(timing.cycle, Ordering::Relaxed);
    shared.margin.store(timing.margin, Ordering::Relaxed);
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
    shared.set_trouble(None);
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
    if context.queue.borrow().is_empty() {
        context.mainloop.run();
    }

    // Taken down in this order: see the module's notes.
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
    source_side: &Rc<RefCell<SourceSide>>,
    sink_side: &Rc<RefCell<SinkSide>>,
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
    // Under match, with the survey's leave (§5.1): the explicit rate,
    // never 0, set only at creation.
    if let Some(force) = plan.force {
        source_props.insert(FORCE_RATE, force.to_string());
    }
    let source = pw::stream::StreamBox::new(context.core, "paradiso-bridge", source_props)?;
    let sink_props = common_props(
        plan,
        "Audio/Sink",
        &format!("{} outputs", plan.name),
        timing,
    );
    let sink = pw::stream::StreamBox::new(context.core, "paradiso-bridge", sink_props)?;

    // Runs on PipeWire's data thread: no locks, no memory asked for. The
    // `Rc`s (not `Send`) are reached from there: sound only because this
    // thread neither borrows them nor clones or drops them while a stream
    // is connected (the clones are made before it connects, and dropped
    // with the listener after it is disconnected).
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
                        shared.set_trouble(Some(format!("PipeWire: {words}")));
                    }
                }
            }
        })
        .process({
            let shared = shared.clone();
            let side = source_side.clone();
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
                        let at = side.cursor.take(
                            shared.cycle_frame.load(Ordering::Acquire),
                            frames as u32,
                            cycle,
                        );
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
            let side = sink_side.clone();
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
                let at = side.cursor.take(
                    shared.cycle_frame.load(Ordering::Acquire),
                    frames as u32,
                    cycle,
                );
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

    /// The card against the PipeWire daemon of the machine running the
    /// tests: it makes two nodes in the real graph (at 48 kHz, no force),
    /// so it is not run (`--ignored` by hand, on a bench; see
    /// `docs/linux-sound-card.md`).
    #[test]
    #[ignore = "makes nodes in the real PipeWire graph: run by hand on a bench"]
    fn the_card_is_made_and_taken_down() {
        let mut card = PwCard::new(PwCardConfig::named("Paradiso bridge test")).unwrap();
        assert_eq!(card.channels(), (2, 2));
        card.set_channels(4, 2).unwrap();
        assert_eq!(card.channels(), (4, 2));
        let io = card.io().unwrap();
        assert_eq!(io.channels(), (4, 2));
        drop(io);
        drop(card);
    }
}
