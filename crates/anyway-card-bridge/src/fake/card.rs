// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The card in memory: [`FakeHost`], [`FakeIo`], [`FakeCardHandle`].

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use anyway_stream::net::local_now_ns;

use crate::host::{CardError, CardHost, CardNews, OwnError};
use crate::line::{CardHealth, CardIo, Reattach, Reattached, Stale};
use crate::rules::MatchRefusal;

/// The most input writes [`FakeCardHandle::written_inputs`] keeps (the
/// latest); about a second of the engine's.
const KEPT_WRITES: usize = 1_000;

/// What a fake card's outputs play: the sample at (card frame, output from 0).
type Play = Arc<dyn Fn(u64, usize) -> f32 + Send + Sync>;

/// The fake card, as both its halves and the test see it.
struct State {
    /// The card's own (inputs, outputs).
    size: (usize, usize),
    /// The (inputs, outputs) its real-time side was last attached with
    /// (made, or attached again): what that side reports until it attaches
    /// again, whatever the card has now.
    attached: (usize, usize),
    most: usize,
    /// The real-time side was handed over ([`CardHost::io`]): a resize is
    /// then asked, and lands when that side attaches again.
    started: bool,
    /// The real-time side's writes and reads answer [`Stale`] until it
    /// attaches again.
    stale: bool,
    /// A size asked after start, taken when the real-time side attaches again.
    pending: Option<(usize, usize)>,
    answers: VecDeque<Reattached>,
    ignore_resizes: bool,
    refuse_resizes: Option<CardError>,
    refuse_own: Option<OwnError>,
    resizes: Vec<(usize, usize)>,
    /// (side: 'i' or 'o', channel from 1) to name.
    names: BTreeMap<(char, u32), String>,
    writes: VecDeque<(u64, Vec<f32>)>,
    /// Whether writes are kept in `writes` (a copy each, which allocates).
    record_writes: bool,
    play: Option<Play>,
    /// The local time its frame count starts from, until a line is published.
    origin: i64,
    /// The line it follows once one is published: (local ns, frame, ratio).
    line: Option<(i64, f64, f64)>,
    /// (input lead, output lag), and the timing epoch they came with.
    timing: (u32, u32),
    /// It says it writes its outputs late, and how
    /// ([`FakeCardHandle::write_outputs_late`]).
    late_writes: Option<LateWrites>,
    epoch: u32,
    health: CardHealth,
    trouble: Option<CardError>,
    /// The rate its frame count runs at, in Hz.
    rate: u32,
    /// Each rate asked of it ([`CardHost::set_rate`]), in order.
    rates_asked: Vec<u32>,
    /// Every rate but its own is refused.
    refuse_rates: bool,
    /// A rate may be set after start (while its real-time side is not
    /// running): [`FakeCardHandle::allow_rerates`].
    rerates: bool,
    /// Threads that have used its real-time side and not yet ended: that
    /// side is running while any is ([`CardHost::set_rate`] refuses then).
    /// Each thread is counted at its first call, and let go as it ends.
    io_threads: usize,
    /// A move after start makes the card again, as a PipeWire node is
    /// ([`FakeCardHandle::remake_on_rerate`]).
    remake_on_rerate: bool,
    /// Times the card was made again.
    remakes: u64,
    /// A program using the card, by name: its sound server's survey
    /// refuses a move ([`FakeCardHandle::connect_program`]).
    program: Option<String>,
    /// Each rate its sound server was surveyed for ([`CardHost::may_move`]).
    surveys: Vec<u32>,
    /// What its sound server did, not yet taken ([`CardHost::news`]).
    news: VecDeque<CardNews>,
    /// The passes a survey answers [`Poll::Pending`] for before it
    /// answers ([`FakeCardHandle::survey_takes`]).
    survey_passes: u32,
    /// The pending answers left of the survey under way, if one is.
    survey_left: Option<u32>,
    /// Times [`CardHost::may_move`] was asked, pending or not.
    may_move_asked: u64,
    /// What [`CardHost::set_rate`] answers in place of a move
    /// ([`FakeCardHandle::fail_rates`]).
    fail_rates: Option<CardError>,
    /// The card asks to be made again ([`CardHost::remake_due`]).
    remake_due: bool,
    /// Calls of its real-time side so far.
    io_calls: u64,
    /// Its real-time side said it is off the card ([`CardIo::off_card`])
    /// and has not been called since.
    off: bool,
    /// Remakes made without its real-time side saying it was off first.
    remakes_unannounced: u64,
    /// Remakes ([`CardHost::remake`]) during which its real-time side was
    /// called.
    remakes_while_running: u64,
}

/// How a fake card says it writes its outputs
/// ([`FakeCardHandle::write_outputs_late`]).
#[derive(Clone, Copy)]
struct LateWrites {
    wait: u32,
    trail: u64,
    period: u64,
    stall: u64,
}

