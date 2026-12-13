// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso card`: owns the Paradiso sound card on macOS and runs AES67
//! receives onto its inputs and sends from its outputs at once, with the
//! card following the network's clock.
//!
//! Two threads. A real-time thread owns the card, the [`Line`], the input
//! feeds, the output history and the send sessions: each millisecond it
//! publishes the card's clock, writes the inputs, reads the outputs and
//! sends the packets ([`Engine`], [`run_engine`]). The main thread looks for
//! streams, starts and stops the receive sessions, watches the PTP lock and
//! prints. They talk through two bounded queues, `std::sync::mpsc::sync_channel`
//! used only with `try_send` and `try_recv`: its slots are allocated when it
//! is made, and with no thread ever blocked on it neither call takes a lock.
//! Both are sized from the mapping ([`queue_sizes`]); what the main thread
//! cannot send yet waits in its [`Outbox`], in order, and is never dropped.
//! A feed's ring reader is made on the main thread; feeds, clocks and sends
//! the real-time thread lets go of are sent back to be dropped there.
//! Counters go the other way through atomics ([`Shared`]).
//!
//! The engine's own work allocates nothing and takes no lock, with the
//! exceptions below, all on this thread:
//! - The send sessions it drives are the library's, used as `paradiso send`
//!   uses them, and are not so strict: [`SendSession::send_next`] takes the
//!   PTP service's lock about once a second (to follow a change of
//!   grandmaster), and allocates for each SAP announcement it sends, for the
//!   first packet of each session, and when a change of grandmaster rebuilds
//!   the stream's description.
//! - The card's frame and status are read with [`Card::time`] and
//!   [`Card::status`], whose seqlock read tries up to 65,536 times rather
//!   than giving up after a few as the layout's `card_time_rt` does (a read
//!   that gave up would count as a lost reading and unlock the line).
//! - [`Engine::give_back`] drops the item here when the hand-back queue is
//!   full (it is sized so that it should not be); a send session dropped
//!   that way withdraws its announcement, network work, on this thread.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use paradiso::browse::{Browser, Lookup};
use paradiso::clock::{ClockModel, ClockSource, MediaClock};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::sdp::StreamInfo;
use paradiso::ptp_service::{PtpOptions, PtpService};
use paradiso::receive_session::{Health, ReceiveOptions, ReceiveSession, Timing};
use paradiso::receiver::ReceiverStats;
use paradiso::send_session::{PacketSource, SendConfig, SendSession};
use paradiso_card::control;
use paradiso_card::{
    AttachError, Card, ClockTarget, Reconfigured, DEFAULT_INPUT_LEAD, DEFAULT_OUTPUT_LAG,
};

use crate::bridge::{assemble_inputs, CardIo, InputFeed, Line, LineState, OutputHistory, Stale};
use crate::card_report::{
    after_reattach, card_idle, late_lock_too_noisy, may_hear, names_our_ptp, noisy, predict_timing,
    settle_why, status_line, AfterStale, CardClock, CardLine, ClockLine, Hearing, LateLock,
    LatePtp, Offer, Reattached, SettleTimer, Silence, Stopped, StreamLine, StreamState,
};
use crate::mapping::{self, Mapping, Range};

/// A packet carries card output this many frames behind the card frame of
/// its timestamp: the output lag and two packets, so the history was read
/// that far a tick before.
pub const SEND_BEHIND: i64 = DEFAULT_OUTPUT_LAG as i64 + 96;
/// The least delay a receive is read at: the card's input lead and two
/// packets.
const LEAST_DELAY: u32 = DEFAULT_INPUT_LEAD as u32 + 96;
/// How often the real-time thread runs when no send times it.
const TICK_NS: i64 = 1_000_000;
/// Most frames one write to or read from the card covers.
const MAX_BLOCK: usize = 960;
/// A stretch longer than this (a second) is skipped, not caught up.
const SKIP_GAP: u64 = 48_000;
/// The most channels the card has, each way.
const MAX_CHANNELS: usize = 256;
/// After a stream was started and dropped (the lock changed between asking
/// and starting), it is not asked again for this long.
const HOLD_OFF_NS: i64 = 2_000_000_000;
/// The card settling longer than this is worth saying why.
const LONG_SETTLE_NS: i64 = 10_000_000_000;

/// The room in the queue to the real-time thread, and in the one back. The
/// first holds a takeover (a clock, the sends, a feed for every receive)
/// with room to spare. The second holds everything the real-time thread can
/// hand back between two of the main thread's drains: at most two queues'
/// worth of commands (what was left in the queue and one pass's more), each
/// handing back one item, and a new clock handing back every feed on the
/// card. So the real-time thread never has to free anything itself.
pub fn queue_sizes(receives: usize) -> (usize, usize) {
    let commands = 2 * receives + 8;
    (commands, 2 * commands + receives + 8)
}

/// Commands for the real-time thread the queue has no room for yet: sent
/// on later passes, in order, and never dropped.
pub struct Outbox {
    pending: VecDeque<ToEngine>,
}

impl Outbox {
    pub fn new() -> Outbox {
        Outbox {
            pending: VecDeque::new(),
        }
    }

    pub fn push(&mut self, command: ToEngine) {
        self.pending.push_back(command);
    }

    /// Sends what the queue has room for, oldest first.
    pub fn flush(&mut self, to: &SyncSender<ToEngine>) {
        while let Some(command) = self.pending.pop_front() {
            match to.try_send(command) {
                Ok(()) => {}
                Err(TrySendError::Full(command) | TrySendError::Disconnected(command)) => {
                    self.pending.push_front(command);
                    return;
                }
            }
        }
    }
}
/// A receive with no packet for this long is dropped and joined again.
const QUIET_NS: i64 = 5_000_000_000;
/// How long the card may take to change its size at start.
const RESIZE_NS: i64 = 5_000_000_000;

/// What the command was given.
pub struct CardArgs {
    pub file: Option<PathBuf>,
    pub receives: Vec<String>,
    pub sends: Vec<String>,
    pub inputs: Option<u32>,
    pub outputs: Option<u32>,
    pub free_run: bool,
    pub stream_clock: bool,
    pub hold_delay: bool,
    pub link_offset_ms: Option<f64>,
    pub seconds: Option<u64>,
}

// ------------------------------------------------------------ the host clock

/// The Mach timebase (numerator, denominator: ns = ticks * numer / denom),
/// read once on the main thread before the real-time thread starts.
static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> i32;
    fn mach_absolute_time() -> u64;
}

fn timebase() -> (u32, u32) {
    *TIMEBASE.get_or_init(|| {
        let mut tb = Timebase { numer: 0, denom: 0 };
        // SAFETY: writes one Timebase.
        let status = unsafe { mach_timebase_info(&mut tb) };
        if status != 0 || tb.numer == 0 || tb.denom == 0 {
            (1, 1)
        } else {
            (tb.numer, tb.denom)
        }
    })
}

/// Host ticks (`mach_absolute_time`) for a time of [`net::local_now_ns`].
///
/// On macOS that clock is `CLOCK_UPTIME_RAW`, which the system documents as
/// `mach_absolute_time` converted by the timebase: one counter, stopping in sleep
/// alike, so the conversion is exact (to a tick) with no offset to sample.
fn ns_to_ticks(ns: i64, (numer, denom): (u32, u32)) -> u64 {
    let ticks = (ns.max(0) as i128 * denom as i128 + numer as i128 / 2) / numer as i128;
    ticks as u64
}

/// The card, as the bridge sees it. Its frame at a local time comes from
/// the card's latest zero timestamp's line at the host ticks of that time.
impl CardIo for Card {
    fn channels(&self) -> (usize, usize) {
        Card::channels(self)
    }

    fn frame_at(&self, local_ns: i64) -> f64 {
        let time = self.time();
        if time.ticks_per_frame.is_finite() && time.ticks_per_frame > 0.0 {
            time.frame_at(ns_to_ticks(local_ns, timebase()))
        } else {
            // No zero timestamp yet: the card stands at its frame.
            time.frame as f64
        }
    }

    fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
        self.publish_target(ClockTarget {
            host_ticks: ns_to_ticks(local_ns, timebase()),
            frame,
            ratio,
        });
    }

    fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
        Card::write_input(self, frame, samples).map_err(|Reconfigured| Stale)
    }

    fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
        Card::read_output(self, frame, out).map_err(|Reconfigured| Stale)
    }
}

// ------------------------------------------------------- the real-time side

/// What times the card, on the real-time thread.
pub enum Clock {
    /// No clock: the card is left on this Mac's clock and inputs are silent.
    None,
    /// A model that never changes: this Mac's own clock.
    Fixed(ClockModel),
    /// The PTP service or a stream's own clock. A lock that is lost holds
    /// the last model.
    Source(Arc<dyn ClockSource>),
    /// The last model of a clock that went away, held.
    Held,
}

/// From the main thread to the real-time one.
pub enum ToEngine {
    /// Put this feed on the card for receive `slot` (replacing any it had).
    Feed { slot: usize, feed: InputFeed },
    /// Take receive `slot`'s feed off the card.
    Unfeed(usize),
    /// Follow this clock from now on. Unless it is `Held` the card settles
    /// again (one resync) and every feed is taken off.
    Clock(Clock),
    /// Send these from now on; the ones sent until now are handed back to
    /// be withdrawn. An empty list stops sending.
    Sends(Vec<SendSlot>),
}

