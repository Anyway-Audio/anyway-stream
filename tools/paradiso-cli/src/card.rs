//! A sound card that exists only in PipeWire, clocked by the network.
//!
//! Programs play to it like any other output. It has no clock of its own:
//! the sender starts each of the sound server's cycles when a packet is
//! due by the network's clock, so programs run at the network's rate and
//! their samples go into packets untouched, with nothing resampled.
//!
//! A cycle hands over a few packets' worth of audio: one packet's worth
//! would leave a program no time to be late in. [`Feed`] is the sender's
//! side of that hand-over.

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

#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub use self::pw::start;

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
}

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
pub fn start(
    _name: &str,
    _channels: usize,
    _rate: u32,
    _packet: u32,
    _cycle: u32,
) -> Result<Card, String> {
    Err(
        "this build has no PipeWire sound card. On Linux, build with \
         `--features pipewire`"
            .into(),
    )
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod pw {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::JoinHandle;

    use paradiso::ring::{ring, RingWriter};
    use pipewire as pw;
    use pipewire::properties::properties;
    use pipewire::spa;

    use super::Feed;

    /// Above any real sound card's, so this node is the one that starts
    /// the cycles of every graph it is part of.
    const PRIORITY: &str = "30000";

    /// A running card. It goes away when this is dropped.
    pub struct Card {
        pub feed: Feed,
        pub description: String,
        stream: *mut pw::sys::pw_stream,
        streaming: Arc<AtomicBool>,
        stop: Option<pw::channel::Sender<()>>,
        thread: Option<JoinHandle<()>>,
    }

    impl Card {
        /// Starts one cycle of the sound server: every program playing to
        /// the card produces its next block. False until the server has
        /// made this node the one that drives.
        pub fn start_cycle(&self) -> bool {
            // A cycle started while the stream is still being set up
            // crashes PipeWire's converter (seen with 1.6.12), so wait
            // until the stream says it is running.
            if !self.streaming.load(Ordering::SeqCst) {
                return false;
            }
            // SAFETY: the stream lives on the card's thread, which ends
            // only when this value is dropped. PipeWire allows a stream
            // that drives to be triggered from another thread.
            unsafe {
                pw::sys::pw_stream_is_driving(self.stream)
                    && pw::sys::pw_stream_trigger_process(self.stream) >= 0
            }
        }
    }

    impl Drop for Card {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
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
        let (ready, started) = mpsc::channel();
        let (stop, stopped) = pw::channel::channel::<()>();
        let streaming = Arc::new(AtomicBool::new(false));
        let is_streaming = streaming.clone();
        let node_name = name.to_owned();
        let thread = std::thread::Builder::new()
            .name("paradiso-card".into())
            .spawn(move || {
                if let Err(error) = run(
                    &node_name,
                    channels,
                    rate,
                    cycle,
                    writer,
                    is_streaming,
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
        Ok(Card {
            feed: Feed::new(reader, packet, cycle),
            description: format!(
                "\"{name}\", a PipeWire output at {rate} Hz, {channels} channels, \
                 {} ms a cycle",
                cycle as f64 * 1e3 / rate as f64
            ),
            stream: stream as *mut pw::sys::pw_stream,
            streaming,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        name: &str,
        channels: usize,
        rate: u32,
        block: u32,
        mut writer: RingWriter,
        streaming: Arc<AtomicBool>,
        ready: &mpsc::Sender<Result<usize, String>>,
        stopped: pw::channel::Receiver<()>,
    ) -> Result<(), pw::Error> {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_rc(None)?;

        let props = properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CLASS => "Audio/Sink",
            *pw::keys::NODE_NAME => name,
            *pw::keys::NODE_DESCRIPTION => name,
            *pw::keys::NODE_DRIVER => "true",
            *pw::keys::PRIORITY_DRIVER => PRIORITY,
            *pw::keys::NODE_LATENCY => format!("{block}/{rate}"),
            "node.force-quantum" => block.to_string(),
            *pw::keys::NODE_ALWAYS_PROCESS => "true",
        };
        let stream = pw::stream::StreamBox::new(&core, "paradiso", props)?;

        // Runs on PipeWire's real-time thread: no locks, no memory asked for.
        let mut scratch: Vec<f32> = Vec::with_capacity(8192 * channels);
        let mut position = 0u32;
        let _listener = stream
            .add_local_listener_with_user_data(())
            .state_changed(move |_, _, _, state| {
                let running = matches!(state, pw::stream::StreamState::Streaming);
                streaming.store(running, Ordering::SeqCst);
            })
            .process(move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data().and_then(|d| d.get(offset..offset + size)) else {
                    return;
                };
                scratch.clear();
                let whole = bytes.chunks_exact(4).take(scratch.capacity());
                scratch.extend(whole.map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                let frames = scratch.len() / channels;
                writer.put(position, &scratch[..frames * channels]);
                position = position.wrapping_add(frames as u32);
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
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::DRIVER
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )?;

        let _ = ready.send(Ok(stream.as_raw_ptr() as usize));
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
}