impl State {
    /// Its frame count at `local_ns`, as its real-time side answers it.
    fn frame_on(&self, local_ns: i64) -> f64 {
        let per_ns = self.rate as f64 * 1e-9;
        match self.line {
            Some((at, frame, ratio)) => frame + (local_ns - at) as f64 * per_ns * ratio,
            None => 1_000_000.0 + (local_ns - self.origin) as f64 * per_ns,
        }
    }
}

struct Shared {
    state: Mutex<State>,
    host_dropped: AtomicBool,
    io_dropped: AtomicBool,
    /// What was let go of, in order ([`FakeCardHandle::release_order`]).
    released: Mutex<Vec<String>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note_released(&self, what: String) {
        let mut released = self.released.lock().unwrap_or_else(PoisonError::into_inner);
        released.push(what);
    }
}

thread_local! {
    /// The card [`FakeHost::own`] on this thread takes.
    static PREPARED: RefCell<Option<FakeCardHandle>> = const { RefCell::new(None) };
}

/// A sound card in memory: [`CardHost`] for tests, its real-time side a
/// [`FakeIo`]. Made with 2 inputs and 2 outputs, at most 256 a side (as
/// the Mac's card), with the Mac card's input lead (144 frames) and output
/// lag (48 frames); a size asked before start lands at once, one asked
/// after start lands when the real-time side has seen the card go stale
/// and attached again, as the contract of [`CardHost`] says. Each fake is
/// steered and watched through its [`FakeCardHandle`].
///
/// [`FakeHost::own`] (so [`Bridge::own`](crate::Bridge::own)) takes the
/// card [`FakeHost::prepare`] made **on the same thread**, once: one fake
/// per test, and tests running in parallel (each on its own thread) never
/// see each other's. Code under test that owns the card on another thread
/// is given the card instead: [`FakeHost::new`], then
/// [`Owned::new`](crate::Owned::new).
///
/// Outside the crate's stability promise, as all of [`crate::fake`].
pub struct FakeHost {
    shared: Arc<Shared>,
}

/// The real-time side of a [`FakeHost`]. Its frame count runs at its rate
/// (48 kHz, or any rate a stream is sent at, asked before start through
/// [`CardHost::set_rate`]) on the library's local clock, and follows each line published to it at
/// once and exactly. It records what is written to its inputs and plays
/// what [`FakeCardHandle::play_outputs`] says (silence by default).
///
/// Outside the crate's stability promise, as all of [`crate::fake`].
pub struct FakeIo {
    shared: Arc<Shared>,
}

/// A test's hold on a fake card: what it does and has been asked. Cloned
/// freely; every clone is the same card.
///
/// Outside the crate's stability promise, as all of [`crate::fake`].
#[derive(Clone)]
pub struct FakeCardHandle {
    shared: Arc<Shared>,
}

impl fmt::Debug for FakeHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeHost").finish_non_exhaustive()
    }
}

impl fmt::Debug for FakeIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeIo").finish_non_exhaustive()
    }
}

impl fmt::Debug for FakeCardHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeCardHandle").finish_non_exhaustive()
    }
}

impl FakeHost {
    /// A new fake card and the handle on it, for [`Owned::new`](crate::Owned::new):
    /// on any thread, with no pairing to look up.
    pub fn new() -> (FakeHost, FakeCardHandle) {
        let handle = FakeCardHandle::new();
        let host = FakeHost {
            shared: handle.shared.clone(),
        };
        (host, handle)
    }

    /// Makes a new fake card the next [`FakeHost::own`] **on this thread**
    /// takes (replacing one prepared before and not taken), and gives the
    /// handle on it. A card owned on another thread is never this one: give
    /// that code a card from [`FakeHost::new`] instead.
    pub fn prepare() -> FakeCardHandle {
        let handle = FakeCardHandle::new();
        PREPARED.with(|next| *next.borrow_mut() = Some(handle.clone()));
        handle
    }
}

impl FakeCardHandle {
    /// A new fake card, no half of it made yet.
    fn new() -> FakeCardHandle {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                size: (2, 2),
                attached: (2, 2),
                most: 256,
                started: false,
                stale: false,
                pending: None,
                answers: VecDeque::new(),
                ignore_resizes: false,
                refuse_resizes: None,
                refuse_own: None,
                resizes: Vec::new(),
                names: BTreeMap::new(),
                writes: VecDeque::new(),
                record_writes: true,
                play: None,
                origin: local_now_ns(),
                line: None,
                timing: (144, 48),
                late_writes: None,
                epoch: 0,
                health: CardHealth::default(),
                trouble: None,
                rate: 48_000,
                rates_asked: Vec::new(),
                refuse_rates: false,
                rerates: false,
                io_threads: 0,
                remake_on_rerate: false,
                remakes: 0,
                program: None,
                surveys: Vec::new(),
                news: VecDeque::new(),
                survey_passes: 0,
                survey_left: None,
                may_move_asked: 0,
                fail_rates: None,
                remake_due: false,
                io_calls: 0,
                off: false,
                remakes_unannounced: 0,
                remakes_while_running: 0,
            }),
            host_dropped: AtomicBool::new(false),
            io_dropped: AtomicBool::new(false),
            released: Mutex::new(Vec::new()),
        });
        FakeCardHandle { shared }
    }
}

