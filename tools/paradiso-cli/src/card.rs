// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A sound card that exists only in PipeWire, clocked by the network.
//!
//! One kind programs play to, and its audio is sent; the other programs
//! record from, and they hear a stream being received ([`Tap`]).
//!
//! Programs play to the first like any other output. It has no clock of its own:
//! the sender starts each of the sound server's cycles when a packet is
//! due by the network's clock, so programs run at the network's rate and
//! their samples go into packets untouched, with nothing resampled.
//!
//! A cycle hands over a few packets' worth of audio: one packet's worth
//! would leave a program no time to be late in. [`Feed`] is the sender's
//! side of that hand-over.
//!
//! The card runs at the stream's rate. PipeWire's graph decides the rate
//! it processes at: the card asks for the stream's (`node.rate`), and the
//! graph takes it only if the rate is among the server's allowed rates
//! (`default.clock.allowed-rates`, `[ 48000 ]` unless configured) and
//! nothing else holds the graph at another. When the graph runs at
//! another rate, PipeWire converts between it and the card; the card says
//! so ([`GraphRate`]) and the command reports it.

use paradiso::ring::RingReader;

/// Takes the card's audio one packet at a time.
///
/// The card writes one cycle of audio for every cycle the sender starts,
/// and a cycle is a whole number of packets long. The feed stays one
/// cycle behind the card, so a cycle has until the next one starts to
/// finish: a program that wakes late within that time costs nothing.
///
/// If a cycle is later still, its packets go out as silence. Afterwards
/// the audio that came too late is passed over, so the feed never falls
/// further behind the card than it began.
pub struct Feed {
    reader: RingReader,
    packet: u32,
    cycle: u32,
    next: Option<u32>,
    /// Packets of silence still to send before reading again.
    wait: u32,
    started: bool,
    missed: u64,
    skipped: u64,
}

impl Feed {
    /// A feed of packets of `packet_frames` from a card whose cycle is
    /// `cycle_frames`, a multiple of that.
    // Only a card makes one, and not every build has a card.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn new(reader: RingReader, packet_frames: u32, cycle_frames: u32) -> Self {
        Feed {
            reader,
            packet: packet_frames,
            cycle: cycle_frames.max(packet_frames),
            next: None,
            wait: 0,
            started: false,
            missed: 0,
            skipped: 0,
        }
    }

    /// Fills `out` (one packet, interleaved) with the card's next audio,
    /// or silence when it is not there in time.
    pub fn take(&mut self, out: &mut [f32]) -> bool {
        let Some(head) = self.reader.head() else {
            out.fill(0.0);
            return false;
        };
        // A cycle's first packet goes out one cycle after the cycle was
        // started: the rest of the cycle that is under way is waited out.
        let spare = self.cycle / self.packet - 1;
        let next = match self.next {
            Some(next) => next,
            None => {
                // Start with the newest cycle there is.
                self.wait = spare;
                *self.next.insert(head.wrapping_sub(self.cycle))
            }
        };
        if self.wait > 0 {
            self.wait -= 1;
            self.missed += self.started as u64;
            out.fill(0.0);
            return false;
        }
        self.started = true;
        let waiting = head.wrapping_sub(next) as i32;
        if waiting < self.packet as i32 {
            // The cycle is late. Wait it out again, to be a whole cycle
            // behind once more.
            self.missed += 1;
            self.wait = spare;
            out.fill(0.0);
            return false;
        }
        // More than this is waiting only if the feed has fallen behind.
        let most = (2 * self.cycle - self.packet) as i32;
        let passed_over = (waiting - most).max(0).unsigned_abs().div_ceil(self.packet);
        self.skipped += passed_over as u64;
        let at = next.wrapping_add(passed_over * self.packet);
        self.reader.read(at, out);
        self.next = Some(at.wrapping_add(self.packet));
        true
    }

    /// Packets sent as silence because the card's audio was not ready.
    pub fn missed(&self) -> u64 {
        self.missed
    }

    /// Packets of audio passed over because they came too late to send.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }
}

/// Hands programs recording from a card the audio the receiver has
/// written for them, as many frames as PipeWire asks for each cycle.
///
/// The receiver writes one cycle of audio and then starts the card's
/// cycle. While PipeWire's graph runs at the card's rate it asks for
/// exactly that cycle. At another rate its converter asks for what it
/// needs, a little more or less than a cycle, and is handed exactly that,
/// from where the last cycle ended: each frame once, in order. Handing it
/// more than it asks leaves the rest in PipeWire's buffer, and PipeWire
/// then skips the card's next callback and plays that cycle short. When a
/// whole cycle would be left waiting the tap catches up to the newest
/// frames (counted as dropped); when the converter asks for more than is
/// there, the rest is silence (counted as padded).
#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
pub struct Tap {
    reader: RingReader,
    channels: usize,
    cycle: u32,
    /// The next frame to hand on, once the first cycle has been.
    next: Option<u32>,
    /// The receiver's head at the last cycle.
    last: Option<u32>,
    empty: u64,
    dropped: u64,
    padded: u64,
}

impl Tap {
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn new(reader: RingReader, channels: usize, cycle: u32) -> Self {
        Tap {
            reader,
            channels,
            cycle,
            next: None,
            last: None,
            empty: 0,
            dropped: 0,
            padded: 0,
        }
    }

    /// Fills `out` (interleaved; as many frames as PipeWire asked for)
    /// from where the last cycle ended, silence after the newest frame
    /// written. False when nothing was handed on.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn take(&mut self, out: &mut [f32]) -> bool {
        let Some(head) = self.reader.head() else {
            // Waiting for the receiver to begin is not a fault.
            out.fill(0.0);
            return false;
        };
        if self.last == Some(head) {
            self.empty += 1;
        }
        self.last = Some(head);
        let frames = (out.len() / self.channels) as u32;
        // From the start of the newest cycle, the first time.
        let next = *self.next.get_or_insert(head.wrapping_sub(self.cycle));
        let waiting = head.wrapping_sub(next) as i32;
        let next = if !(0..=4 * (self.cycle + frames) as i32).contains(&waiting) {
            // Not a frame after the last: the receiver started again.
            head.wrapping_sub(frames.min(self.cycle))
        } else if waiting - frames as i32 >= self.cycle as i32 {
            // A whole cycle would be left waiting: catch up.
            let to = head.wrapping_sub(frames);
            self.dropped += to.wrapping_sub(next) as u64;
            to
        } else {
            next
        };
        let available = (head.wrapping_sub(next) as usize).min(frames as usize);
        let (audio, rest) = out.split_at_mut(available * self.channels);
        self.reader.read(next, audio);
        rest.fill(0.0);
        self.padded += (frames as usize - available) as u64;
        self.next = Some(next.wrapping_add(available as u32));
        available > 0
    }

    /// Cycles that ran with nothing new written for them.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn empty(&self) -> u64 {
        self.empty
    }

    /// Frames written that were never handed on: the converter asked for
    /// less than was written, until a whole cycle waited.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Frames handed on as silence because the converter asked for more
    /// than had been written.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn padded(&self) -> u64 {
        self.padded
    }
}

