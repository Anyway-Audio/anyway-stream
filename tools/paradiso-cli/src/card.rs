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
/// written for them, one cycle at a time.
///
/// The receiver writes one cycle of audio and then starts the card's
/// cycle, so each cycle finds exactly one new block: the newest.
#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
pub struct Tap {
    reader: RingReader,
    channels: usize,
    last: Option<u32>,
    empty: u64,
}

impl Tap {
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn new(reader: RingReader, channels: usize) -> Self {
        Tap {
            reader,
            channels,
            last: None,
            empty: 0,
        }
    }

    /// Fills `out` (one cycle, interleaved) with the newest audio
    /// written, or with silence when nothing has been written since the
    /// last cycle.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn take(&mut self, out: &mut [f32]) -> bool {
        let head = self.reader.head();
        if head.is_none() || head == self.last {
            // Waiting for the receiver to begin is not a fault.
            self.empty += head.is_some() as u64;
            out.fill(0.0);
            return false;
        }
        self.last = head;
        let frames = (out.len() / self.channels) as u32;
        let head = head.expect("checked above");
        self.reader.read(head.wrapping_sub(frames), out);
        true
    }

    /// Cycles that ran with nothing new written for them.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn empty(&self) -> u64 {
        self.empty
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

impl GraphRate {
    /// The plan for a card at `card_rate` whose cycle is `cycle_frames`
    /// of its own frames, in a graph at `graph_rate` (0: not known).
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn plan(card_rate: u32, cycle_frames: u32, graph_rate: u32) -> GraphRate {
        match graph_rate {
            0 => GraphRate::Unknown,
            graph if graph == card_rate => GraphRate::Native,
            graph => GraphRate::Converted {
                graph,
                quantum: (cycle_frames as u64 * graph as u64)
                    .div_ceil(card_rate.max(1) as u64)
                    .max(1) as u32,
            },
        }
    }

    /// Whether a cycle of `quantum` graph frames lasts exactly the card's
    /// cycle: true unless converted at a ratio the cycle does not divide
    /// (44.1 kHz against 48 kHz, say), where the card falls behind or
    /// ahead of the stream by part of a frame a cycle, and a packet is
    /// passed over or sent silent now and then.
    pub fn exact(self, card_rate: u32, cycle_frames: u32) -> bool {
        match self {
            GraphRate::Converted { graph, quantum } => {
                quantum as u64 * card_rate as u64 == cycle_frames as u64 * graph as u64
            }
            _ => true,
        }
    }

    /// What the command says of it, once known: for a card at `card_rate`
    /// whose cycle is `cycle_frames`.
    pub fn words(self, card_rate: u32, cycle_frames: u32) -> Option<String> {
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
                if !self.exact(card_rate, cycle_frames) {
                    words.push_str(
                        " The card's cycle is not a whole number of the graph's frames, so a \
                         packet is passed over or sent silent now and then.",
                    );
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
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use paradiso::ring::{ring, RingWriter};
    use pipewire as pw;
    use pipewire::properties::properties;
    use pipewire::spa;

    use super::{Feed, GraphRate, Tap};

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
    }

    /// A running card that programs record from.
    pub struct Source {
        pub description: String,
        writer: RingWriter,
        channels: usize,
        position: u32,
        empty: Arc<AtomicU64>,
        node: Node,
    }

    impl Source {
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
            self.empty.load(Ordering::Relaxed)
        }

        /// How the card meets PipeWire's graph, as far as is known.
        pub fn graph(&self) -> GraphRate {
            self.node.graph()
        }
    }