impl CardHost for FakeHost {
    type Io = FakeIo;

    /// The card [`FakeHost::prepare`] made on this thread (only there), once:
    /// [`OwnError::Missing`] when there is none, the refusal
    /// [`FakeCardHandle::refuse_own`] set while it is set (the card is
    /// still there to take after).
    fn own() -> Result<FakeHost, OwnError> {
        PREPARED.with(|next| {
            let mut next = next.borrow_mut();
            let refused = match next.as_ref() {
                None => return Err(OwnError::Missing),
                Some(card) => card.shared.state().refuse_own.clone(),
            };
            match refused {
                Some(refused) => Err(refused),
                None => Ok(FakeHost {
                    shared: next.take().expect("looked at above").shared,
                }),
            }
        })
    }

    fn channels(&self) -> (usize, usize) {
        self.shared.state().size
    }

    fn most_channels(&self) -> usize {
        self.shared.state().most
    }

    /// Before start it lands at once (an ignored resize: [`CardError::TimedOut`]);
    /// after start the card goes stale, and the size lands when the
    /// real-time side attaches again (an ignored resize: nothing happens).
    fn set_channels(&mut self, inputs: usize, outputs: usize) -> Result<(), CardError> {
        let mut state = self.shared.state();
        state.resizes.push((inputs, outputs));
        if let Some(refused) = state.refuse_resizes.clone() {
            return Err(refused);
        }
        match (state.started, state.ignore_resizes) {
            (false, true) => return Err(CardError::timed_out()),
            (true, true) => {}
            (false, false) => state.size = (inputs, outputs),
            (true, false) => {
                state.pending = Some((inputs, outputs));
                state.stale = true;
            }
        }
        Ok(())
    }

    fn set_names(
        &mut self,
        inputs: &[(u32, String)],
        outputs: &[(u32, String)],
    ) -> Result<(), CardError> {
        let mut state = self.shared.state();
        for (side, named) in [('i', inputs), ('o', outputs)] {
            for (channel, name) in named {
                match name.is_empty() {
                    true => state.names.remove(&(side, *channel)),
                    false => state.names.insert((side, *channel), name.clone()),
                };
            }
        }
        Ok(())
    }

    fn clear_names(&mut self) -> Result<(), CardError> {
        self.shared.state().names.clear();
        Ok(())
    }

    fn rate(&self) -> u32 {
        self.shared.state().rate
    }

    /// Any rate a stream is sent at before start; after start, only once
    /// a test allowed it ([`FakeCardHandle::allow_rerates`]), else its own.
    /// [`FakeCardHandle::refuse_rates`] does not change what it offers: a
    /// card that offers a rate and then refuses it.
    fn offers(&self, rate: u32) -> bool {
        let state = self.shared.state();
        rate == state.rate
            || (anyway_stream::send_session::SEND_RATES.contains(&rate)
                && (!state.started || state.rerates))
    }

    /// Any rate a stream is sent at, before start; after start only once
    /// a test allowed it ([`FakeCardHandle::allow_rerates`]), and never
    /// while its real-time side runs: while a thread that used that side
    /// has not ended (the bridge stops that thread before it asks). Its frame
    /// count runs at the new rate from then on. Every rate but its own is
    /// refused while [`FakeCardHandle::refuse_rates`] says so. Its input
    /// lead and output lag stay 3 ms and 1 ms (144 and 48 frames at 48
    /// kHz), unless [`FakeCardHandle::set_timing`] set them. Each rate
    /// asked is recorded ([`FakeCardHandle::rates_asked`]).
    fn set_rate(&mut self, rate: u32) -> Result<(), CardError> {
        let mut state = self.shared.state();
        state.rates_asked.push(rate);
        if state.started && rate != state.rate {
            if !state.rerates {
                return Err(CardError::refused(
                    "the fake card's rate is set before start, unless a test allows more",
                ));
            }
            if state.io_threads > 0 {
                return Err(CardError::refused(
                    "the fake card's real-time side is running",
                ));
            }
        }
        if let Some(error) = state.fail_rates.clone() {
            if rate != state.rate {
                return Err(error);
            }
        }
        if state.refuse_rates && rate != state.rate {
            return Err(CardError::refused(format!(
                "this card runs at {} Hz only, not {rate} Hz",
                state.rate
            )));
        }
        if !anyway_stream::send_session::SEND_RATES.contains(&rate) {
            return Err(CardError::refused(format!(
                "the fake card does not run at {rate} Hz"
            )));
        }
        // Its lead and lag are times (3 ms and 1 ms), kept as such at the
        // new rate unless a test set its own.
        if state.epoch == 0 {
            let at = |frames: u64| (frames * rate as u64 / 48_000) as u32;
            state.timing = (at(144), at(48));
        }
        if state.started && rate != state.rate && state.remake_on_rerate {
            state.remakes += 1;
        }
        state.rate = rate;
        Ok(())
    }