/// How the card meets PipeWire's graph: at the card's own rate, or at
/// another, with PipeWire converting between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Only a running card is known to meet a graph, and not every build has one.
#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
pub enum GraphRate {
    /// The graph's rate is not known yet (the card is not running).
    Unknown,
    /// The graph runs at the card's rate: nothing is converted between
    /// the card and the stream.
    Native,
    /// The graph runs at `graph` Hz: PipeWire converts between it and the
    /// card, and the card's cycle is forced to `quantum` of the graph's
    /// frames, so that a cycle still lasts the card's cycle.
    Converted { graph: u32, quantum: u32 },
}

/// Which way a card's audio goes, for what is said of a graph at another
/// rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// Programs play to it, and it is sent (`send --card`), in packets of
    /// `packet` frames.
    Send { packet: u32 },
    /// Programs record a received stream from it (`receive --card`).
    Record,
}

impl GraphRate {
    /// The plan for a card at `card_rate` whose cycle is `cycle_frames`
    /// of its own frames, in a graph at `graph_rate` (0: not known). The
    /// cycle forced in the graph's frames is the nearest to the card's
    /// cycle, at least one.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn plan(card_rate: u32, cycle_frames: u32, graph_rate: u32) -> GraphRate {
        match graph_rate {
            0 => GraphRate::Unknown,
            graph if graph == card_rate => GraphRate::Native,
            graph => {
                let card = card_rate.max(1) as u64;
                GraphRate::Converted {
                    graph,
                    quantum: ((cycle_frames as u64 * graph as u64 + card / 2) / card).max(1) as u32,
                }
            }
        }
    }

    /// Whether a cycle of `quantum` graph frames lasts exactly the card's
    /// cycle: true unless converted at a ratio the cycle does not divide
    /// (44.1 kHz against 48 kHz, say); see [`GraphRate::drift`].
    #[cfg(test)]
    pub fn exact(self, card_rate: u32, cycle_frames: u32) -> bool {
        self.drift(card_rate, cycle_frames) == 0.0
    }

    /// The card's frames a second that PipeWire's converter moves beyond
    /// the `cycle_frames` the card hands over or takes each cycle: each
    /// cycle of `quantum` graph frames is `quantum × card / graph` of the
    /// card's frames, against `cycle_frames`. Positive: more than a cycle
    /// (programs playing to the card make more than is sent; programs
    /// recording ask for more than the stream gives); negative: less.
    /// Computed from the plan, not measured. Zero unless converted.
    pub fn drift(self, card_rate: u32, cycle_frames: u32) -> f64 {
        match self {
            GraphRate::Converted { graph, quantum } => {
                let excess = quantum as f64 * card_rate as f64 - cycle_frames as f64 * graph as f64;
                excess / quantum.max(1) as f64
            }
            _ => 0.0,
        }
    }

    /// What the command says of it, once known: for a card at `card_rate`
    /// whose cycle is `cycle_frames`, going `way`.
    pub fn words(self, card_rate: u32, cycle_frames: u32, way: Way) -> Option<String> {
        match self {
            GraphRate::Unknown => None,
            GraphRate::Native => Some(format!(
                "PipeWire's graph runs at the card's {card_rate} Hz: nothing is resampled \
                 between the card and the stream."
            )),
            GraphRate::Converted { graph, .. } => {
                let mut words = format!(
                    "PipeWire's graph runs at {graph} Hz, not the card's {card_rate} Hz: \
                     PipeWire resamples between them. To run the card at its own rate, add \
                     {card_rate} to default.clock.allowed-rates with nothing else playing, or \
                     force it (pw-metadata -n settings 0 clock.force-rate {card_rate})."
                );
                let drift = self.drift(card_rate, cycle_frames);
                if drift != 0.0 {
                    words.push_str(&match way {
                        Way::Send { packet } => format!(
                            " The card's cycle is not a whole number of the graph's frames: \
                             about {:.2} packets a second are {} (computed; the status line \
                             counts them).",
                            drift.abs() / packet.max(1) as f64,
                            if drift > 0.0 {
                                "passed over"
                            } else {
                                "sent silent"
                            }
                        ),
                        Way::Record if drift < 0.0 => format!(
                            " The card's cycle is not a whole number of the graph's frames: \
                             PipeWire's converter takes about {:.1} frames a second fewer than \
                             the stream gives, so a cycle of the stream is dropped about every \
                             {:.1} s (computed; counted on the status line).",
                            -drift,
                            cycle_frames as f64 / -drift
                        ),
                        Way::Record => format!(
                            " The card's cycle is not a whole number of the graph's frames: \
                             PipeWire's converter takes about {drift:.1} frames a second more \
                             than the stream gives, handed on as silence (computed; counted on \
                             the status line)."
                        ),
                    });
                }
                Some(words)
            }
        }
    }

    /// The word for the status line.
    pub fn short(self) -> &'static str {
        match self {
            GraphRate::Unknown => "graph rate not known yet",
            GraphRate::Native => "native rate",
            GraphRate::Converted { .. } => "resampled by PipeWire",
        }
    }

    /// The cycle to force (`node.force-quantum`, in the graph's frames)
    /// for a card whose cycle is `cycle_frames`: the card's cycle while the
    /// graph runs at its rate, the plan's otherwise; none while the
    /// graph's rate is not known.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn quantum(self, cycle_frames: u32) -> Option<u32> {
        match self {
            GraphRate::Unknown => None,
            GraphRate::Native => Some(cycle_frames),
            GraphRate::Converted { quantum, .. } => Some(quantum),
        }
    }
}

/// The cycle a card has forced on the graph, kept in step with the
/// graph's rate however often it changes: native, converted, native
/// again, or a first reading taken before the graph settled.
#[derive(Debug)]
#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
pub struct ForcedCycle {
    card_rate: u32,
    cycle_frames: u32,
    /// What was set last (the card's cycle, at start).
    set: u32,
}

#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
impl ForcedCycle {
    /// A card at `card_rate` whose cycle is `cycle_frames`, started with
    /// that cycle forced.
    pub fn new(card_rate: u32, cycle_frames: u32) -> Self {
        ForcedCycle {
            card_rate,
            cycle_frames,
            set: cycle_frames,
        }
    }

    /// For the graph's rate as last read (0: not known): the cycle to
    /// force now, when it differs from the one set last; none otherwise.
    pub fn next(&mut self, graph_rate: u32) -> Option<u32> {
        let plan = GraphRate::plan(self.card_rate, self.cycle_frames, graph_rate);
        let quantum = plan.quantum(self.cycle_frames)?;
        (quantum != self.set).then(|| {
            self.set = quantum;
            quantum
        })
    }
}