/// What the real-time thread hands back to be dropped off it. Nothing reads
/// what it carries; it is carried only so the main thread frees it.
#[allow(dead_code)]
pub enum Returned {
    Feed(InputFeed),
    Clock(Clock),
    Sends(Vec<SendSlot>),
}

/// One send's counters.
#[derive(Default)]
pub struct SendCounters {
    pub sent: AtomicU64,
    /// The loudest sample since the main thread last took it, as f32 bits.
    pub peak: AtomicU32,
    /// Packets sent without (all of) the card's audio, in all: while the
    /// card settles, or cut before the card's output was read.
    pub silent: AtomicU64,
}

/// What the real-time thread tells the main thread.
pub struct Shared {
    /// 0 no clock, 1 settling, 2 locked.
    pub line_state: AtomicU8,
    pub resyncs: AtomicU64,
    pub input_missing: AtomicU64,
    /// The least input lead, in frames, since the main thread last took it;
    /// i64::MAX when nothing was written.
    pub lead_min: AtomicI64,
    pub too_wide: AtomicU64,
    pub waiting_for_card: AtomicBool,
    /// The card's clock is not moving: on a card built before 2026-12-13, no
    /// program is using it (see [`card_idle`]).
    pub card_idle: AtomicBool,
    /// Each receive's loudest sample put on the card, as f32 bits.
    pub receive_peaks: Vec<AtomicU32>,
    pub sends: Vec<SendCounters>,
    pub realtime_refused: AtomicBool,
    /// Set by the main thread: stop.
    pub stop: AtomicBool,
    /// Why the real-time thread stopped by itself: 0 it did not, 1 busy,
    /// 2 resized.
    pub stopped: AtomicU8,
    pub stopped_pid: AtomicU32,
    /// (inputs << 32 | outputs) of a card resized under the command.
    pub stopped_counts: AtomicU64,
}

impl Shared {
    pub fn new(receives: usize, sends: usize) -> Shared {
        Shared {
            line_state: AtomicU8::new(0),
            resyncs: AtomicU64::new(0),
            input_missing: AtomicU64::new(0),
            lead_min: AtomicI64::new(i64::MAX),
            too_wide: AtomicU64::new(0),
            waiting_for_card: AtomicBool::new(false),
            card_idle: AtomicBool::new(false),
            receive_peaks: (0..receives).map(|_| AtomicU32::new(0)).collect(),
            sends: (0..sends).map(|_| SendCounters::default()).collect(),
            realtime_refused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            stopped: AtomicU8::new(0),
            stopped_pid: AtomicU32::new(0),
            stopped_counts: AtomicU64::new(0),
        }
    }

    /// Why the real-time thread stopped by itself, if it did.
    fn stopped(&self, needs: (u32, u32)) -> Option<Stopped> {
        match self.stopped.load(Ordering::Acquire) {
            1 => Some(Stopped::Busy(self.stopped_pid.load(Ordering::Relaxed))),
            2 => {
                let counts = self.stopped_counts.load(Ordering::Relaxed);
                Some(Stopped::Resized {
                    now: ((counts >> 32) as usize, (counts & 0xffff_ffff) as usize),
                    needs,
                })
            }
            _ => None,
        }
    }

    fn note_stopped(&self, stopped: Stopped) {
        match stopped {
            Stopped::Busy(pid) => {
                self.stopped_pid.store(pid, Ordering::Relaxed);
                self.stopped.store(1, Ordering::Release);
            }
            Stopped::Resized { now, .. } => {
                let counts = ((now.0 as u64) << 32) | now.1 as u64;
                self.stopped_counts.store(counts, Ordering::Relaxed);
                self.stopped.store(2, Ordering::Release);
            }
        }
    }
}

/// Raises an atomic peak (f32 bits; for samples' magnitudes, which are not
/// negative, the bits order as the values do).
fn raise_peak(peak: &AtomicU32, value: f32) {
    if value > 0.0 && value.is_finite() {
        peak.fetch_max(value.to_bits(), Ordering::Relaxed);
    }
}

fn take_peak(peak: &AtomicU32) -> f32 {
    f32::from_bits(peak.swap(0, Ordering::Relaxed))
}

/// Everything the real-time thread does to the card. Its memory is
/// allocated in [`Engine::new`]; after that nothing it does allocates, locks,
/// formats or prints. (The send sessions beside it are the library's: see
/// the module's comment.)
pub struct Engine<C: CardIo> {
    card: C,
    line: Line,
    clock: Clock,
    /// The latest model the clock gave.
    held: Option<ClockModel>,
    /// The feeds on the card, and the receive slot of each.
    feeds: Vec<InputFeed>,
    feed_slots: Vec<usize>,
    history: OutputHistory,
    /// The next card input frame to write: frames before it were written on
    /// this attachment, and are never written again.
    next_in: Option<u64>,
    /// The next card output frame to read.
    next_out: Option<u64>,
    block: Vec<f32>,
    scratch: Vec<f32>,
    out: Vec<f32>,
    shared: Arc<Shared>,
}

impl<C: CardIo> Engine<C> {
    pub fn new(card: C, clock: Clock, receives: usize, shared: Arc<Shared>) -> Engine<C> {
        Engine {
            card,
            line: Line::new(),
            clock,
            held: None,
            feeds: Vec::with_capacity(receives),
            feed_slots: Vec::with_capacity(receives),
            history: OutputHistory::new(MAX_CHANNELS),
            next_in: None,
            next_out: None,
            block: vec![0.0; MAX_BLOCK * MAX_CHANNELS],
            scratch: vec![0.0; MAX_BLOCK * MAX_CHANNELS],
            out: vec![0.0; MAX_BLOCK * MAX_CHANNELS],
            shared,
        }
    }

    /// Hands something back to the main thread to drop. The queue has room
    /// for everything the main thread can have sent; were it full, the
    /// item would be dropped here, on the real-time thread (see the module
    /// comment), and the main thread would not hear of it.
    fn give_back(back: &SyncSender<Returned>, item: Returned) {
        let _ = back.try_send(item);
    }

    /// Carries out one command from the main thread.
    pub fn command(&mut self, command: ToEngine, back: &SyncSender<Returned>) {
        match command {
            ToEngine::Feed { slot, feed } => {
                match self.feed_slots.iter().position(|&s| s == slot) {
                    Some(at) => {
                        let old = std::mem::replace(&mut self.feeds[at], feed);
                        Self::give_back(back, Returned::Feed(old));
                    }
                    // Within the capacity reserved: one feed per slot.
                    None if self.feeds.len() < self.feeds.capacity() => {
                        self.feeds.push(feed);
                        self.feed_slots.push(slot);
                    }
                    None => Self::give_back(back, Returned::Feed(feed)),
                }
            }
            ToEngine::Unfeed(slot) => self.unfeed(slot, back),
            // The sends are the real-time loop's (see `run_engine`).
            ToEngine::Sends(sends) => Self::give_back(back, Returned::Sends(sends)),
            ToEngine::Clock(Clock::Held) => {
                // Keep running on the last model; let go of its source.
                let old = std::mem::replace(&mut self.clock, Clock::Held);
                Self::give_back(back, Returned::Clock(old));
            }
            ToEngine::Clock(clock) => {
                if self.held.is_some() || matches!(self.clock, Clock::Fixed(_)) {
                    // It ran on another clock: settle on this one.
                    self.line.unlock();
                }
                self.held = None;
                let old = std::mem::replace(&mut self.clock, clock);
                Self::give_back(back, Returned::Clock(old));
                while let Some(feed) = self.feeds.pop() {
                    self.feed_slots.pop();
                    Self::give_back(back, Returned::Feed(feed));
                }
            }
        }
    }

    fn unfeed(&mut self, slot: usize, back: &SyncSender<Returned>) {
        if let Some(at) = self.feed_slots.iter().position(|&s| s == slot) {
            self.feed_slots.swap_remove(at);
            let feed = self.feeds.swap_remove(at);
            Self::give_back(back, Returned::Feed(feed));
        }
    }

    /// The model to follow now.
    fn model(&mut self) -> Option<ClockModel> {
        match &self.clock {
            Clock::None => None,
            Clock::Fixed(model) => Some(*model),
            Clock::Source(source) => {
                if let Some(Some(model)) = source.try_clock() {
                    self.held = Some(model);
                }
                self.held
            }
            Clock::Held => self.held,
        }
    }

    /// One pass at local time `now` (read just before): publishes the card's
    /// clock, writes its inputs (once locked) and reads its outputs.
    pub fn tick(&mut self, now: i64) -> Result<(), Stale> {
        let state = match self.model() {
            None => {
                // No clock: the card stays on this Mac's own clock, and the
                // claim on it stays alive.
                let frame = self.card.frame_at(now);
                if frame.is_finite() {
                    self.card.publish_line(now, frame, 1.0);
                }
                0
            }
            Some(model) => match self.line.tick(&self.card, &model, now) {
                LineState::Settling => 1,
                LineState::Locked => {
                    self.write_inputs(now)?;
                    2
                }
            },
        };
        self.shared.line_state.store(state, Ordering::Relaxed);
        self.shared
            .resyncs
            .store(self.line.resyncs(), Ordering::Relaxed);
        self.read_outputs(now)
    }