    /// Refuses ([`MatchRefusal::shared_graph`], naming it) while a program
    /// uses the card ([`FakeCardHandle::connect_program`]); each rate
    /// surveyed is recorded ([`FakeCardHandle::surveys`]) when the survey
    /// answers, after the pending passes
    /// [`FakeCardHandle::survey_takes`] set (none by default).
    fn may_move(&mut self, rate: u32) -> Poll<Result<(), MatchRefusal>> {
        let mut state = self.shared.state();
        state.may_move_asked += 1;
        let passes = state.survey_passes;
        let left = *state.survey_left.get_or_insert(passes);
        if left > 0 {
            state.survey_left = Some(left - 1);
            return Poll::Pending;
        }
        state.survey_left = None;
        state.surveys.push(rate);
        Poll::Ready(match &state.program {
            Some(program) => Err(MatchRefusal::shared_graph(vec![program.clone()])),
            None => Ok(()),
        })
    }

    /// After a [`CardNews::NotTaken`] or [`CardNews::NotStarted`] told
    /// ([`FakeCardHandle::tell`]), until it is made again.
    fn remake_due(&mut self) -> bool {
        self.shared.state().remake_due
    }

    /// Counts a remake; takes 20 ms, and counts it as made while the
    /// real-time side ran ([`FakeCardHandle::remakes_while_running`]) if
    /// that side was called meanwhile.
    fn remake(&mut self) -> Result<(), CardError> {
        let calls = self.shared.state().io_calls;
        std::thread::sleep(Duration::from_millis(20));
        let mut state = self.shared.state();
        if state.io_calls != calls {
            state.remakes_while_running += 1;
        }
        if !state.off {
            state.remakes_unannounced += 1;
        }
        state.remakes += 1;
        state.remake_due = false;
        Ok(())
    }

    /// Moves after start while [`FakeCardHandle::remake_on_rerate`] says
    /// so, and each remake ([`CardHost::remake`]).
    fn remakes(&self) -> u64 {
        self.shared.state().remakes
    }

    /// What [`FakeCardHandle::tell`] gave, oldest first.
    fn news(&mut self) -> Option<CardNews> {
        self.shared.state().news.pop_front()
    }

    /// What [`FakeCardHandle::set_trouble`] set last.
    fn trouble(&mut self) -> Option<CardError> {
        self.shared.state().trouble.clone()
    }

    /// Once; a second call is refused.
    fn io(&mut self) -> Result<FakeIo, CardError> {
        let mut state = self.shared.state();
        if state.started {
            return Err(CardError::refused(
                "the fake card's real-time side was handed over already",
            ));
        }
        state.started = true;
        state.attached = state.size;
        Ok(FakeIo {
            shared: self.shared.clone(),
        })
    }
}

thread_local! {
    /// The fake cards whose real-time side this thread has used: each is
    /// let go as the thread ends ([`IoUsers`]).
    static IO_USERS: RefCell<IoUsers> = const { RefCell::new(IoUsers(Vec::new())) };
}

/// The fake cards a thread has used the real-time side of.
struct IoUsers(Vec<Arc<Shared>>);

impl Drop for IoUsers {
    /// The thread ends: it no longer runs their real-time side.
    fn drop(&mut self) {
        for shared in self.0.drain(..) {
            shared.state().io_threads -= 1;
        }
    }
}

impl FakeIo {
    /// Counts this thread as running the card's real-time side, once,
    /// until it ends.
    fn note_thread(&self) {
        let _ = IO_USERS.try_with(|users| {
            let mut users = users.borrow_mut();
            if !users
                .0
                .iter()
                .any(|shared| Arc::ptr_eq(shared, &self.shared))
            {
                self.shared.state().io_threads += 1;
                users.0.push(self.shared.clone());
            }
        });
    }
}

impl Drop for FakeHost {
    fn drop(&mut self) {
        self.shared.host_dropped.store(true, Ordering::Relaxed);
        self.shared.note_released("host".into());
    }
}

impl Drop for FakeIo {
    fn drop(&mut self) {
        self.shared.io_dropped.store(true, Ordering::Relaxed);
        self.shared.note_released("io".into());
    }
}

impl CardIo for FakeIo {
    /// Noted, until its next call ([`FakeCardHandle::remakes_unannounced`]).
    fn off_card(&self) {
        self.shared.state().off = true;
    }

    /// The counts it was last attached with.
    fn channels(&self) -> (usize, usize) {
        self.shared.state().attached
    }

    /// 144 frames (3 ms at 48 kHz, kept 3 ms at another rate), until
    /// [`FakeCardHandle::set_timing`].
    fn input_lead(&self) -> u32 {
        self.shared.state().timing.0
    }