/// The card's cycle for a stream at `rate` in packets of `packet_frames`:
/// the whole number of packets nearest `cycle_ms` (at least one), and its
/// frames.
pub fn cycle_for(rate: u32, packet_frames: u32, cycle_ms: u32) -> (u32, u32) {
    let wanted = cycle_ms as f64 * rate as f64 / 1000.0;
    let packets = ((wanted / packet_frames.max(1) as f64).round() as u32).max(1);
    (packets, packets * packet_frames)
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub use self::pw::{start, start_source, Card};

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
const NO_CARD: &str = "this build has no PipeWire sound card. On Linux, build with \
                       `--features pipewire`";

/// The card where there is no PipeWire: it cannot be started.
#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
pub struct Card {
    pub feed: Feed,
    pub description: String,
}

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
impl Card {
    pub fn start_cycle(&self) -> bool {
        false
    }

    pub fn graph(&self) -> GraphRate {
        GraphRate::Unknown
    }
}

/// The recording card where there is no PipeWire: it cannot be started.
#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
pub struct Source {
    pub description: String,
}

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
impl Source {
    pub fn put(&mut self, _samples: &[f32]) {}

    pub fn start_cycle(&self) -> bool {
        false
    }

    pub fn empty(&self) -> u64 {
        0
    }

    pub fn dropped_padded(&self) -> (u64, u64) {
        (0, 0)
    }

    pub fn graph(&self) -> GraphRate {
        GraphRate::Unknown
    }
}

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
pub fn start(
    _name: &str,
    _channels: usize,
    _rate: u32,
    _packet: u32,
    _cycle: u32,
) -> Result<Card, String> {
    Err(NO_CARD.into())
}

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
pub fn start_source(
    _name: &str,
    _channels: usize,
    _rate: u32,
    _cycle: u32,
) -> Result<Source, String> {
    Err(NO_CARD.into())
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod pw {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use paradiso::ring::{ring, RingWriter};
    use pipewire as pw;
    use pipewire::properties::properties;
    use pipewire::spa;

    use super::{Feed, ForcedCycle, GraphRate, Tap};

    /// Above any real sound card's, so this node is the one that starts
    /// the cycles of every graph it is part of.
    const PRIORITY: &str = "30000";

    /// The node in the sound server, on its own thread. It goes away when
    /// this is dropped.
    struct Node {
        stream: *mut pw::sys::pw_stream,
        streaming: Arc<AtomicBool>,
        /// The graph's rate as the node last saw it (0 until it runs).
        graph_rate: Arc<AtomicU32>,
        rate: u32,
        cycle: u32,
        stop: Option<pw::channel::Sender<()>>,
        thread: Option<JoinHandle<()>>,
    }

    impl Node {
        /// Starts one cycle of the sound server. False until the server
        /// has made this node the one that drives.
        fn start_cycle(&self) -> bool {
            // A cycle started while the stream is still being set up
            // crashes PipeWire's converter (seen with 1.6.12), so wait
            // until the stream says it is running.
            if !self.streaming.load(Ordering::SeqCst) {
                return false;
            }
            // SAFETY: the stream lives on the node's thread, which ends
            // only when this value is dropped. PipeWire allows a stream
            // that drives to be triggered from another thread.
            unsafe {
                pw::sys::pw_stream_is_driving(self.stream)
                    && pw::sys::pw_stream_trigger_process(self.stream) >= 0
            }
        }

        /// How the card meets the graph, as far as is known.
        fn graph(&self) -> GraphRate {
            GraphRate::plan(
                self.rate,
                self.cycle,
                self.graph_rate.load(Ordering::Relaxed),
            )
        }
    }

    impl Drop for Node {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A running card that programs play to.
    pub struct Card {
        pub feed: Feed,
        pub description: String,
        handed: Arc<Handed>,
        node: Node,
    }

    impl Card {
        /// Starts one cycle: every program playing to the card produces
        /// its next block.
        pub fn start_cycle(&self) -> bool {
            self.node.start_cycle()
        }

        /// How the card meets PipeWire's graph, as far as is known.
        pub fn graph(&self) -> GraphRate {
            self.node.graph()
        }

        /// The card's callbacks so far, and the frames PipeWire handed
        /// over in them.
        #[cfg_attr(not(test), allow(dead_code))]
        pub fn handed(&self) -> (u64, u64) {
            (
                self.handed.callbacks.load(Ordering::Relaxed),
                self.handed.frames.load(Ordering::Relaxed),
            )
        }
    }

    /// A running card that programs record from.
    pub struct Source {
        pub description: String,
        writer: RingWriter,
        channels: usize,
        position: u32,
        counts: Arc<TapCounts>,
        node: Node,
    }

    impl Source {
        /// Frames of the stream never handed on, and frames handed on as
        /// silence (see [`Tap`]).
        pub fn dropped_padded(&self) -> (u64, u64) {
            (
                self.counts.dropped.load(Ordering::Relaxed),
                self.counts.padded.load(Ordering::Relaxed),
            )
        }

        /// Writes the audio of the next cycle (interleaved).
        pub fn put(&mut self, samples: &[f32]) {
            self.writer.put(self.position, samples);
            let frames = (samples.len() / self.channels) as u32;
            self.position = self.position.wrapping_add(frames);
        }

        /// Starts one cycle: every program recording from the card is
        /// handed what was last written.
        pub fn start_cycle(&self) -> bool {
            self.node.start_cycle()
        }

        /// Cycles that ran with nothing new written for them.
        pub fn empty(&self) -> u64 {
            self.counts.empty.load(Ordering::Relaxed)
        }

        /// How the card meets PipeWire's graph, as far as is known.
        pub fn graph(&self) -> GraphRate {
            self.node.graph()
        }
    }

    /// Which way the audio goes, and the card's end of it.
    enum Side {
        Play {
            writer: RingWriter,
            position: u32,
            handed: Arc<Handed>,
        },
        Record {
            tap: Tap,
            counts: Arc<TapCounts>,
        },
    }

    /// A playing card's callbacks, and the frames PipeWire handed over in
    /// them: a cycle each while the graph runs at the card's rate, the
    /// converter's output at another.
    #[derive(Default)]
    pub struct Handed {
        callbacks: AtomicU64,
        frames: AtomicU64,
    }

    /// A recording card's [`Tap`] counts, as its callback last left them.
    #[derive(Default)]
    struct TapCounts {
        empty: AtomicU64,
        dropped: AtomicU64,
        padded: AtomicU64,
    }

    /// Makes a card called `name` that programs can play to, with
    /// `channels` channels at `rate`. It hands over `cycle` frames each
    /// cycle, to go out in packets of `packet` frames.
    pub fn start(
        name: &str,
        channels: usize,
        rate: u32,
        packet: u32,
        cycle: u32,
    ) -> Result<Card, String> {
        // A second of audio: far more than the two cycles ever waiting.
        let (writer, reader) = ring(channels, rate as usize);
        let handed = Arc::new(Handed::default());
        let side = Side::Play {
            writer,
            position: 0,
            handed: handed.clone(),
        };
        Ok(Card {
            node: launch(name, channels, rate, cycle, side)?,
            handed,
            feed: Feed::new(reader, packet, cycle),
            description: format!(
                "\"{name}\", a PipeWire output at {rate} Hz, {channels} channels, \
                 {} ms a cycle",
                cycle as f64 * 1e3 / rate as f64
            ),
        })
    }

    /// Makes a card called `name` that programs can record from, with
    /// `channels` channels at `rate`, handing them `cycle` frames each
    /// cycle.
    pub fn start_source(
        name: &str,
        channels: usize,
        rate: u32,
        cycle: u32,
    ) -> Result<Source, String> {
        let (writer, reader) = ring(channels, rate as usize);
        let counts = Arc::new(TapCounts::default());
        let side = Side::Record {
            tap: Tap::new(reader, channels, cycle),
            counts: counts.clone(),
        };
        Ok(Source {
            node: launch(name, channels, rate, cycle, side)?,
            description: format!(
                "\"{name}\", a PipeWire input at {rate} Hz, {channels} channels, \
                 {} ms a cycle",
                cycle as f64 * 1e3 / rate as f64
            ),
            writer,
            channels,
            position: 0,
            counts,
        })
    }

    /// Starts the node's thread and waits until the node exists.
    fn launch(
        name: &str,
        channels: usize,
        rate: u32,
        cycle: u32,
        side: Side,
    ) -> Result<Node, String> {
        let (ready, started) = mpsc::channel();
        let (stop, stopped) = pw::channel::channel::<()>();
        let streaming = Arc::new(AtomicBool::new(false));
        let is_streaming = streaming.clone();
        let graph_rate = Arc::new(AtomicU32::new(0));
        let seen_rate = graph_rate.clone();
        let node_name = name.to_owned();
        let thread = std::thread::Builder::new()
            .name("paradiso-card".into())
            .spawn(move || {
                if let Err(error) = run(
                    &node_name,
                    channels,
                    rate,
                    cycle,
                    side,
                    is_streaming,
                    seen_rate,
                    &ready,
                    stopped,
                ) {
                    let _ = ready.send(Err(error.to_string()));
                }
            })
            .map_err(|error| error.to_string())?;
        let stream = started
            .recv()
            .map_err(|_| "the card's thread stopped".to_owned())??;
        Ok(Node {
            stream: stream as *mut pw::sys::pw_stream,
            streaming,
            graph_rate,
            rate,
            cycle,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        name: &str,
        channels: usize,
        rate: u32,
        cycle: u32,
        mut side: Side,
        streaming: Arc<AtomicBool>,
        graph_rate: Arc<AtomicU32>,
        ready: &mpsc::Sender<Result<usize, String>>,
        stopped: pw::channel::Receiver<()>,
    ) -> Result<(), pw::Error> {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_rc(None)?;

        let (class, direction) = match side {
            Side::Play { .. } => ("Audio/Sink", spa::utils::Direction::Input),
            Side::Record { .. } => ("Audio/Source", spa::utils::Direction::Output),
        };
        let props = properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CLASS => class,
            *pw::keys::NODE_NAME => name,
            *pw::keys::NODE_DESCRIPTION => name,
            *pw::keys::NODE_DRIVER => "true",
            *pw::keys::PRIORITY_DRIVER => PRIORITY,
            *pw::keys::NODE_LATENCY => format!("{cycle}/{rate}"),
            // Asked, not forced: the graph takes the card's rate only if
            // the server allows it (see the module's notes).
            "node.rate" => format!("1/{rate}"),
            // In the graph's frames: right while the graph runs at the
            // card's rate, and set again below if it runs at another.
            "node.force-quantum" => cycle.to_string(),
            *pw::keys::NODE_ALWAYS_PROCESS => "true",
        };
        let stream = pw::stream::StreamBox::new(&core, "paradiso", props)?;

        // Runs on PipeWire's real-time thread: no locks, no memory asked for.
        let mut scratch: Vec<f32> = vec![0.0; 8192 * channels];
        let stride = 4 * channels;
        let seen_rate = graph_rate.clone();
        let _listener = stream
            .add_local_listener_with_user_data(())
            .state_changed(move |_, _, _, state| {
                let running = matches!(state, pw::stream::StreamState::Streaming);
                streaming.store(running, Ordering::SeqCst);
            })
            .process(move |stream, _| {
                // The graph's rate this cycle: a read of the stream's own
                // copy of the graph's position, real-time safe.
                let mut time = std::mem::MaybeUninit::<pw::sys::pw_time>::zeroed();
                // SAFETY: the stream is the one this callback runs for, and
                // the size given is the struct's own.
                let read = unsafe {
                    pw::sys::pw_stream_get_time_n(
                        stream.as_raw_ptr(),
                        time.as_mut_ptr(),
                        std::mem::size_of::<pw::sys::pw_time>(),
                    )
                };
                if read >= 0 {
                    // SAFETY: zeroed, then filled by PipeWire.
                    let rate = unsafe { time.assume_init_ref() }.rate;
                    if rate.num == 1 && rate.denom > 0 {
                        seen_rate.store(rate.denom, Ordering::Relaxed);
                    }
                }
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                // What the converter (or the graph) asks for this cycle,
                // in the card's frames; 0: nothing said.
                let requested = buffer.requested();
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                match &mut side {
                    Side::Play {
                        writer,
                        position,
                        handed,
                    } => {
                        let (offset, size) =
                            (data.chunk().offset() as usize, data.chunk().size() as usize);
                        let Some(bytes) = data.data().and_then(|d| d.get(offset..offset + size))
                        else {
                            return;
                        };
                        let whole = bytes.as_chunks::<4>().0.iter().zip(scratch.iter_mut());
                        let mut samples = 0;
                        for (bytes, sample) in whole {
                            *sample = f32::from_le_bytes(*bytes);
                            samples += 1;
                        }
                        let frames = samples / channels;
                        writer.put(*position, &scratch[..frames * channels]);
                        *position = position.wrapping_add(frames as u32);
                        handed.callbacks.fetch_add(1, Ordering::Relaxed);
                        handed.frames.fetch_add(frames as u64, Ordering::Relaxed);
                    }
                    Side::Record { tap, counts } => {
                        // Exactly what PipeWire asks for (its converter's
                        // need, at another rate than the graph's), else a
                        // cycle: see `Tap`.
                        let want = match requested {
                            0 => cycle as usize,
                            asked => asked as usize,
                        };
                        let frames = match data.data() {
                            Some(bytes) => {
                                let frames = (bytes.len() / stride)
                                    .min(want)
                                    .min(scratch.len() / channels);
                                let block = &mut scratch[..frames * channels];
                                tap.take(block);
                                counts.empty.store(tap.empty(), Ordering::Relaxed);
                                counts.dropped.store(tap.dropped(), Ordering::Relaxed);
                                counts.padded.store(tap.padded(), Ordering::Relaxed);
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
                }
            })
            .register()?;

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
        let bytes = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(object),
        )
        .map_err(|_| pw::Error::CreationFailed)?
        .0
        .into_inner();
        let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];

        stream.connect(
            direction,
            None,
            pw::stream::StreamFlags::DRIVER
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )?;

        let _ = ready.send(Ok(stream.as_raw_ptr() as usize));

        // The cycle forced must be counted in the graph's frames, so that
        // a cycle lasts as long as the packets it carries: the card's own
        // cycle while the graph runs at its rate, another while it runs at
        // another. The graph may change rate while the card runs (forced
        // by hand, or read before it settled), so this is looked at every
        // 20 ms, on this (not real-time) thread, and set again whenever it
        // differs from what was set.
        let raw = stream.as_raw_ptr();
        let forced = RefCell::new(ForcedCycle::new(rate, cycle));
        let timer = mainloop.loop_().add_timer(move |_| {
            let Some(quantum) = forced.borrow_mut().next(graph_rate.load(Ordering::Relaxed)) else {
                return;
            };
            let props = properties! { "node.force-quantum" => quantum.to_string() };
            // SAFETY: the stream outlives the timer (dropped first, at the
            // end of this function), and this runs on the loop's own
            // thread, where the stream is used.
            unsafe {
                pw::sys::pw_stream_update_properties(raw, props.dict().as_raw_ptr());
            }
        });
        let tick = Duration::from_millis(20);
        let _ = timer.update_timer(Some(tick), Some(tick));

        let _stop = stopped.attach(mainloop.loop_(), {
            let mainloop = mainloop.clone();
            move |()| mainloop.quit()
        });
        mainloop.run();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paradiso::ring::{ring, RingWriter};

    const BLOCK: u32 = 4;

    /// Writes the card's `index`th block: frames numbered from index * 4.
    fn write(writer: &mut RingWriter, index: u32) {
        let first = index * BLOCK;
        let samples: Vec<f32> = (first..first + BLOCK).map(|f| f as f32).collect();
        writer.put(first, &samples);
    }

    fn take(feed: &mut Feed) -> (bool, Vec<f32>) {
        let mut out = vec![9.0; BLOCK as usize];
        let fresh = feed.take(&mut out);
        (fresh, out)
    }

    #[test]
    fn each_block_comes_out_once_in_order_and_unchanged() {
        let (mut writer, reader) = ring(1, 64);
        let mut feed = Feed::new(reader, BLOCK, BLOCK);
        for index in 0..5 {
            write(&mut writer, index);
            let first = (index * BLOCK) as f32;
            assert_eq!(
                take(&mut feed),
                (true, vec![first, first + 1.0, first + 2.0, first + 3.0])
            );
        }
        assert_eq!((feed.missed(), feed.skipped()), (0, 0));
    }

    #[test]
    fn before_the_card_has_written_anything_there_is_silence() {
        let (_writer, reader) = ring(1, 64);
        let mut feed = Feed::new(reader, BLOCK, BLOCK);
        assert_eq!(take(&mut feed), (false, vec![0.0; 4]));
        // Waiting for the card to start is not a fault.
        assert_eq!(feed.missed(), 0);
    }

    #[test]
    fn a_late_block_costs_one_silent_packet_and_is_then_passed_over() {
        let (mut writer, reader) = ring(1, 64);
        let mut feed = Feed::new(reader, BLOCK, BLOCK);
        write(&mut writer, 0);
        assert!(take(&mut feed).0);

        // Block 1 is late: nothing new when the packet is due.
        assert_eq!(take(&mut feed), (false, vec![0.0; 4]));
        assert_eq!(feed.missed(), 1);

        // It arrives, and so does block 2. The newest goes out.
        write(&mut writer, 1);
        write(&mut writer, 2);
        assert_eq!(take(&mut feed), (true, vec![8.0, 9.0, 10.0, 11.0]));
        assert_eq!(feed.skipped(), 1);

        // And the feed is back in step.
        write(&mut writer, 3);
        assert_eq!(take(&mut feed), (true, vec![12.0, 13.0, 14.0, 15.0]));
        assert_eq!((feed.missed(), feed.skipped()), (1, 1));
    }

    #[test]
    fn a_feed_that_starts_late_begins_with_the_newest_block() {
        let (mut writer, reader) = ring(1, 64);
        for index in 0..3 {
            write(&mut writer, index);
        }
        let mut feed = Feed::new(reader, BLOCK, BLOCK);
        assert_eq!(take(&mut feed), (true, vec![8.0, 9.0, 10.0, 11.0]));
        assert_eq!((feed.missed(), feed.skipped()), (0, 0));
    }

    /// A card whose cycle is three packets long, with a sender that takes
    /// a packet every tick and starts a cycle every third. `done` says how
    /// many ticks after its start each cycle's audio is there.
    fn run_cycles(ticks: u32, done: impl Fn(u32) -> u32) -> (Vec<f32>, Feed) {
        const CYCLE: u32 = 3 * BLOCK;
        let (mut writer, reader) = ring(1, 256);
        let mut feed = Feed::new(reader, BLOCK, CYCLE);
        let mut sent = Vec::new();
        for tick in 0..ticks {
            // Cycles finish between packets, before the next is taken.
            for cycle in 0..=tick / 3 {
                if cycle * 3 + done(cycle) == tick {
                    let first = cycle * CYCLE;
                    let samples: Vec<f32> =
                        (first..first + CYCLE).map(|f| 1.0 + f as f32).collect();
                    writer.put(first, &samples);
                }
            }
            sent.extend(take(&mut feed).1);
        }
        (sent, feed)
    }

    /// What was sent once the first sound came out.
    fn heard(sent: &[f32]) -> &[f32] {
        let start = sent.iter().position(|&s| s != 0.0).unwrap_or(sent.len());
        &sent[start..]
    }

    #[test]
    fn a_long_cycle_goes_out_a_packet_at_a_time_in_order() {
        let (sent, feed) = run_cycles(60, |_| 1);
        let heard = heard(&sent);
        assert!(heard.len() >= 50 * BLOCK as usize);
        assert_eq!(heard[0], 1.0);
        assert!(heard.windows(2).all(|pair| pair[1] == pair[0] + 1.0));
        assert_eq!((feed.missed(), feed.skipped()), (0, 0));
    }

    #[test]
    fn a_cycle_that_takes_most_of_its_time_costs_nothing() {
        // Every cycle is ready only as the next one starts, and one in
        // four only just before its audio is due.
        let (sent, feed) = run_cycles(90, |cycle| if cycle % 4 == 2 { 3 } else { 2 });
        let heard = heard(&sent);
        assert!(heard.len() >= 75 * BLOCK as usize);
        assert!(heard.windows(2).all(|pair| pair[1] == pair[0] + 1.0));
        assert_eq!((feed.missed(), feed.skipped()), (0, 0));
    }

    #[test]
    fn a_cycle_later_than_its_time_costs_silence_and_the_feed_gets_back_in_step() {
        // Cycle 5 takes three cycles' time; the rest are prompt.
        let (sent, feed) = run_cycles(120, |cycle| if cycle == 5 { 9 } else { 1 });
        assert!(feed.missed() > 0);
        assert!(feed.skipped() > 0);
        // By the end it is in order again, and no further behind the card
        // than a run with nothing late.
        let (clean, _) = run_cycles(120, |_| 1);
        let tail = sent.len() - 30 * BLOCK as usize;
        assert!(sent[tail..].windows(2).all(|pair| pair[1] == pair[0] + 1.0));
        assert_eq!(sent[tail..], clean[tail..]);
    }

    #[test]
    fn a_card_in_a_graph_at_its_rate_is_native_and_at_another_is_converted() {
        assert_eq!(GraphRate::plan(96_000, 480, 0), GraphRate::Unknown);
        assert_eq!(GraphRate::plan(96_000, 480, 96_000), GraphRate::Native);
        // The cycle forced in the graph's frames, lasting as long.
        let converted = GraphRate::plan(96_000, 480, 48_000);
        assert_eq!(
            converted,
            GraphRate::Converted {
                graph: 48_000,
                quantum: 240
            }
        );
        assert!(converted.exact(96_000, 480));
        let converted = GraphRate::plan(192_000, 960, 48_000);
        assert_eq!(
            converted,
            GraphRate::Converted {
                graph: 48_000,
                quantum: 240
            }
        );
        assert!(converted.exact(192_000, 960));
        // 44.1 kHz in a 48 kHz graph: five 48-frame packets are 261.22
        // graph frames; rounded to the nearest, 261.
        let converted = GraphRate::plan(44_100, 240, 48_000);
        assert_eq!(
            converted,
            GraphRate::Converted {
                graph: 48_000,
                quantum: 261
            }
        );
        assert!(!converted.exact(44_100, 240));
        // 261 graph frames are 239.79 of the card's, against 240: short
        // by 0.21 a cycle, 183.9 cycles a second, so 37.9 frames a second
        // (0.79 packets of 48).
        let drift = converted.drift(44_100, 240);
        assert!((drift + 37.93).abs() < 0.01, "{drift}");
        // Rounded up (262) it would have been 2.72 packets a second over.
        let up = GraphRate::Converted {
            graph: 48_000,
            quantum: 262,
        };
        assert!((up.drift(44_100, 240) / 48.0 - 2.72).abs() < 0.01);
        // Four packets: 208.98 graph frames, 209.
        assert_eq!(
            GraphRate::plan(44_100, 192, 48_000),
            GraphRate::Converted {
                graph: 48_000,
                quantum: 209
            }
        );
        assert!(GraphRate::Native.exact(44_100, 192));
        assert_eq!(GraphRate::Native.drift(44_100, 192), 0.0);
        // Never a cycle of nothing.
        assert_eq!(
            GraphRate::plan(192_000, 1, 44_100),
            GraphRate::Converted {
                graph: 44_100,
                quantum: 1
            }
        );
    }

    #[test]
    fn the_forced_cycle_follows_the_graph_whenever_its_rate_changes() {
        // A 96 kHz card with a 5 ms cycle, started with 480 forced.
        let mut forced = ForcedCycle::new(96_000, 480);
        // Rate not known yet: nothing changes.
        assert_eq!(forced.next(0), None);
        // Native: 480 is already set.
        assert_eq!(forced.next(96_000), None);
        // Forced to 48 kHz while running: 240 of the graph's frames, once.
        assert_eq!(forced.next(48_000), Some(240));
        assert_eq!(forced.next(48_000), None);
        // A reading of nothing (a cycle with no position) changes nothing.
        assert_eq!(forced.next(0), None);
        // Native again: back to the card's own cycle.
        assert_eq!(forced.next(96_000), Some(480));
        assert_eq!(forced.next(96_000), None);

        // A first reading taken before the graph settled on the card's
        // rate (48 kHz at link time, then 96 kHz).
        let mut early = ForcedCycle::new(96_000, 480);
        assert_eq!(early.next(48_000), Some(240));
        assert_eq!(early.next(96_000), Some(480));
        // And another rate after that: 44.1 kHz, nearest 220.5 → 221.
        assert_eq!(early.next(44_100), Some(221));
    }

    #[test]
    fn the_card_says_whether_it_runs_natively_and_how_to_make_it() {
        let send = Way::Send { packet: 48 };
        assert_eq!(GraphRate::Unknown.words(96_000, 480, send), None);
        let native = GraphRate::Native.words(96_000, 480, send).unwrap();
        assert!(native.contains("nothing is resampled"), "{native}");
        let converted = GraphRate::plan(96_000, 480, 48_000)
            .words(96_000, 480, Way::Send { packet: 96 })
            .unwrap();
        assert!(converted.contains("runs at 48000 Hz"), "{converted}");
        assert!(converted.contains("PipeWire resamples"), "{converted}");
        assert!(converted.contains("allowed-rates"), "{converted}");
        assert!(!converted.contains("a second"), "{converted}");
        // 44.1 kHz in a 48 kHz graph: the rate of the loss, stated.
        let inexact = GraphRate::plan(44_100, 240, 48_000)
            .words(44_100, 240, send)
            .unwrap();
        assert!(
            inexact.contains("about 0.79 packets a second are sent silent"),
            "{inexact}"
        );
        let recorded = GraphRate::plan(44_100, 240, 48_000)
            .words(44_100, 240, Way::Record)
            .unwrap();
        assert!(
            recorded.contains("counted on the status line"),
            "{recorded}"
        );
        assert!(!recorded.contains("now and then"), "{recorded}");
        // Exact ratios say nothing of it.
        let exact = GraphRate::plan(96_000, 480, 48_000)
            .words(96_000, 480, Way::Record)
            .unwrap();
        assert!(!exact.contains("status line"), "{exact}");
        assert_eq!(GraphRate::Native.short(), "native rate");
        assert_eq!(
            GraphRate::plan(96_000, 480, 48_000).short(),
            "resampled by PipeWire"
        );
    }

    #[test]
    fn a_cycle_is_the_whole_number_of_packets_nearest_the_time_asked() {
        // 48 kHz, 1 ms packets: as before, one packet a millisecond.
        assert_eq!(cycle_for(48_000, 48, 5), (5, 240));
        assert_eq!(cycle_for(96_000, 96, 5), (5, 480));
        assert_eq!(cycle_for(192_000, 24, 5), (40, 960));
        // 44.1 kHz's "1 ms" packet is 48 frames (1.088 ms): 5 ms is 4.6.
        assert_eq!(cycle_for(44_100, 48, 5), (5, 240));
        assert_eq!(cycle_for(44_100, 48, 1), (1, 48));
        // 4 ms packets: never less than one.
        assert_eq!(cycle_for(48_000, 192, 1), (1, 192));
        assert_eq!(cycle_for(48_000, 192, 20), (5, 960));
        // The longest: 20 ms at 192 kHz in 125 µs packets, within the
        // card's 8,192 frames of room a cycle.
        assert_eq!(cycle_for(192_000, 24, 20), (160, 3840));
    }

    /// A card at 96 kHz in the running PipeWire: it starts, and once it
    /// runs it knows the graph's rate (native only if the server allows
    /// 96 kHz). Not on the network: no packet is sent.
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a running PipeWire, and makes a sound card in it for a second"]
    fn a_card_at_96_khz_learns_the_graphs_rate() {
        let (packets, cycle) = cycle_for(96_000, 96, 5);
        let mut card = start("Paradiso rate check", 2, 96_000, 96, cycle).unwrap();
        let (graph, missed, skipped, per_cycle) = run_card(&mut card, 96, packets, cycle, 96_000);
        eprintln!(
            "{graph:?}, over the last second {per_cycle:.3} frames a cycle (of {cycle}), \
             {missed} packets missed and {skipped} passed over (the test's own pacing): {:?}",
            graph.words(96_000, cycle, Way::Send { packet: 96 })
        );
        assert_ne!(graph, GraphRate::Unknown, "the graph's rate never came");
    }

    /// A card at 44.1 kHz, a rate this machine's graph is not allowed:
    /// converted, with the cycle forced to the nearest in the graph's
    /// frames. Not on the network: no packet is sent.
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a running PipeWire, and makes a sound card in it for a few seconds"]
    fn a_card_at_44_1_khz_in_another_graph_loses_what_its_plan_says() {
        let (packets, cycle) = cycle_for(44_100, 48, 5);
        let mut card = start("Paradiso rate check 44.1", 2, 44_100, 48, cycle).unwrap();
        let (graph, missed, skipped, per_cycle) = run_card(&mut card, 48, packets, cycle, 44_100);
        let planned = graph.drift(44_100, cycle) / 48.0;
        // The loss measured apart from the test's pacing: the frames
        // PipeWire hands over a cycle, against the cycle sent.
        let measured = (per_cycle - cycle as f64) * 44_100.0 / cycle as f64 / 48.0;
        eprintln!(
            "{graph:?}: planned {planned:+.2} packets a second; {per_cycle:.3} frames a cycle \
             measured, so {measured:+.2}; over the last second {missed} missed and {skipped} \
             passed over (the test's own pacing): {:?}",
            graph.words(44_100, cycle, Way::Send { packet: 48 })
        );
        assert_ne!(graph, GraphRate::Unknown, "the graph's rate never came");
        assert!(
            (measured - planned).abs() < 0.1,
            "{measured} against {planned}"
        );
    }

    /// A recording card at `rate`, recorded by `pw-record` at the card's
    /// rate while the receiver's side writes a steady 0.5 a cycle at a
    /// time: what the program records holds no silence once it runs,
    /// whether the graph runs at the card's rate or PipeWire converts.
    /// Gives the frames recorded, those in its middle that were silent,
    /// and the tap's dropped and padded counts.
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    fn record_from_card(rate: u32, seconds: u64) -> (GraphRate, usize, usize, (u64, u64)) {
        let packet = if rate.is_multiple_of(48_000) {
            rate / 1000
        } else {
            48
        };
        let (_, cycle) = cycle_for(rate, packet, 5);
        let name = format!("Paradiso record check {rate}");
        let mut source = start_source(&name, 2, rate, cycle).unwrap();
        let file = std::env::temp_dir().join(format!(
            "paradiso-record-check-{}-{rate}.wav",
            std::process::id()
        ));
        let recorder = {
            let (file, name) = (file.clone(), name.clone());
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let mut child = std::process::Command::new("pw-record")
                    .args(["--target", &name, "--rate", &rate.to_string()])
                    .args(["--format", "f32", "--channels", "2"])
                    .arg(&file)
                    .spawn()
                    .expect("pw-record");
                std::thread::sleep(std::time::Duration::from_secs(seconds - 1));
                let _ = child.kill();
                let _ = child.wait();
            })
        };
        let block = vec![0.5f32; cycle as usize * 2];
        let period = std::time::Duration::from_secs_f64(cycle as f64 / rate as f64);
        let began = std::time::Instant::now();
        let mut next = began;
        let mut seen = vec![];
        while began.elapsed() < std::time::Duration::from_secs(seconds) {
            source.put(&block);
            source.start_cycle();
            if seen.last().map(|(_, g)| *g) != Some(source.graph()) {
                seen.push((began.elapsed().as_millis(), source.graph()));
            }
            next += period;
            std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
        }
        recorder.join().unwrap();
        let bytes = std::fs::read(&file).expect("the recording");
        let _ = std::fs::remove_file(&file);
        // The WAV file's data chunk: f32, two channels; the left one.
        let mut at = 12;
        let data = loop {
            let id = &bytes[at..at + 4];
            let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            if id == b"data" {
                // A recorder stopped by a signal leaves the size unwritten
                // (0 or all ones): then the data is the rest of the file.
                let end = match size {
                    0 | 0xFFFF_FFFF => bytes.len(),
                    size => (at + 8).saturating_add(size).min(bytes.len()),
                };
                break &bytes[at + 8..end];
            }
            at += 8 + size;
        };
        let left: Vec<f32> = data
            .as_chunks::<8>()
            .0
            .iter()
            .map(|frame| f32::from_le_bytes(frame[..4].try_into().unwrap()))
            .collect();
        // Leave out a fifth of a second at each end (the converter's
        // start, and the recorder stopped mid-cycle).
        let edge = rate as usize / 5;
        let middle = &left[edge.min(left.len())..left.len().saturating_sub(edge)];
        let silent = middle.iter().filter(|v| v.abs() < 0.05).count();
        eprintln!("graph over time (ms): {seen:?}");
        let first_silent = middle.iter().position(|v| v.abs() < 0.05);
        eprintln!("first silent frame in the middle: {first_silent:?} (middle starts 200 ms after the recording)");
        (source.graph(), left.len(), silent, source.dropped_padded())
    }

    /// 44.1 kHz in a 48 kHz graph: the converter takes 239.79 of the
    /// card's frames a cycle against the 240 written, so the tap drops a
    /// cycle about every 6.3 s; over 20 s, about as many frames as the
    /// plan says, give or take one cycle.
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a running PipeWire (graph at 48 kHz, 44.1 not allowed) and pw-record; makes a sound card in it for 20 s"]
    fn a_recording_card_at_44_1_khz_drops_what_its_plan_says() {
        let (graph, _, silent, (dropped, padded)) = record_from_card(44_100, 20);
        let planned = -graph.drift(44_100, 240) * 20.0;
        eprintln!(
            "{graph:?}: dropped {dropped}, padded {padded}, {silent} silent; planned about \
             {planned:.0} over 20 s, a cycle (240) at a time"
        );
        assert_eq!(silent, 0);
        assert!(
            (dropped as f64 - planned).abs() <= 240.0 + 60.0,
            "{dropped}"
        );
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a running PipeWire and pw-record; makes a sound card in it for a few seconds"]
    fn a_program_recording_from_the_card_hears_no_gap_at_any_rate() {
        for rate in [48_000, 96_000, 44_100, 192_000] {
            let (graph, frames, silent, (dropped, padded)) = record_from_card(rate, 3);
            eprintln!(
                "{rate} Hz, {graph:?}: {frames} frames recorded, {silent} silent in the \
                 middle; the tap dropped {dropped} and padded {padded}"
            );
            assert!(
                frames > rate as usize,
                "{rate} Hz: {frames} frames recorded"
            );
            assert_eq!(silent, 0, "{rate} Hz: silence recorded");
        }
    }

    /// Runs a sending card's cycles at its own pace for three seconds,
    /// taking its packets as a sender would; gives the graph's rate as
    /// then known and the packets missed and passed over in the last
    /// second.
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    fn run_card(
        card: &mut Card,
        packet: u32,
        packets: u32,
        cycle: u32,
        rate: u32,
    ) -> (GraphRate, u64, u64, f64) {
        let mut out = vec![0.0f32; packet as usize * 2];
        let period = std::time::Duration::from_secs_f64(cycle as f64 / rate as f64);
        let began = std::time::Instant::now();
        let mut next = began;
        // At two seconds: missed, passed over, callbacks and frames.
        let mut at_two = None;
        while began.elapsed() < std::time::Duration::from_secs(3) {
            card.start_cycle();
            for _ in 0..packets {
                card.feed.take(&mut out);
            }
            if at_two.is_none() && began.elapsed() >= std::time::Duration::from_secs(2) {
                at_two = Some((card.feed.missed(), card.feed.skipped(), card.handed()));
            }
            next += period;
            std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
        }
        let (missed, skipped, (callbacks, frames)) = at_two.unwrap_or_default();
        let (now_callbacks, now_frames) = card.handed();
        (
            card.graph(),
            card.feed.missed() - missed,
            card.feed.skipped() - skipped,
            (now_frames - frames) as f64 / (now_callbacks - callbacks).max(1) as f64,
        )
    }

    /// Writes one cycle for a recording card: frames numbered from
    /// index * 4, as the receiver would.
    fn write_cycle(writer: &mut RingWriter, index: u32) {
        write(writer, index);
    }

    fn tapped(tap: &mut Tap) -> (bool, Vec<f32>) {
        asked(tap, BLOCK)
    }

    /// What a recording card hands PipeWire when its converter asks for
    /// `frames` frames.
    fn asked(tap: &mut Tap, frames: u32) -> (bool, Vec<f32>) {
        let mut out = vec![9.0; frames as usize];
        let fresh = tap.take(&mut out);
        (fresh, out)
    }

    #[test]
    fn a_converter_asking_less_than_a_cycle_gets_every_frame_until_a_cycle_waits() {
        // PipeWire's converter, at a rate the cycle does not divide, asks
        // for a little less than the cycle the receiver writes: each frame
        // is handed on once and in order, and when a whole cycle would be
        // left waiting the tap catches up to the newest, counting what it
        // dropped. (Handing a whole cycle each time instead left a part
        // in PipeWire's buffer; PipeWire then skipped the next cycle's
        // callback and played that cycle short: about half of every cycle
        // silent, measured with PipeWire 1.6.12 at 44.1 and 192 kHz.)
        let (mut writer, reader) = ring(1, 64);
        let mut tap = Tap::new(reader, 1, BLOCK);
        let mut heard = Vec::new();
        for index in 0..4 {
            write_cycle(&mut writer, index);
            let (fresh, out) = asked(&mut tap, 3);
            assert!(fresh);
            heard.push(out);
        }
        assert_eq!(
            heard,
            vec![
                vec![0.0, 1.0, 2.0],
                vec![3.0, 4.0, 5.0],
                vec![6.0, 7.0, 8.0],
                vec![13.0, 14.0, 15.0]
            ]
        );
        assert_eq!((tap.dropped(), tap.padded(), tap.empty()), (4, 0, 0));
    }

    #[test]
    fn a_converter_asking_more_than_a_cycle_gets_every_frame_once_and_silence() {
        let (mut writer, reader) = ring(1, 64);
        let mut tap = Tap::new(reader, 1, BLOCK);
        write_cycle(&mut writer, 0);
        assert_eq!(asked(&mut tap, 5), (true, vec![0.0, 1.0, 2.0, 3.0, 0.0]));
        write_cycle(&mut writer, 1);
        assert_eq!(asked(&mut tap, 5), (true, vec![4.0, 5.0, 6.0, 7.0, 0.0]));
        // No frame is handed on twice.
        assert_eq!(asked(&mut tap, 5), (false, vec![0.0; 5]));
        assert_eq!((tap.dropped(), tap.padded(), tap.empty()), (0, 7, 1));
    }

    #[test]
    fn a_recording_program_gets_each_cycle_once_in_order() {
        let (mut writer, reader) = ring(1, 64);
        let mut tap = Tap::new(reader, 1, BLOCK);
        for index in 0..6 {
            write_cycle(&mut writer, index);
            let first = (index * BLOCK) as f32;
            assert_eq!(
                tapped(&mut tap),
                (true, vec![first, first + 1.0, first + 2.0, first + 3.0])
            );
        }
        assert_eq!(tap.empty(), 0);
    }

    #[test]
    fn a_cycle_with_nothing_new_is_silence_not_the_last_block_again() {
        let (mut writer, reader) = ring(1, 64);
        let mut tap = Tap::new(reader, 1, BLOCK);
        // Before the receiver has written anything: silence, no fault.
        assert_eq!(tapped(&mut tap), (false, vec![0.0; 4]));
        assert_eq!(tap.empty(), 0);

        write_cycle(&mut writer, 0);
        assert!(tapped(&mut tap).0);
        // A cycle the receiver did not start: nothing new was written.
        assert_eq!(tapped(&mut tap), (false, vec![0.0; 4]));
        assert_eq!(tap.empty(), 1);

        // If the receiver got ahead, the newest block is the one heard.
        write_cycle(&mut writer, 1);
        write_cycle(&mut writer, 2);
        assert_eq!(tapped(&mut tap), (true, vec![8.0, 9.0, 10.0, 11.0]));
        assert_eq!(tap.dropped(), 4);
    }
}