    /// The card's whole frame at `now`, if it reads.
    fn present(&self, now: i64) -> Option<u64> {
        let frame = self.card.frame_at(now);
        (frame.is_finite() && frame >= 0.0).then_some(frame.floor() as u64)
    }

    fn write_inputs(&mut self, now: i64) -> Result<(), Stale> {
        let Some(present) = self.present(now) else {
            return Ok(());
        };
        let to = present + DEFAULT_INPUT_LEAD;
        let mut from = self.next_in.unwrap_or(to);
        if from <= present || to.saturating_sub(from) > SKIP_GAP {
            // Fell behind the card (a stall, or settling): what is past
            // cannot be delivered; begin again a lead ahead.
            from = from.max(to);
        } else {
            // How far ahead of the card the input still was when this pass
            // came: the margin the last pass left.
            self.shared
                .lead_min
                .fetch_min(from as i64 - present as i64, Ordering::Relaxed);
        }
        let inputs = self.card.channels().0.min(MAX_CHANNELS);
        while from < to && inputs > 0 {
            let n = ((to - from) as usize).min(MAX_BLOCK);
            let block = &mut self.block[..n * inputs];
            let too_wide = assemble_inputs(
                &self.line,
                &mut self.feeds,
                inputs,
                from,
                n,
                block,
                &mut self.scratch,
            );
            if too_wide > 0 {
                self.shared
                    .too_wide
                    .fetch_add(too_wide as u64, Ordering::Relaxed);
            }
            for (feed, &slot) in self.feeds.iter().zip(&self.feed_slots) {
                let end = feed.first_channel + feed.channels;
                if end > inputs {
                    continue;
                }
                let peak = block
                    .chunks_exact(inputs)
                    .flat_map(|row| &row[feed.first_channel..end])
                    .fold(0f32, |p, s| p.max(s.abs()));
                raise_peak(&self.shared.receive_peaks[slot], peak);
            }
            self.card.write_input(from, block)?;
            from += n as u64;
        }
        self.next_in = Some(from);
        Ok(())
    }

    fn read_outputs(&mut self, now: i64) -> Result<(), Stale> {
        let Some(present) = self.present(now) else {
            return Ok(());
        };
        let to = present.saturating_sub(DEFAULT_OUTPUT_LAG);
        let mut from = self.next_out.unwrap_or(to);
        if from > to || to - from > SKIP_GAP {
            from = to;
        }
        let outputs = self.card.channels().1.min(MAX_CHANNELS);
        while from < to && outputs > 0 {
            let n = ((to - from) as usize).min(MAX_BLOCK);
            let out = &mut self.out[..n * outputs];
            self.card.read_output(from, out)?;
            self.history.push(from, outputs, out);
            from += n as u64;
        }
        self.next_out = Some(from);
        Ok(())
    }

    /// After the card was attached again: settle again, and write and read
    /// from the card's present.
    pub fn reattached(&mut self) {
        self.line.unlock();
        self.next_in = None;
        self.next_out = None;
    }

    /// The source of one send's packets: channels from `first_channel` of the
    /// card's output history.
    pub fn cut<'a>(
        &'a self,
        first_channel: usize,
        channels: usize,
        counters: &'a SendCounters,
    ) -> Cut<'a> {
        Cut {
            line: &self.line,
            history: &self.history,
            first_channel,
            channels,
            counters,
        }
    }
}

/// Cuts a send's packets from the card's output history.
pub struct Cut<'a> {
    line: &'a Line,
    history: &'a OutputHistory,
    first_channel: usize,
    channels: usize,
    counters: &'a SendCounters,
}

impl PacketSource for Cut<'_> {
    /// The packet for media frame `frame` carries the card's output from
    /// [`SEND_BEHIND`] frames before it, stamped with the frame it was taken
    /// at; silence while the card is settling.
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        let taken_at = frame - SEND_BEHIND;
        match self.line.card_frame(taken_at) {
            Some(card_frame) if self.channels > 0 => {
                let frames = samples.len() / self.channels;
                let real = self.history.take(
                    card_frame,
                    frames,
                    self.first_channel,
                    self.channels,
                    samples,
                );
                if real < frames {
                    self.counters.silent.fetch_add(1, Ordering::Relaxed);
                }
                let peak = samples.iter().fold(0f32, |p, s| p.max(s.abs()));
                raise_peak(&self.counters.peak, peak);
            }
            _ => {
                samples.fill(0.0);
                self.counters.silent.fetch_add(1, Ordering::Relaxed);
            }
        }
        taken_at
    }
}

/// One send on the real-time thread.
pub struct SendSlot {
    session: SendSession,
    first_channel: usize,
    channels: usize,
}

/// Puts the calling thread back on the ordinary policy, for work that may
/// block or allocate. Mach's standard policy takes no settings.
fn leave_real_time() {
    const THREAD_STANDARD_POLICY: u32 = 1;
    extern "C" {
        fn mach_thread_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        static mach_task_self_: u32;
        fn thread_policy_set(thread: u32, flavor: u32, info: *mut u32, count: u32) -> i32;
    }
    let mut none = 0u32;
    // SAFETY: sets the policy of the calling thread and frees the port
    // name mach_thread_self gave.
    unsafe {
        let thread = mach_thread_self();
        thread_policy_set(thread, THREAD_STANDARD_POLICY, &mut none, 0);
        mach_port_deallocate(mach_task_self_, thread);
    }
}

fn enter_real_time(shared: &Shared) {
    if !paradiso::realtime::promote_current_thread(1_000_000, 300_000) {
        shared.realtime_refused.store(true, Ordering::Relaxed);
    }
}

/// The real-time thread: runs the engine each millisecond until told to
/// stop or the card is lost. Sends are dropped here, after it leaves
/// real-time scheduling, so their announcements are withdrawn; the engine,
/// holding the card and the feeds, is handed back to be dropped by the
/// caller.
pub fn run_engine(
    mut engine: Engine<Card>,
    mut sends: Vec<SendSlot>,
    commands: Receiver<ToEngine>,
    back: SyncSender<Returned>,
    needs: (u32, u32),
) -> Engine<Card> {
    let shared = engine.shared.clone();
    let (numer, denom) = timebase();
    let ticks_per_second = 1e9 * denom as f64 / numer as f64;
    enter_real_time(&shared);
    let mut next_tick = local_now_ns() + TICK_NS;
    while !shared.stop.load(Ordering::Relaxed) {
        while let Ok(command) = commands.try_recv() {
            match command {
                ToEngine::Sends(new) => {
                    let old = std::mem::replace(&mut sends, new);
                    Engine::<Card>::give_back(&back, Returned::Sends(old));
                }
                command => engine.command(command, &back),
            }
        }
        if sends.is_empty() {
            net::sleep_until(next_tick);
            next_tick += TICK_NS;
            let now = local_now_ns();
            if now - next_tick > 10 * TICK_NS {
                next_tick = now + TICK_NS;
            }
        } else {
            // The first send waits for its packet's time; the rest are due
            // at the same moment.
            for (send, counters) in sends.iter_mut().zip(&shared.sends) {
                let mut cut = engine.cut(send.first_channel, send.channels, counters);
                send.session.send_next(&mut cut);
                counters.sent.store(send.session.sent(), Ordering::Relaxed);
            }
        }
        if engine.tick(local_now_ns()).is_err() {
            if let Some(stopped) = reattach(&mut engine, needs, &shared) {
                shared.note_stopped(stopped);
                break;
            }
        }
        shared
            .input_missing
            .store(engine.card.status().input_missing, Ordering::Relaxed);
        // SAFETY: reads the host clock.
        let now_ticks = unsafe { mach_absolute_time() };
        let idle = card_idle(engine.card.time().host_ticks, now_ticks, ticks_per_second);
        shared.card_idle.store(idle, Ordering::Relaxed);
    }
    leave_real_time();
    drop(sends);
    engine
}