    /// 48 frames (1 ms at 48 kHz, kept 1 ms at another rate), until
    /// [`FakeCardHandle::set_timing`].
    fn output_lag(&self) -> u32 {
        self.shared.state().timing.1
    }

    /// 0, and one more at each [`FakeCardHandle::set_timing`].
    fn timing_epoch(&self) -> u32 {
        self.shared.state().epoch
    }

    /// What [`FakeCardHandle::set_health`] set last (by default
    /// [`CardHealth::default`]).
    fn health(&self) -> CardHealth {
        self.note_thread();
        let mut state = self.shared.state();
        state.io_calls += 1;
        state.off = false;
        state.health
    }

    fn frame_at(&self, local_ns: i64) -> f64 {
        self.note_thread();
        let mut state = self.shared.state();
        state.io_calls += 1;
        state.off = false;
        state.frame_on(local_ns)
    }

    /// 0, until [`FakeCardHandle::write_outputs_late`].
    fn output_wait(&self) -> u32 {
        self.shared.state().late_writes.map_or(0, |late| late.wait)
    }

    /// None, until [`FakeCardHandle::write_outputs_late`]: then its present
    /// frame less the trail, held through each stall.
    fn output_written(&self) -> Option<u64> {
        let state = self.shared.state();
        let late = state.late_writes?;
        let present = state.frame_on(local_now_ns()).max(0.0) as u64;
        let into = present % late.period.max(1);
        let held = if into < late.stall { into } else { 0 };
        Some(present.saturating_sub(late.trail + held))
    }

    fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
        self.shared.state().line = Some((local_ns, frame, ratio));
    }

    fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
        let mut state = self.shared.state();
        state.io_calls += 1;
        state.off = false;
        if state.stale {
            return Err(Stale);
        }
        if !state.record_writes {
            return Ok(());
        }
        if state.writes.len() == KEPT_WRITES {
            state.writes.pop_front();
        }
        state.writes.push_back((frame, samples.to_vec()));
        Ok(())
    }

    /// The play function runs with the fake's lock released: it may use
    /// the handle.
    fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
        let (outputs, play) = {
            let state = self.shared.state();
            if state.stale {
                return Err(Stale);
            }
            (state.attached.1, state.play.clone())
        };
        if outputs == 0 {
            return Ok(0);
        }
        for (i, row) in out.chunks_exact_mut(outputs).enumerate() {
            for (output, sample) in row.iter_mut().enumerate() {
                *sample = match &play {
                    Some(play) => play(frame + i as u64, output),
                    None => 0.0,
                };
            }
        }
        Ok(out.len() / outputs)
    }
}

impl Reattach for FakeIo {
    /// The next answer [`FakeCardHandle::reattach_answers`] gave, if any
    /// (counts become the card's); else the size asked since, or the
    /// card's own counts.
    fn reattach(&mut self) -> Reattached {
        let mut state = self.shared.state();
        let answer = match state.answers.front().copied() {
            // The last answer, unreachable or taken, holds until others come.
            Some(Reattached::Unavailable | Reattached::Busy(_)) if state.answers.len() == 1 => {
                return state.answers[0];
            }
            Some(_) => state.answers.pop_front().expect("looked at above"),
            None => {
                let channels = state.pending.unwrap_or(state.size);
                Reattached::Counts(channels.0, channels.1)
            }
        };
        if let Reattached::Counts(inputs, outputs) = answer {
            state.size = (inputs, outputs);
            state.attached = (inputs, outputs);
            state.pending = None;
            state.stale = false;
        }
        answer
    }
}