    /// Which way the audio goes, and the card's end of it.
    enum Side {
        Play { writer: RingWriter, position: u32 },
        Record { tap: Tap, empty: Arc<AtomicU64> },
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
        let side = Side::Play {
            writer,
            position: 0,
        };
        Ok(Card {
            node: launch(name, channels, rate, cycle, side)?,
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
        let empty = Arc::new(AtomicU64::new(0));
        let side = Side::Record {
            tap: Tap::new(reader, channels),
            empty: empty.clone(),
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
            empty,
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
                    let rate = unsafe { time.assume_init() }.rate;
                    if rate.num == 1 && rate.denom > 0 {
                        seen_rate.store(rate.denom, Ordering::Relaxed);
                    }
                }
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                match &mut side {
                    Side::Play { writer, position } => {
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
                    }
                    Side::Record { tap, empty } => {
                        let frames = match data.data() {
                            Some(bytes) => {
                                let frames = (bytes.len() / stride)
                                    .min(cycle as usize)
                                    .min(scratch.len() / channels);
                                let block = &mut scratch[..frames * channels];
                                tap.take(block);
                                empty.store(tap.empty(), Ordering::Relaxed);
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

        // Once the graph's rate is known: if it is not the card's, the
        // cycle forced must be counted in the graph's frames, so that a
        // cycle still lasts as long as the packets it carries. Looked at
        // every 20 ms, on this (not real-time) thread, and set once.
        let raw = stream.as_raw_ptr();
        let set = Cell::new(false);
        let timer = mainloop.loop_().add_timer(move |_| {
            if set.get() {
                return;
            }
            let plan = GraphRate::plan(rate, cycle, graph_rate.load(Ordering::Relaxed));
            if let GraphRate::Converted { quantum, .. } = plan {
                let props = properties! { "node.force-quantum" => quantum.to_string() };
                // SAFETY: the stream outlives the timer (dropped first, at
                // the end of this function), and this runs on the loop's
                // own thread, where the stream is used.
                unsafe {
                    pw::sys::pw_stream_update_properties(raw, props.dict().as_raw_ptr());
                }
            }
            set.set(!matches!(plan, GraphRate::Unknown));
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
        // 44.1 kHz in a 48 kHz graph: four 48-frame packets are 208.98
        // graph frames, so not exact; rounded up.
        let converted = GraphRate::plan(44_100, 192, 48_000);
        assert_eq!(
            converted,
            GraphRate::Converted {
                graph: 48_000,
                quantum: 209
            }
        );
        assert!(!converted.exact(44_100, 192));
        assert!(GraphRate::Native.exact(44_100, 192));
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
    fn the_card_says_whether_it_runs_natively_and_how_to_make_it() {
        assert_eq!(GraphRate::Unknown.words(96_000, 480), None);
        let native = GraphRate::Native.words(96_000, 480).unwrap();
        assert!(native.contains("nothing is resampled"), "{native}");
        let converted = GraphRate::plan(96_000, 480, 48_000)
            .words(96_000, 480)
            .unwrap();
        assert!(converted.contains("runs at 48000 Hz"), "{converted}");
        assert!(converted.contains("PipeWire resamples"), "{converted}");
        assert!(converted.contains("allowed-rates"), "{converted}");
        assert!(!converted.contains("now and then"), "{converted}");
        let inexact = GraphRate::plan(44_100, 192, 48_000)
            .words(44_100, 192)
            .unwrap();
        assert!(inexact.contains("now and then"), "{inexact}");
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
        let (_, cycle) = cycle_for(96_000, 96, 5);
        let card = start("Paradiso rate check", 2, 96_000, 96, cycle).unwrap();
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while card.graph() == GraphRate::Unknown {
            assert!(
                std::time::Instant::now() < give_up,
                "the graph's rate never came"
            );
            card.start_cycle();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        eprintln!(
            "{:?}: {:?}",
            card.graph(),
            card.graph().words(96_000, cycle)
        );
    }

    /// Writes one cycle for a recording card: frames numbered from
    /// index * 4, as the receiver would.
    fn write_cycle(writer: &mut RingWriter, index: u32) {
        write(writer, index);
    }

    fn tapped(tap: &mut Tap) -> (bool, Vec<f32>) {
        let mut out = vec![9.0; BLOCK as usize];
        let fresh = tap.take(&mut out);
        (fresh, out)
    }

    #[test]
    fn a_recording_program_gets_each_cycle_once_in_order() {
        let (mut writer, reader) = ring(1, 64);
        let mut tap = Tap::new(reader, 1);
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
        let mut tap = Tap::new(reader, 1);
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
    }
}