/// The card changed under the command: attach again, off real-time
/// scheduling. Gives why the command must stop, if it must.
fn reattach(engine: &mut Engine<Card>, needs: (u32, u32), shared: &Shared) -> Option<Stopped> {
    leave_real_time();
    shared.waiting_for_card.store(true, Ordering::Relaxed);
    let stopped = loop {
        let reattached = match engine.card.reattach() {
            Ok(()) => {
                let (inputs, outputs) = Card::channels(&engine.card);
                Reattached::Counts(inputs, outputs)
            }
            Err(AttachError::Busy { pid }) => Reattached::Busy(pid),
            Err(_) => Reattached::Unavailable,
        };
        match after_reattach(reattached, needs) {
            AfterStale::CarryOn => {
                engine.reattached();
                break None;
            }
            AfterStale::Stop(stopped) => break Some(stopped),
            AfterStale::TryAgain if shared.stop.load(Ordering::Relaxed) => break None,
            AfterStale::TryAgain => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    shared.waiting_for_card.store(false, Ordering::Relaxed);
    if stopped.is_none() {
        enter_real_time(shared);
    }
    stopped
}

// ------------------------------------------------------------ the main side

/// A stream refused, and what it was refused under.
struct Refusal {
    stream: StreamInfo,
    card: CardClock,
    /// The PTP lock was too noisy to time a stream by.
    noisy: bool,
}

/// Whether to ask again about a stream: not while held off, and not while
/// the stream, the card's clock and the lock's quality are those it was
/// refused under.
fn ask_again(
    refused: Option<&Refusal>,
    stream: &StreamInfo,
    card: CardClock,
    noisy: bool,
    hold_until: i64,
    now: i64,
) -> bool {
    if now < hold_until {
        return false;
    }
    refused.is_none_or(|r| r.stream != *stream || r.card != card || r.noisy != noisy)
}

/// How long the main thread waits for the old sends to come back from the
/// real-time thread after a takeover before it opens the new ones anyway.
const SENDS_BACK_NS: i64 = 2_000_000_000;

/// Whether to stop waiting for the old sends, asked for back at `asked_ns`:
/// they may have been dropped on the real-time thread (a full hand-back
/// queue) and then never come. Opening the new ones without them is safe:
/// the real-time thread takes the commands in order, so it has let go of the
/// old sends (`ToEngine::Sends` of none) before it drives the new.
fn stop_waiting_for_sends(asked_ns: i64, now_ns: i64) -> bool {
    now_ns - asked_ns >= SENDS_BACK_NS
}

/// Where the sends are in being reopened under PTP.
#[derive(Clone, Copy, PartialEq)]
enum Reopen {
    No,
    /// Asked the real-time thread for them back at this local time.
    Withdrawing {
        asked_ns: i64,
    },
    /// Withdrawn: open them again once PTP gives a model.
    Due,
}

/// One receive of the mapping, on the main thread.
struct Receive {
    name: String,
    range: Range,
    running: Option<Running>,
    silence: Silence,
    /// The stream last refused and what it was refused under: asked again
    /// only when one of them changes.
    refused: Option<Refusal>,
    /// Not asked again before this local time.
    hold_until: i64,
    /// The reason last printed, so each is printed once.
    told: Option<Silence>,
    /// Its packets stopped: it is joined again quietly until they return.
    rejoining: bool,
    last: ReceiverStats,
}

struct Running {
    session: ReceiveSession,
    started_ns: i64,
    /// On the card.
    fed: bool,
    /// Its own clock is to time the card once settled.
    as_clock: bool,
}

impl Receive {
    /// Leaves the receive silent, saying why once. `found` is the stream
    /// found for it, if one was.
    fn silent(&mut self, silence: Silence, found: Option<&StreamInfo>) {
        if self.told.as_ref() != Some(&silence) {
            match found {
                Some(stream) => eprintln!(
                    "\"{}\" (found {stream}) is silent on inputs {}: {silence}.",
                    self.name, self.range
                ),
                None => eprintln!(
                    "\"{}\" is silent on inputs {}: {silence}.",
                    self.name, self.range
                ),
            }
            self.told = Some(silence.clone());
        }
        self.silence = silence;
    }
}

/// What the main thread keeps.
struct Main {
    interface: Ipv4Addr,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    options: ReceiveOptions,
    clock: CardClock,
    /// The receive whose own clock times the card.
    clock_owner: Option<usize>,
    receives: Vec<Receive>,
    to_engine: SyncSender<ToEngine>,
    outbox: Outbox,
    has_sends: bool,
    reopen: Reopen,
}

impl Main {
    /// Hands a command to the real-time thread: now if the queue has room,
    /// else on a later pass, after those before it.
    fn tell(&mut self, command: ToEngine) {
        self.outbox.push(command);
        self.outbox.flush(&self.to_engine);
    }

    /// PTP locked during a run that started without it: the card moves to
    /// PTP and every receive is started again under it.
    fn take_ptp(&mut self, ptp: Arc<PtpService>) {
        let grandmaster = ptp.status().grandmaster().unwrap_or_default();
        self.tell(ToEngine::Clock(Clock::Source(ptp)));
        if self.has_sends {
            self.tell(ToEngine::Sends(Vec::new()));
            self.reopen = Reopen::Withdrawing {
                asked_ns: local_now_ns(),
            };
        }
        self.clock = CardClock::Ptp;
        self.clock_owner = None;
        for receive in &mut self.receives {
            receive.running = None;
            receive.refused = None;
            receive.hold_until = 0;
            receive.rejoining = false;
            receive.silence = Silence::NotFound;
        }
        eprintln!(
            "The clock is now PTP (grandmaster {grandmaster}); the card settles on it and the \
             streams are joined again{}.",
            if self.has_sends {
                "; the sends are withdrawn and announced again with the PTP clock"
            } else {
                ""
            }
        );
    }

    /// Looks after receive `slot`: drops it when its packets stopped, gives
    /// the card its clock once settled, starts it when it is found.
    fn look_after(&mut self, slot: usize, browser: &Browser, now: i64) {
        if self.receives[slot].running.is_some() {
            self.check_running(slot, now);
            return;
        }
        let receive = &self.receives[slot];
        let Some(stream) = browser.find(&receive.name) else {
            if receive.silence != Silence::Stopped {
                self.receives[slot].silence = Silence::NotFound;
            }
            return;
        };
        // Another stream's clock is about to time the card.
        let pending = self.receives.iter().any(|r| {
            r.running
                .as_ref()
                .is_some_and(|running| running.as_clock && !running.fed)
        });
        let card = match self.clock {
            CardClock::Waiting if pending => CardClock::Stream,
            clock => clock,
        };
        let locked = self.ptp.as_ref().is_some_and(|ptp| ptp.clock().is_some());
        let jitter = self
            .ptp
            .as_ref()
            .map_or(0.0, |ptp| ptp.status().follower.jitter_ns);
        let noisy = locked && noisy(jitter);
        let receive = &self.receives[slot];
        if !ask_again(
            receive.refused.as_ref(),
            &stream,
            card,
            noisy,
            receive.hold_until,
            now,
        ) {
            return;
        }
        let timing = predict_timing(
            self.options.stream_clock,
            &stream.ref_clock,
            self.domain,
            locked,
            jitter,
        );
        let offer = Offer::new(stream.channels, stream.sample_rate, &stream.ref_clock);
        let range = self.receives[slot].range;
        let as_clock = match may_hear(range.size(), offer, self.domain, card, &timing) {
            Hearing::Yes => false,
            Hearing::AsClock => true,
            Hearing::Later => return,
            Hearing::No(silence) => {
                let receive = &mut self.receives[slot];
                receive.refused = Some(Refusal {
                    stream: stream.clone(),
                    card,
                    noisy,
                });
                receive.silent(silence, Some(&stream));
                return;
            }
        };
        let ptp = self
            .ptp
            .clone()
            .filter(|_| names_our_ptp(&stream.ref_clock, self.domain));
        let session = match ReceiveSession::start(self.interface, &stream, ptp, self.options) {
            Ok(session) => session,
            Err(error) => {
                let receive = &mut self.receives[slot];
                receive.refused = Some(Refusal {
                    stream: stream.clone(),
                    card,
                    noisy,
                });
                receive.silent(Silence::Failed(error.to_string()), Some(&stream));
                return;
            }
        };
        // The lock moved between asking and starting: drop it and ask again
        // after a while, so a lock flickering about the threshold does not
        // join and leave the stream every pass.
        if matches!(session.timing(), Timing::Ptp) != matches!(timing, Timing::Ptp) {
            self.receives[slot].hold_until = now + HOLD_OFF_NS;
            return;
        }
        let receive = &mut self.receives[slot];
        receive.last = session.stats();
        receive.refused = None;
        if !receive.rejoining {
            receive.told = None;
            eprintln!(
                "Receiving {stream} onto inputs {range}{}",
                if as_clock {
                    "; the card will follow its own clock once it settles"
                } else {
                    ""
                }
            );
        }
        let feed = (!as_clock).then(|| feed_for(&session, range));
        receive.running = Some(Running {
            session,
            started_ns: now,
            fed: feed.is_some(),
            as_clock,
        });
        receive.silence = if as_clock {
            Silence::ClockSettling
        } else {
            Silence::NotFound
        };
        if let Some(feed) = feed {
            self.tell(ToEngine::Feed { slot, feed });
        }
    }

    fn check_running(&mut self, slot: usize, now: i64) {
        let Some(running) = &self.receives[slot].running else {
            return;
        };
        let since = running
            .session
            .last_packet_ns()
            .unwrap_or(running.started_ns)
            .max(running.started_ns);
        if running.session.health() == Health::Stopped || now - since > QUIET_NS {
            if running.fed {
                self.tell(ToEngine::Unfeed(slot));
            }
            if self.clock_owner == Some(slot) {
                self.tell(ToEngine::Clock(Clock::Held));
                self.clock = CardClock::Waiting;
                self.clock_owner = None;
            }
            let receive = &mut self.receives[slot];
            receive.running = None;
            receive.rejoining = true;
            receive.silent(Silence::Stopped, None);
            return;
        }
        if self.receives[slot].rejoining && running.session.last_packet_ns().is_some() {
            let receive = &mut self.receives[slot];
            receive.rejoining = false;
            receive.told = None;
            eprintln!("\"{}\": packets are arriving again.", receive.name);
        }
        let Some(running) = &self.receives[slot].running else {
            return;
        };
        if running.as_clock && !running.fed {
            let clock = running.session.clock();
            if running.session.settled()
                && clock.clock().is_some()
                && self.clock == CardClock::Waiting
            {
                let feed = feed_for(&running.session, self.receives[slot].range);
                self.tell(ToEngine::Clock(Clock::Source(clock)));
                self.tell(ToEngine::Feed { slot, feed });
                self.clock = CardClock::Stream;
                self.clock_owner = Some(slot);
                if let Some(running) = &mut self.receives[slot].running {
                    running.fed = true;
                }
                eprintln!(
                    "The card follows the clock of \"{}\".",
                    self.receives[slot].name
                );
            }
        }
    }
}

/// A receive's place on the card. Its width is the stream's, which equals
/// the range's (checked before it started).
fn feed_for(session: &ReceiveSession, range: Range) -> InputFeed {
    InputFeed {
        first_channel: (range.first - 1) as usize,
        channels: range.size() as usize,
        reader: session.reader(),
        media: session.media(),
        delay_frames: session.read_behind_frames().max(LEAST_DELAY),
    }
}

/// What to say when `--link-offset-ms` asks for less than the card's least
/// delay ([`LEAST_DELAY`], 5 ms), which receives are then read at.
fn link_offset_raised(ms: f64) -> Option<String> {
    let frames = (ms * 48.0).round() as u32;
    (frames < LEAST_DELAY).then(|| {
        format!(
            "--link-offset-ms {ms} is below the card's least delay: receives are read {} ms \
             ({LEAST_DELAY} frames) behind their timestamps.",
            LEAST_DELAY as f64 / 48.0
        )
    })
}

/// The highest (input, output) channel the mapping names.
fn needs(mapping: &Mapping) -> (u32, u32) {
    let inputs = mapping.receives.iter().map(|r| r.channels.last).max();
    let outputs = mapping.sends.iter().map(|s| s.channels.last).max();
    (inputs.unwrap_or(0), outputs.unwrap_or(0))
}

/// Sizes the card as the mapping asks, waiting for the change to land.
fn size_card(card: &mut Card, mapping: &Mapping) -> crate::Result<()> {
    let (inputs, outputs) = Card::channels(card);
    let want = mapping.card_size((inputs as u32, outputs as u32));
    if want == (inputs as u32, outputs as u32) {
        return Ok(());
    }
    control::set_channels(want.0, want.1)?;
    eprintln!(
        "Sizing the card to {} in, {} out (from {inputs} in, {outputs} out)...",
        want.0, want.1
    );
    let give_up = local_now_ns() + RESIZE_NS;
    while local_now_ns() < give_up {
        // The heartbeat (it does nothing until the card is ours again).
        card.publish_clock(1.0);
        std::thread::sleep(Duration::from_millis(100));
        match card.reattach() {
            Ok(()) if Card::channels(card) == (want.0 as usize, want.1 as usize) => return Ok(()),
            Ok(()) => {}
            Err(error @ AttachError::Busy { .. }) => return Err(error.into()),
            Err(_) => {}
        }
    }
    Err(format!(
        "the card did not take {} in, {} out within 5 s",
        want.0, want.1
    )
    .into())
}

/// Reads and checks the mapping from the file and the flags.
fn read_mapping(args: &CardArgs) -> crate::Result<Mapping> {
    let mut mapping = match &args.file {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            mapping::from_toml(&text)?
        }
        None => Mapping::default(),
    };
    mapping.merge_flags(&args.receives, &args.sends, args.inputs, args.outputs)?;
    mapping.check()?;
    if let Some(ms) = args.link_offset_ms {
        if !(ms.is_finite() && (0.0..=1000.0).contains(&ms)) {
            return Err("--link-offset-ms takes 0 to 1000".into());
        }
        if let Some(note) = link_offset_raised(ms) {
            eprintln!("{note}");
        }
    }
    Ok(mapping)
}

pub fn run(
    interface: Ipv4Addr,
    options: PtpOptions,
    lookup: Lookup,
    args: CardArgs,
) -> crate::Result<()> {
    let mapping = read_mapping(&args)?;
    if !control::installed() {
        return Err(AttachError::NotInstalled.into());
    }
    let mut card = Card::own()?;
    // From here until the real-time thread runs, the heartbeat is kept up
    // by hand: another program may take a card whose owner is silent for 2 s.
    size_card(&mut card, &mapping)?;
    card.publish_clock(1.0);
    let (inputs, outputs) = Card::channels(&card);
    eprintln!("Owning the Paradiso sound card: {inputs} in, {outputs} out.");
    if let Err(error) = control::clear_names()
        .and_then(|()| control::set_names(&mapping.input_names(), &mapping.output_names()))
    {
        eprintln!("Channel names not set: {error}");
    }
    card.publish_clock(1.0);

    // The clock. With --stream-clock PTP is started only for sends that
    // need it; with --free-run it is started but not waited for, and takes
    // the clock if it locks later.
    let use_ptp = !args.stream_clock || (!mapping.sends.is_empty() && !args.free_run);
    let ptp = match use_ptp {
        true => Some(Arc::new(PtpService::start(interface, options)?)),
        false => None,
    };
    let locked = match &ptp {
        Some(ptp) if !args.free_run => wait_for_lock(&card, ptp, 15),
        _ => None,
    };
    if crate::stopped() {
        return Ok(());
    }
    let (clock, engine_clock, send_model) = match (locked, &ptp) {
        (Some(model), Some(ptp)) => (CardClock::Ptp, Clock::Source(ptp.clone()), Some(model)),
        _ if mapping.sends.is_empty() => (CardClock::Waiting, Clock::None, None),
        _ if args.free_run => {
            let model = ClockModel::fixed(local_now_ns(), net::system_tai_ns());
            (CardClock::Mac, Clock::Fixed(model), Some(model))
        }
        _ => {
            return Err("no PTP master on this network; AES67 receivers need one. \
                        Add --grandmaster to serve the clock from this machine, or \
                        --free-run to send without one"
                .into())
        }
    };
    let later = match ptp.is_some() {
        true => " until PTP locks",
        false => "",
    };
    match clock {
        CardClock::Waiting => {
            eprintln!("No PTP lock: the card follows the first stream's own clock{later}.")
        }
        CardClock::Mac => {
            eprintln!("Free-running: the card and the sends on this Mac's clock{later}.")
        }
        _ => {}
    }

    let sends = match send_model {
        Some(model) => open_sends(
            interface,
            &mapping,
            options.domain,
            ptp.clone().filter(|_| clock == CardClock::Ptp),
            model,
        )?,
        None => Vec::new(),
    };
    if clock == CardClock::Ptp && !sends.is_empty() {
        if let Some(ptp) = &ptp {
            note_noisy_sends(ptp);
        }
    }
    card.publish_clock(1.0);
    let browser = match mapping.receives.is_empty() {
        true => None,
        false => Some(crate::start_browser(interface, &lookup)?),
    };
    card.publish_clock(1.0);

    // The real-time thread.
    timebase();
    let shared = Arc::new(Shared::new(mapping.receives.len(), sends.len()));
    let engine = Engine::new(card, engine_clock, mapping.receives.len(), shared.clone());
    let (commands_room, back_room) = queue_sizes(mapping.receives.len());
    let (to_engine, commands) = sync_channel(commands_room);
    let (back, returned) = sync_channel(back_room);
    let needs = needs(&mapping);
    let thread = std::thread::Builder::new()
        .name("paradiso-card".into())
        .spawn(move || run_engine(engine, sends, commands, back, needs))?;

    let mut main = Main {
        interface,
        domain: options.domain,
        ptp,
        options: ReceiveOptions {
            stream_clock: args.stream_clock,
            hold_delay: args.hold_delay,
            read_behind_frames: args.link_offset_ms.map(|ms| (ms * 48.0).round() as u32),
        },
        clock,
        clock_owner: None,
        receives: mapping
            .receives
            .iter()
            .map(|r| Receive {
                name: r.stream.clone(),
                range: r.channels,
                running: None,
                silence: Silence::NotFound,
                refused: None,
                hold_until: 0,
                told: None,
                rejoining: false,
                last: ReceiverStats::default(),
            })
            .collect(),
        to_engine,
        outbox: Outbox::new(),
        has_sends: !mapping.sends.is_empty(),
        reopen: Reopen::No,
    };
    let result = main_loop(
        &mut main, browser, &shared, &mapping, &returned, &args, &thread,
    );

    // Stop the real-time thread (it drops the sends, withdrawing their
    // announcements), then leave the streams, then release the card.
    shared.stop.store(true, Ordering::Relaxed);
    let joined = thread.join();
    main.receives.clear();
    while returned.try_recv().is_ok() {}
    match joined {
        Ok(engine) => {
            drop(engine);
            eprintln!("Stopped: sends withdrawn, streams left, card released.");
            result
        }
        Err(_) => Err("the card's thread failed; the card is released".into()),
    }
}

/// Waits up to `seconds` for a PTP lock, as `paradiso send` does, keeping
/// the card's heartbeat up meanwhile.
fn wait_for_lock(card: &Card, ptp: &PtpService, seconds: u64) -> Option<ClockModel> {
    let give_up = local_now_ns() + seconds as i64 * 1_000_000_000;
    let mut said = false;
    while !crate::stopped() && local_now_ns() < give_up {
        card.publish_clock(1.0);
        if let Some(model) = ptp.clock() {
            eprintln!("{}", crate::ptp_line(&ptp.status()));
            return Some(model);
        }
        if !said {
            eprintln!("PTP: waiting up to {seconds} s for a lock...");
            said = true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// Says so when the sends are timed by a PTP lock noisier than receives
/// accept.
fn note_noisy_sends(ptp: &PtpService) {
    let jitter = ptp.status().follower.jitter_ns;
    if noisy(jitter) {
        eprintln!(
            "The PTP lock is noisy (jitter {:.1} ms, over the 1 ms receivers accept): the sends \
             are timed by it all the same, and receivers may time them by their packets instead.",
            jitter / 1e6
        );
    }
}

/// Opens the mapping's sends on `model`, under `ptp` if given.
fn open_sends(
    interface: Ipv4Addr,
    mapping: &Mapping,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    model: ClockModel,
) -> crate::Result<Vec<SendSlot>> {
    let mut sends = Vec::with_capacity(mapping.sends.len());
    for map in &mapping.sends {
        let session = SendSession::open(
            interface,
            SendConfig {
                name: map.name.clone(),
                destination: map.destination,
                port: map.port.unwrap_or(5004),
                channels: map.channels.size() as u16,
                domain,
            },
            ptp.clone(),
            model,
        )?;
        eprintln!("Sending {} from outputs {}", session.stream(), map.channels);
        sends.push(SendSlot {
            session,
            first_channel: (map.channels.first - 1) as usize,
            channels: map.channels.size() as usize,
        });
    }
    Ok(sends)
}

fn main_loop(
    main: &mut Main,
    mut browser: Option<Browser>,
    shared: &Shared,
    mapping: &Mapping,
    returned: &Receiver<Returned>,
    args: &CardArgs,
    thread: &std::thread::JoinHandle<Engine<Card>>,
) -> crate::Result<()> {
    let until = crate::deadline(args.seconds);
    let mut settle = SettleTimer::default();
    let needs = needs(mapping);
    let mut events = Vec::new();
    let mut next_report = local_now_ns() + 1_000_000_000;
    let mut last_sent = vec![0u64; mapping.sends.len()];
    let mut told_refused = false;
    let mut late_ptp = LatePtp::default();
    while !crate::stopped() && local_now_ns() < until {
        if let Some(stopped) = shared.stopped(needs) {
            return Err(stopped.to_string().into());
        }
        if thread.is_finished() {
            // It ends on its own only for a reason it gives, or by failing.
            return Err(match shared.stopped(needs) {
                Some(stopped) => stopped.to_string().into(),
                None => "the card's thread ended unexpectedly".into(),
            });
        }
        // What the real-time thread let go of is dropped here (sends
        // dropped are withdrawn).
        while let Ok(item) = returned.try_recv() {
            if let Returned::Sends(old) = item {
                if !old.is_empty() && matches!(main.reopen, Reopen::Withdrawing { .. }) {
                    main.reopen = Reopen::Due;
                }
            }
        }
        if let Reopen::Withdrawing { asked_ns } = main.reopen {
            if stop_waiting_for_sends(asked_ns, local_now_ns()) {
                eprintln!(
                    "The old sends did not come back from the card's thread within 2 s; \
                     the new ones are opened anyway (the card's thread lets go of the old ones \
                     before it starts the new)."
                );
                main.reopen = Reopen::Due;
            }
        }
        // A PTP lock heard after the start takes the card's clock only once
        // steady enough to follow; a noisy one is told of once.
        if main.clock != CardClock::Ptp {
            if let Some(ptp) = main.ptp.clone() {
                let locked = ptp.clock().is_some();
                let jitter = ptp.status().follower.jitter_ns;
                match late_ptp.judge(locked, jitter, local_now_ns()) {
                    LateLock::Take => main.take_ptp(ptp),
                    LateLock::TooNoisy { jitter_ns } => {
                        eprintln!("{}", late_lock_too_noisy(jitter_ns, main.clock))
                    }
                    LateLock::Wait => {}
                }
            }
        }
        if main.reopen == Reopen::Due {
            if let Some((ptp, model)) = main
                .ptp
                .clone()
                .and_then(|ptp| ptp.clock().map(|model| (ptp, model)))
            {
                let sends = open_sends(
                    main.interface,
                    mapping,
                    main.domain,
                    Some(ptp.clone()),
                    model,
                )?;
                eprintln!(
                    "The sends are announced again, with the PTP clock in their descriptions."
                );
                note_noisy_sends(&ptp);
                main.tell(ToEngine::Sends(sends));
                main.reopen = Reopen::No;
            }
        }
        main.outbox.flush(&main.to_engine);
        match &mut browser {
            Some(browser) => {
                browser.poll(&mut events)?;
                events.clear();
                let now = local_now_ns();
                for slot in 0..main.receives.len() {
                    main.look_after(slot, browser, now);
                }
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
        if !told_refused && shared.realtime_refused.load(Ordering::Relaxed) {
            told_refused = true;
            eprintln!(
                "Real-time scheduling was refused; the card may miss frames when the Mac is busy."
            );
        }

        let now = local_now_ns();
        if now < next_report {
            continue;
        }
        next_report += 1_000_000_000;
        let line_state = shared.line_state.load(Ordering::Relaxed);
        let settled_for = settle.settling_for(line_state == 1, main.clock, now);
        let clock = match (line_state, main.clock) {
            (0, _) => ClockLine::Waiting,
            (1, CardClock::Waiting) => ClockLine::Held,
            (1, clock) if settled_for.is_some_and(|ns| ns > LONG_SETTLE_NS) => {
                ClockLine::SettlingLong {
                    clock,
                    seconds: (settled_for.unwrap_or(0) / 1_000_000_000) as u64,
                    why: settle_why(
                        shared.card_idle.load(Ordering::Relaxed),
                        clock,
                        main.ptp.as_ref().map(|ptp| ptp.status().follower.jitter_ns),
                    ),
                }
            }
            (1, clock) => ClockLine::Settling(clock),
            (_, CardClock::Ptp) => match &main.ptp {
                Some(ptp) => ClockLine::Ptp(crate::ptp_line(&ptp.status())),
                None => ClockLine::Settling(CardClock::Ptp),
            },
            (_, CardClock::Stream) => ClockLine::StreamTimed(
                main.clock_owner
                    .map(|slot| main.receives[slot].name.clone())
                    .unwrap_or_default(),
            ),
            (_, CardClock::Mac) => ClockLine::FreeRunning,
            (_, CardClock::Waiting) => ClockLine::Held,
        };
        let lead = shared.lead_min.swap(i64::MAX, Ordering::Relaxed);
        let card = CardLine {
            clock,
            resyncs: shared.resyncs.load(Ordering::Relaxed),
            input_missing: shared.input_missing.load(Ordering::Relaxed),
            lead_frames: (lead != i64::MAX).then_some(lead),
            feeds_too_wide: shared.too_wide.load(Ordering::Relaxed),
            waiting_for_card: shared.waiting_for_card.load(Ordering::Relaxed),
        };
        let mut streams = Vec::new();
        for (slot, receive) in main.receives.iter_mut().enumerate() {
            let peak = take_peak(&shared.receive_peaks[slot]);
            let state = match &receive.running {
                Some(running) if running.fed => {
                    let stats = running.session.stats();
                    let state = StreamState::Receiving {
                        packets: stats.packets - receive.last.packets,
                        lost: stats.lost,
                        late: stats.too_late,
                        peak,
                    };
                    receive.last = stats;
                    state
                }
                _ => StreamState::Silent(receive.silence.clone()),
            };
            streams.push(StreamLine {
                name: receive.name.clone(),
                range: receive.range,
                state,
            });
        }
        for (index, map) in mapping.sends.iter().enumerate() {
            let counters = &shared.sends[index];
            let sent = counters.sent.load(Ordering::Relaxed);
            streams.push(StreamLine {
                name: map.name.clone(),
                range: map.channels,
                state: StreamState::Sending {
                    // A send reopened under PTP counts from 0 again.
                    packets: sent.saturating_sub(last_sent[index]),
                    peak: take_peak(&counters.peak),
                    silent: counters.silent.load(Ordering::Relaxed),
                },
            });
            last_sent[index] = sent;
        }
        println!("{}", status_line(&card, &streams));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_sends_are_reopened_after_a_deadline_without_the_old_ones() {
        let asked = 7_000_000_000;
        assert!(!super::stop_waiting_for_sends(asked, asked));
        assert!(!super::stop_waiting_for_sends(
            asked,
            asked + super::SENDS_BACK_NS - 1
        ));
        assert!(super::stop_waiting_for_sends(
            asked,
            asked + super::SENDS_BACK_NS
        ));
    }

    #[test]
    fn a_link_offset_below_the_least_delay_is_said_to_be_raised() {
        let note = super::link_offset_raised(1.0).expect("1 ms is raised");
        assert!(note.contains("5 ms (240 frames)"), "{note}");
        assert!(super::link_offset_raised(0.0).is_some());
        assert!(super::link_offset_raised(4.9).is_some());
        assert_eq!(super::link_offset_raised(5.0), None);
        assert_eq!(super::link_offset_raised(10.0), None);
    }
    use super::*;
    use paradiso::ring::{ring, RingWriter};
    use paradiso::send_session::FRAMES_PER_PACKET;
    use std::cell::RefCell;

    const PTP_NOW: i64 = 1_797_000_000_000_000_000;
    const START: i64 = 6_000_000_000;
    const MS: i64 = 1_000_000;
    const MEDIA: MediaClock = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };

    #[test]
    fn whole_24_bit_steps_survive_l24_bit_for_bit() {
        // The bench's --steps24 signal (k / 2^23, 1 <= |k| <= 838) through
        // a send's encoding and a receive's decoding.
        use paradiso::proto::pcm::{decode_f32, encode_f32, Encoding};
        let samples: Vec<f32> = (-838i32..=838)
            .filter(|k| *k != 0)
            .map(|k| k as f32 / 8_388_608.0)
            .collect();
        let mut bytes = vec![0u8; samples.len() * 3];
        assert_eq!(encode_f32(Encoding::L24, &samples, &mut bytes), bytes.len());
        let mut back = vec![1.0f32; samples.len()];
        assert_eq!(decode_f32(Encoding::L24, &bytes, &mut back), samples.len());
        for (a, b) in samples.iter().zip(&back) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
        assert!(samples.iter().all(|s| s.abs() <= 1e-4));
    }

    #[test]
    fn local_time_becomes_host_ticks_exactly() {
        // Apple silicon: 125/3 ns a tick.
        assert_eq!(ns_to_ticks(0, (125, 3)), 0);
        assert_eq!(ns_to_ticks(1_000_000_000, (125, 3)), 24_000_000);
        assert_eq!(ns_to_ticks(125, (125, 3)), 3);
        assert_eq!(ns_to_ticks(41, (125, 3)), 1);
        // Intel: a tick is a nanosecond.
        assert_eq!(ns_to_ticks(123_456_789, (1, 1)), 123_456_789);
        // Large times keep their precision.
        let day = 86_400 * 1_000_000_000i64;
        assert_eq!(ns_to_ticks(day * 365, (125, 3)), 24_000_000 * 86_400 * 365);
        assert_eq!(ns_to_ticks(-5, (125, 3)), 0);
    }

    #[test]
    fn the_local_clock_is_the_host_clock() {
        // Read in close order, the two agree within the reads' spacing.
        for _ in 0..10 {
            // SAFETY: reads the host clock.
            let before = unsafe { mach_absolute_time() };
            let ticks = ns_to_ticks(local_now_ns(), timebase());
            let after = unsafe { mach_absolute_time() };
            let slack = 2 * 24_000; // 2 ms, at most, in ticks of 1/24 MHz
            assert!(
                ticks + slack >= before && ticks <= after + slack,
                "{before} {ticks} {after}"
            );
        }
    }

    /// A card that follows the published line at once and exactly; before
    /// one it runs at 48 kHz on the local clock.
    struct FakeCard {
        state: RefCell<Fake>,
    }

    struct Fake {
        line: Option<(i64, f64, f64)>,
        channels: (usize, usize),
        /// Every input write: (first frame, samples).
        writes: Vec<(u64, Vec<f32>)>,
    }

    impl FakeCard {
        fn new(inputs: usize, outputs: usize) -> FakeCard {
            FakeCard {
                state: RefCell::new(Fake {
                    line: None,
                    channels: (inputs, outputs),
                    writes: Vec::new(),
                }),
            }
        }

        fn take_writes(&self) -> Vec<(u64, Vec<f32>)> {
            std::mem::take(&mut self.state.borrow_mut().writes)
        }
    }

    impl CardIo for FakeCard {
        fn channels(&self) -> (usize, usize) {
            self.state.borrow().channels
        }
        fn frame_at(&self, local_ns: i64) -> f64 {
            match self.state.borrow().line {
                Some((at, frame, ratio)) => frame + (local_ns - at) as f64 * 48e-6 * ratio,
                None => 2_000_000.0 + (local_ns - START) as f64 * 48e-6,
            }
        }
        fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
            self.state.borrow_mut().line = Some((local_ns, frame, ratio));
        }
        fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
            self.state
                .borrow_mut()
                .writes
                .push((frame, samples.to_vec()));
            Ok(())
        }
        fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
            let outputs = self.state.borrow().channels.1;
            for (i, row) in out.chunks_exact_mut(outputs).enumerate() {
                for (c, sample) in row.iter_mut().enumerate() {
                    *sample = output(frame + i as u64, c);
                }
            }
            Ok(out.len() / outputs)
        }
    }

    /// What the fake card's output holds at a frame and channel.
    fn output(frame: u64, channel: usize) -> f32 {
        (frame % 1_000_000) as f32 + 1.0 + channel as f32 * 0.25
    }

    /// A received sample, by RTP timestamp and channel; never zero.
    fn value(ts: u32, channel: usize) -> f32 {
        let v = (ts % 100_000) as f32 + 1.0;
        if channel == 0 {
            v
        } else {
            -v
        }
    }

    fn model(drift: f64) -> ClockModel {
        ClockModel {
            local_ref: START,
            ptp_ref: PTP_NOW,
            drift,
        }
    }

    /// A stream arriving as a sender on `model`'s clock would send it.
    struct Sender {
        writer: RingWriter,
        media: MediaClock,
        next: Option<u32>,
    }

    impl Sender {
        fn new(writer: RingWriter, media: MediaClock) -> Sender {
            Sender {
                writer,
                media,
                next: None,
            }
        }

        /// Puts every frame up to the present.
        fn run_to(&mut self, model: &ClockModel, now: i64) {
            let head = self.media.timestamp_at(model.ptp_ns(now));
            let from = *self.next.get_or_insert(head.wrapping_sub(4_800));
            let frames = head.wrapping_sub(from);
            let samples: Vec<f32> = (0..frames)
                .flat_map(|i| {
                    let ts = from.wrapping_add(i);
                    [value(ts, 0), value(ts, 1)]
                })
                .collect();
            self.writer.put(from, &samples);
            self.next = Some(head);
        }
    }

    struct Bench {
        engine: Engine<FakeCard>,
        shared: Arc<Shared>,
        back: SyncSender<Returned>,
        returned: Receiver<Returned>,
        now: i64,
    }

    impl Bench {
        fn new(clock: Clock, receives: usize, sends: usize) -> Bench {
            let shared = Arc::new(Shared::new(receives, sends));
            let engine = Engine::new(FakeCard::new(6, 4), clock, receives, shared.clone());
            let (back, returned) = sync_channel(16);
            Bench {
                engine,
                shared,
                back,
                returned,
                now: START,
            }
        }

        /// Ticks each millisecond for `ms` ms, the sender (if any) keeping up.
        fn run(&mut self, ms: i64, mut sender: Option<(&mut Sender, &ClockModel)>) {
            for _ in 0..ms {
                self.now += MS;
                if let Some((sender, model)) = &mut sender {
                    sender.run_to(model, self.now);
                }
                self.engine.tick(self.now).unwrap();
            }
        }

        /// Ticks until the line locks, at most 10 s.
        fn settle(&mut self, mut sender: Option<(&mut Sender, &ClockModel)>) {
            for _ in 0..10_000 {
                self.run(1, sender.as_mut().map(|(s, m)| (&mut **s, *m)));
                if self.shared.line_state.load(Ordering::Relaxed) == 2 {
                    return;
                }
            }
            panic!("never locked");
        }

        fn command(&mut self, command: ToEngine) {
            self.engine.command(command, &self.back);
        }
    }

    fn feed(
        first_channel: usize,
        reader: paradiso::ring::RingReader,
        media: MediaClock,
    ) -> InputFeed {
        InputFeed {
            first_channel,
            channels: 2,
            reader,
            media,
            delay_frames: 480,
        }
    }

    /// Every write is the next stretch of frames: forward, each frame once.
    fn assert_forward(writes: &[(u64, Vec<f32>)], inputs: usize, from: Option<u64>) -> u64 {
        let mut next = from;
        for (frame, samples) in writes {
            if let Some(next) = next {
                assert!(*frame >= next, "frame {frame} written again (next {next})");
            }
            next = Some(frame + (samples.len() / inputs) as u64);
        }
        next.unwrap_or(0)
    }

    #[test]
    fn a_feed_is_heard_on_its_channels_only_and_falls_silent_when_removed() {
        let model = model(20e-6);
        let mut bench = Bench::new(Clock::Fixed(model), 1, 0);
        let media = MediaClock {
            sample_rate: 48_000,
            offset: 1_234,
        };
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, media);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(3, reader, media),
        });
        bench.settle(Some((&mut sender, &model)));
        bench.engine.card.take_writes();
        bench.run(200, Some((&mut sender, &model)));
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        let end = assert_forward(&writes, 6, None);
        for (first, samples) in &writes {
            for (i, row) in samples.as_chunks::<6>().0.iter().enumerate() {
                let card_frame = *first + i as u64;
                let media_frame = bench.engine.line.media_frame(card_frame as i64).unwrap();
                let ts = media.timestamp(media_frame).wrapping_sub(480);
                let want = [0.0, 0.0, 0.0, value(ts, 0), value(ts, 1), 0.0];
                assert_eq!(*row, want, "card frame {card_frame}");
            }
        }
        assert!(take_peak(&bench.shared.receive_peaks[0]) > 0.0);
        let lead = bench.shared.lead_min.load(Ordering::Relaxed);
        assert!(
            (0..=DEFAULT_INPUT_LEAD as i64).contains(&lead),
            "lead {lead}"
        );

        bench.command(ToEngine::Unfeed(0));
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Feed(_))));
        bench.run(100, Some((&mut sender, &model)));
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        assert_forward(&writes, 6, Some(end));
        assert!(writes.iter().all(|(_, s)| s.iter().all(|&v| v == 0.0)));
    }

    #[test]
    fn a_send_cuts_its_channels_from_the_history_and_is_silent_while_settling() {
        let model = model(-30e-6);
        let mut bench = Bench::new(Clock::Fixed(model), 0, 1);
        let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * 2];
        let frame = MEDIA.frame(model.ptp_ns(START)) - 48;
        {
            let mut cut = bench.engine.cut(1, 2, &bench.shared.sends[0]);
            let taken = cut.fill(frame, &model, &MEDIA, &mut samples);
            assert_eq!(taken, frame - SEND_BEHIND);
        }
        assert!(samples.iter().all(|&s| s == 0.0));
        assert_eq!(bench.shared.sends[0].silent.load(Ordering::Relaxed), 1);

        bench.settle(None);
        bench.run(20, None);
        // The packet whose last frame is now.
        let frame = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
        let mut cut = bench.engine.cut(1, 2, &bench.shared.sends[0]);
        let taken = cut.fill(frame, &model, &MEDIA, &mut samples);
        assert_eq!(taken, frame - SEND_BEHIND);
        let card_frame = bench.engine.line.card_frame(taken).unwrap() as u64;
        for (i, row) in samples.as_chunks::<2>().0.iter().enumerate() {
            let f = card_frame + i as u64;
            assert_eq!(*row, [output(f, 1), output(f, 2)], "card frame {f}");
        }
        assert_eq!(bench.shared.sends[0].silent.load(Ordering::Relaxed), 1);
        assert!(take_peak(&bench.shared.sends[0].peak) > 0.0);
    }

    #[test]
    fn a_new_clock_takes_the_feeds_off_and_writes_nothing_until_locked_again() {
        let first = model(20e-6);
        let mut bench = Bench::new(Clock::Fixed(first), 1, 0);
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, MEDIA);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(0, reader, MEDIA),
        });
        bench.settle(Some((&mut sender, &first)));
        bench.run(50, Some((&mut sender, &first)));
        let end = assert_forward(&bench.engine.card.take_writes(), 6, None);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);

        // PTP takes over: another clock, 5 ms and 40 ppm away.
        let ptp = ClockModel {
            local_ref: bench.now,
            ptp_ref: first.ptp_ns(bench.now) + 5 * MS,
            drift: -20e-6,
        };
        bench.command(ToEngine::Clock(Clock::Fixed(ptp)));
        let mut feeds = 0;
        let mut clocks = 0;
        while let Ok(item) = bench.returned.try_recv() {
            match item {
                Returned::Feed(_) => feeds += 1,
                Returned::Clock(_) => clocks += 1,
                Returned::Sends(_) => unreachable!(),
            }
        }
        assert_eq!((feeds, clocks), (1, 1));
        bench.run(1, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 1);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 1);
        // Settling: nothing written at all.
        let mut settling_ms = 0;
        while bench.shared.line_state.load(Ordering::Relaxed) != 2 {
            bench.run(1, None);
            settling_ms += 1;
            assert!(settling_ms < 10_000, "never locked again");
            if bench.shared.line_state.load(Ordering::Relaxed) != 2 {
                assert!(bench.engine.card.take_writes().is_empty());
            }
        }
        assert!(settling_ms > 1_000, "locked again too soon");
        bench.engine.card.take_writes();
        bench.run(50, None);
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        // Forward from what was written before, and silent: the old feed is gone.
        assert_forward(&writes, 6, Some(end));
        assert!(writes.iter().all(|(_, s)| s.iter().all(|&v| v == 0.0)));
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn with_no_clock_the_card_runs_on_its_own_and_nothing_is_written() {
        let mut bench = Bench::new(Clock::None, 1, 0);
        bench.run(3_000, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 0);
        assert!(bench.engine.card.take_writes().is_empty());
        let (_, _, ratio) = bench.engine.card.state.borrow().line.unwrap();
        assert_eq!(ratio, 1.0);
        // The first clock is no change of clock: no resync.
        bench.command(ToEngine::Clock(Clock::Fixed(model(10e-6))));
        bench.settle(None);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn no_command_is_dropped_or_reordered_when_the_queue_is_full() {
        let (to, from) = sync_channel(2);
        let mut outbox = Outbox::new();
        for slot in 0..5 {
            outbox.push(ToEngine::Unfeed(slot));
        }
        outbox.flush(&to);
        let mut got = Vec::new();
        while let Ok(ToEngine::Unfeed(slot)) = from.try_recv() {
            got.push(slot);
        }
        assert_eq!(got, [0, 1]);
        assert_eq!(outbox.pending.len(), 3);
        // Later passes send the rest, in order, as room is made.
        outbox.flush(&to);
        while let Ok(ToEngine::Unfeed(slot)) = from.try_recv() {
            got.push(slot);
        }
        outbox.flush(&to);
        while let Ok(ToEngine::Unfeed(slot)) = from.try_recv() {
            got.push(slot);
        }
        assert_eq!(got, [0, 1, 2, 3, 4]);
        assert_eq!(outbox.pending.len(), 0);
    }

    #[test]
    fn the_queues_hold_everything_one_pass_can_send_and_hand_back() {
        for receives in [0, 1, 16, 256] {
            let (commands, back) = queue_sizes(receives);
            // A takeover: a clock, the sends, and a feed for every receive.
            assert!(commands >= receives + 2);
            // Between two drains: two queues' worth of commands each handing
            // one item back, every feed that was on the card, the old clock.
            assert!(back > 2 * commands + receives);
        }
    }

    #[test]
    fn a_packet_cut_before_the_history_holds_it_is_counted_as_without_audio() {
        let model = model(0.0);
        let mut bench = Bench::new(Clock::Fixed(model), 0, 1);
        bench.settle(None);
        bench.run(20, None);
        // Well ahead of what has been read from the card.
        let frame = MEDIA.frame(model.ptp_ns(bench.now)) + 4_800;
        let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * 2];
        let silent = bench.shared.sends[0].silent.load(Ordering::Relaxed);
        let mut cut = bench.engine.cut(0, 2, &bench.shared.sends[0]);
        cut.fill(frame, &model, &MEDIA, &mut samples);
        assert!(samples.iter().all(|&s| s == 0.0));
        assert_eq!(
            bench.shared.sends[0].silent.load(Ordering::Relaxed),
            silent + 1
        );
    }

    fn stream(version: u64) -> StreamInfo {
        StreamInfo {
            name: "A".into(),
            origin: Ipv4Addr::new(192, 0, 2, 1),
            session_id: 1,
            session_version: version,
            destination: Ipv4Addr::new(239, 69, 0, 1),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: paradiso::proto::pcm::Encoding::L24,
            sample_rate: 48_000,
            channels: 2,
            frames_per_packet: 48,
            ref_clock: paradiso::proto::sdp::RefClock::Local,
            media_clock_offset: Some(0),
            source: None,
        }
    }

    #[test]
    fn a_refused_stream_is_asked_again_when_what_refused_it_changes() {
        let refused = Refusal {
            stream: stream(1),
            card: CardClock::Ptp,
            noisy: true,
        };
        let ask =
            |s: &StreamInfo, card, noisy, now| ask_again(Some(&refused), s, card, noisy, 0, now);
        assert!(!ask(&stream(1), CardClock::Ptp, true, 10));
        // A new description, another clock, or the lock's quality changing side.
        assert!(ask(&stream(2), CardClock::Ptp, true, 10));
        assert!(ask(&stream(1), CardClock::Waiting, true, 10));
        assert!(ask(&stream(1), CardClock::Ptp, false, 10));
        // Never refused: asked, unless held off.
        assert!(ask_again(None, &stream(1), CardClock::Ptp, false, 0, 10));
        assert!(!ask_again(None, &stream(1), CardClock::Ptp, false, 20, 10));
        assert!(ask_again(None, &stream(1), CardClock::Ptp, false, 20, 20));
    }

    #[test]
    fn a_held_clock_keeps_the_line_and_the_feeds() {
        struct Source(ClockModel);
        impl ClockSource for Source {
            fn clock(&self) -> Option<ClockModel> {
                Some(self.0)
            }
            fn try_clock(&self) -> Option<Option<ClockModel>> {
                Some(Some(self.0))
            }
        }
        let model = model(15e-6);
        let mut bench = Bench::new(Clock::Source(Arc::new(Source(model))), 1, 0);
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, MEDIA);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(0, reader, MEDIA),
        });
        bench.settle(Some((&mut sender, &model)));
        bench.command(ToEngine::Clock(Clock::Held));
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Clock(_))));
        assert!(bench.returned.try_recv().is_err());
        bench.engine.card.take_writes();
        bench.run(100, Some((&mut sender, &model)));
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);
        let writes = bench.engine.card.take_writes();
        assert!(writes.iter().any(|(_, s)| s.iter().any(|&v| v != 0.0)));
    }
}