impl FakeCardHandle {
    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state()
    }

    /// The card's own (inputs, outputs) now (its real-time side reports
    /// the counts it was last attached with).
    pub fn channels(&self) -> (usize, usize) {
        self.state().size
    }

    /// The rate its frame count runs at, in Hz.
    pub fn rate(&self) -> u32 {
        self.state().rate
    }

    /// Each rate asked of the card ([`CardHost::set_rate`]), in order.
    pub fn rates_asked(&self) -> Vec<u32> {
        self.state().rates_asked.clone()
    }

    /// Every rate but the card's own is refused from now on (true), or
    /// taken again (false). The card still offers them
    /// ([`CardHost::offers`]): it refuses only when asked.
    pub fn refuse_rates(&self, refuse: bool) {
        self.state().refuse_rates = refuse;
    }

    /// The card's rate may be set after start (true), while its real-time
    /// side is not running, as a bridge's re-rate under
    /// [`RateMismatch::Match`](crate::RateMismatch::Match) does; or not
    /// (false, the default: as the Mac's card, it offers only its rate).
    pub fn allow_rerates(&self, allow: bool) {
        self.state().rerates = allow;
    }

    /// A move after start makes the card again (true), as the Linux host
    /// makes its PipeWire node again with the force, counted
    /// ([`FakeCardHandle::remakes`]); or moves it in place (false, the
    /// default).
    pub fn remake_on_rerate(&self, remake: bool) {
        self.state().remake_on_rerate = remake;
    }

    /// Times the card was made again ([`CardHost::remakes`]).
    pub fn remakes(&self) -> u64 {
        self.state().remakes
    }

    /// A program, named, uses the card from now on (`Some`), and its
    /// sound server's survey refuses a move ([`CardHost::may_move`]); or
    /// none does (`None`, the default).
    pub fn connect_program(&self, name: Option<&str>) {
        self.state().program = name.map(str::to_owned);
    }

    /// Times the bridge asked whether the card may move
    /// ([`CardHost::may_move`]), the pending answers counted.
    pub fn may_move_asked(&self) -> u64 {
        self.state().may_move_asked
    }

    /// Remakes ([`CardHost::remake`]) made without its real-time side
    /// having said it was off the card ([`CardIo::off_card`]) first.
    pub fn remakes_unannounced(&self) -> u64 {
        self.state().remakes_unannounced
    }

    /// Each rate the card's sound server was surveyed for, in order.
    pub fn surveys(&self) -> Vec<u32> {
        self.state().surveys.clone()
    }

    /// The card's sound server did this ([`CardHost::news`]). A
    /// [`CardNews::NotTaken`] or [`CardNews::NotStarted`] also asks for
    /// the card to be made again ([`CardHost::remake_due`]), as the host
    /// makes it again without the force, counted.
    pub fn tell(&self, news: CardNews) {
        let mut state = self.state();
        if matches!(news, CardNews::NotTaken { .. } | CardNews::NotStarted) {
            state.remake_due = true;
        }
        state.news.push_back(news);
    }

    /// Each survey of its sound server ([`CardHost::may_move`]) answers
    /// [`Poll::Pending`] `passes` times before it answers, as a survey
    /// that takes a while does.
    pub fn survey_takes(&self, passes: u32) {
        self.state().survey_passes = passes;
    }

    /// [`CardHost::set_rate`] fails with `error` for any rate but its own
    /// (`Some`), or moves as it would (`None`, the default).
    pub fn fail_rates(&self, error: Option<CardError>) {
        self.state().fail_rates = error;
    }

    /// Remakes ([`CardHost::remake`]) during which its real-time side was
    /// called: 0 when the bridge kept that side off the card meanwhile.
    pub fn remakes_while_running(&self) -> u64 {
        self.state().remakes_while_running
    }

    /// Another program (or the system) resizes the card: it has `inputs`
    /// and `outputs` from now on. Once started, its real-time side keeps
    /// reporting the counts it was attached with and answers [`Stale`]
    /// until it attaches again, with these. No resize is recorded
    /// ([`FakeCardHandle::resizes_asked`]).
    pub fn resize_from_outside(&self, inputs: usize, outputs: usize) {
        let mut state = self.state();
        state.size = (inputs, outputs);
        state.pending = None;
        state.stale = state.started;
    }

    /// The most channels a side can have from now on ([`CardHost::most_channels`]).
    pub fn set_most_channels(&self, most: usize) {
        self.state().most = most;
    }

    /// The card changed under its owner (another program, the sound server
    /// restarting): the real-time side's writes and reads answer [`Stale`]
    /// until it attaches again.
    pub fn make_stale(&self) {
        self.state().stale = true;
    }

    /// What the real-time side's next attaches give, in order, replacing
    /// any left: [`Reattached::Counts`] become the card's channels (another
    /// program resized it); an [`Reattached::Unavailable`] or
    /// [`Reattached::Busy`] last in the list is given again until new
    /// answers are given. With none left an attach gives the size asked
    /// since, else the card's counts.
    pub fn reattach_answers(&self, answers: Vec<Reattached>) {
        self.state().answers = answers.into();
    }

    /// Resizes asked of the card are accepted but never land (true) or land
    /// again (false): after start the card never goes stale for them;
    /// before start they give [`CardError::TimedOut`].
    pub fn ignore_resizes(&self, ignore: bool) {
        self.state().ignore_resizes = ignore;
    }

    /// Resizes asked of the card are refused with `refusal` (none: taken
    /// again). Each is still recorded ([`FakeCardHandle::resizes_asked`]).
    pub fn refuse_resizes(&self, refusal: Option<CardError>) {
        self.state().refuse_resizes = refusal;
    }

    /// The card's timing changes while it runs (as a cycle the system
    /// lengthens or shortens): its real-time side has input lead `lead`
    /// and output lag `lag` from now on, and a new timing epoch
    /// ([`CardIo::timing_epoch`]).
    pub fn set_timing(&self, lead: u32, lag: u32) {
        let mut state = self.state();
        state.timing = (lead, lag);
        state.epoch = state.epoch.wrapping_add(1);
    }

    /// The card says it writes its outputs on a thread of its own, late
    /// ([`CardIo::output_wait`], [`CardIo::output_written`]): it may be
    /// waited for `wait` frames past its lag; its writes trail its present
    /// frame by `trail` frames, and stop for `stall` frames at the start of
    /// every `period` frames of its count. What it plays is not changed
    /// (its outputs read as [`FakeCardHandle::play_outputs`] says, written
    /// or not): this drives the engine's wait, it does not check it.
    pub fn write_outputs_late(&self, wait: u32, trail: u64, period: u64, stall: u64) {
        self.state().late_writes = Some(LateWrites {
            wait,
            trail,
            period,
            stall,
        });
    }

    /// What the card says is wrong with it from now on
    /// ([`CardHost::trouble`]); none: nothing.
    pub fn set_trouble(&self, trouble: Option<CardError>) {
        self.state().trouble = trouble;
    }

    /// What its real-time side says of its health from now on
    /// ([`CardIo::health`]).
    pub fn set_health(&self, health: CardHealth) {
        self.state().health = health;
    }

    /// [`FakeHost::own`] gives `refusal` while the card is prepared.
    pub fn refuse_own(&self, refusal: OwnError) {
        self.state().refuse_own = Some(refusal);
    }

    /// Each resize asked of the card, (inputs, outputs), in order.
    pub fn resizes_asked(&self) -> Vec<(usize, usize)> {
        self.state().resizes.clone()
    }

    /// The names the card's inputs hold now, (channel from 1, name), by channel.
    pub fn input_names(&self) -> Vec<(u32, String)> {
        self.names('i')
    }

    /// The names the card's outputs hold now, (channel from 1, name), by channel.
    pub fn output_names(&self) -> Vec<(u32, String)> {
        self.names('o')
    }

    fn names(&self, which: char) -> Vec<(u32, String)> {
        let state = self.state();
        state
            .names
            .iter()
            .filter(|((side, _), _)| *side == which)
            .map(|((_, channel), name)| (*channel, name.clone()))
            .collect()
    }

    /// What was written to the card's inputs since this was last called
    /// (the latest thousand writes at most): each write's first card frame
    /// and its samples, interleaved as wide as the card's inputs then.
    pub fn written_inputs(&self) -> Vec<(u64, Vec<f32>)> {
        self.state().writes.drain(..).collect()
    }

    /// Whether the card keeps what is written to its inputs for
    /// [`FakeCardHandle::written_inputs`] (it does, until told not to):
    /// each kept write is a copy and a free, so a test that counts the
    /// real-time thread's allocations turns it off. With it off,
    /// `written_inputs` gives nothing.
    pub fn record_inputs(&self, record: bool) {
        let mut state = self.state();
        state.record_writes = record;
        if !record {
            state.writes.clear();
        }
    }

    /// The card's outputs play `play(card frame, output from 0)` from now
    /// on (silence until this is called). It runs on the real-time thread,
    /// with the fake's lock released: it may use the handle.
    pub fn play_outputs(&self, play: impl Fn(u64, usize) -> f32 + Send + Sync + 'static) {
        self.state().play = Some(Arc::new(play));
    }

    /// Whether each half of the card has been dropped: (the owner side,
    /// [`FakeHost`]; the real-time side, [`FakeIo`], false if it was never
    /// made). Both true: the card is released.
    pub fn dropped(&self) -> (bool, bool) {
        (
            self.shared.host_dropped.load(Ordering::Relaxed),
            self.shared.io_dropped.load(Ordering::Relaxed),
        )
    }

    /// What was let go of, in the order it was: `"withdrawn S"` for each
    /// send `S` of a [`FakeNet`](crate::fake::FakeNet) made on this card,
    /// withdrawn as it dropped; `"io"` for the real-time side ([`FakeIo`]);
    /// `"host"` for the owner side ([`FakeHost`]). A bridge that stops,
    /// by itself or not, gives its open sends' withdrawals, then `"io"`,
    /// then `"host"`.
    pub fn release_order(&self) -> Vec<String> {
        let released = self.shared.released.lock();
        released.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Notes that `what` was let go of ([`FakeCardHandle::release_order`]).
    pub(crate) fn note_released(&self, what: String) {
        self.shared.note_released(what);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fakes_real_time_side_records_its_inputs_and_plays_its_outputs() {
        let (mut host, card) = FakeHost::new();
        let io = host.io().unwrap();
        assert!(host.io().is_err());
        assert_eq!(io.write_input(10, &[1.0, 2.0, 3.0, 4.0]), Ok(()));
        assert_eq!(io.write_input(12, &[5.0, 6.0]), Ok(()));
        assert_eq!(
            card.written_inputs(),
            [(10, vec![1.0, 2.0, 3.0, 4.0]), (12, vec![5.0, 6.0])]
        );
        assert_eq!(card.written_inputs(), []);
        let mut out = [9.0; 4];
        assert_eq!(io.read_output(100, &mut out), Ok(2));
        assert_eq!(out, [0.0; 4]);
        card.play_outputs(|frame, output| frame as f32 + output as f32 / 10.0);
        assert_eq!(io.read_output(100, &mut out), Ok(2));
        assert_eq!(out, [100.0, 100.1, 101.0, 101.1]);
        // Its frame count follows the line published, at once.
        io.publish_line(1_000_000_000, 5_000.0, 1.0);
        assert_eq!(io.frame_at(1_001_000_000), 5_048.0);
        assert_eq!(card.dropped(), (false, false));
        drop(io);
        assert_eq!(card.dropped(), (false, true));
        drop(host);
        assert_eq!(card.dropped(), (true, true));
    }

    /// M6, F2: once started, the fake takes another rate only when a test
    /// allowed it, and never while a thread running its real-time side
    /// has not ended (told by that side, not by timing).
    #[test]
    fn the_fakes_rate_moves_after_start_only_if_allowed_and_never_while_it_runs() {
        let (mut host, card) = FakeHost::new();
        assert!(host.offers(96_000));
        assert_eq!(host.set_rate(96_000), Ok(()));
        let io = host.io().unwrap();
        assert!(host.offers(96_000));
        assert!(!host.offers(48_000));
        assert!(host.set_rate(48_000).is_err());
        assert_eq!(host.rate(), 96_000);
        card.allow_rerates(true);
        assert!(host.offers(48_000));
        assert!(!host.offers(32_000));
        // Its real-time side, run as the engine's loop runs it.
        let stop = Arc::new(AtomicBool::new(false));
        let (first, used) = std::sync::mpsc::channel();
        let running = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let _ = io.health();
                first.send(()).unwrap();
                while !stop.load(Ordering::Relaxed) {
                    let _ = io.health();
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                io
            })
        };
        used.recv().unwrap();
        assert!(host.set_rate(48_000).is_err());
        assert_eq!(host.rate(), 96_000);
        stop.store(true, Ordering::Relaxed);
        let _io = running.join().unwrap();
        assert_eq!(host.set_rate(48_000), Ok(()));
        assert_eq!(host.rate(), 48_000);
        assert_eq!(card.rates_asked(), [96_000, 48_000, 48_000, 48_000]);
    }

    #[test]
    fn the_fake_goes_stale_and_attaches_again_as_it_is_told() {
        let (mut host, card) = FakeHost::new();
        let mut io = host.io().unwrap();
        // A resize after start: stale until attached again with the size.
        host.set_channels(4, 6).unwrap();
        assert_eq!(io.write_input(0, &[]), Err(Stale));
        assert_eq!(io.read_output(0, &mut []), Err(Stale));
        assert_eq!(io.reattach(), Reattached::Counts(4, 6));
        assert_eq!((io.channels(), card.channels()), ((4, 6), (4, 6)));
        assert_eq!(io.write_input(0, &[]), Ok(()));
        // Told answers, in order; the last unreachable one held.
        card.reattach_answers(vec![
            Reattached::Busy(Some(7)),
            Reattached::Counts(1, 1),
            Reattached::Unavailable,
        ]);
        card.make_stale();
        assert_eq!(io.reattach(), Reattached::Busy(Some(7)));
        assert_eq!(io.reattach(), Reattached::Counts(1, 1));
        assert_eq!(io.channels(), (1, 1));
        card.make_stale();
        assert_eq!(io.reattach(), Reattached::Unavailable);
        assert_eq!(io.reattach(), Reattached::Unavailable);
        assert_eq!(io.read_output(0, &mut []), Err(Stale));
        card.reattach_answers(Vec::new());
        assert_eq!(io.reattach(), Reattached::Counts(1, 1));
        // From outside: the real-time side reports what it was attached
        // with until it attaches again.
        card.resize_from_outside(3, 3);
        assert_eq!(card.channels(), (3, 3));
        assert_eq!(io.channels(), (1, 1));
        assert_eq!(io.write_input(0, &[]), Err(Stale));
        assert_eq!(io.reattach(), Reattached::Counts(3, 3));
        assert_eq!(io.channels(), (3, 3));
        // And ignored.
        card.ignore_resizes(true);
        assert_eq!(host.set_channels(8, 8), Ok(()));
        assert_eq!(io.write_input(0, &[0.0; 3]), Ok(()));
        assert_eq!(card.channels(), (3, 3));
        assert_eq!(card.resizes_asked(), [(4, 6), (8, 8)]);
    }
    #[test]
    fn a_play_function_may_use_the_handle() {
        let (mut host, card) = FakeHost::new();
        let io = host.io().unwrap();
        let inside = card.clone();
        card.play_outputs(move |_, output| inside.channels().1 as f32 + output as f32);
        let (answer, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut out = [0.0; 4];
            let read = io.read_output(0, &mut out);
            let _ = answer.send((read, out));
        });
        let (read, out) = answered
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a play function that uses the handle is not answered in 10 s");
        assert_eq!(read, Ok(2));
        assert_eq!(out, [2.0, 3.0, 2.0, 3.0]);
    }
}
