//! A sound card that exists only in PipeWire, clocked by the network.
//!
//! Programs play to it like any other output. It has no clock of its own:
//! the sender starts each of the sound server's cycles when a packet is
//! due by the network's clock, so programs run at the network's rate and
//! their samples go into packets untouched, with nothing resampled.
//!
//! Each cycle hands over one packet's worth of audio. [`Feed`] is the
//! sender's side of that hand-over.

use paradiso::ring::RingReader;

/// Takes the card's audio one block per packet.
///
/// The card writes a block for every cycle the sender starts, so there is
/// normally exactly one new block each time. If a cycle ran late there is
/// none: that packet is silence, and the late block is passed over when
/// the next arrives, so the audio never falls further behind.
pub struct Feed {
    reader: RingReader,
    block: u32,
    next: Option<u32>,
    missed: u64,
    skipped: u64,
}

impl Feed {
    // Only a card makes one, and not every build has a card.
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub fn new(reader: RingReader, block_frames: u32) -> Self {
        Feed {
            reader,
            block: block_frames,
            next: None,
            missed: 0,
            skipped: 0,
        }
    }

    /// Fills `out` (one block, interleaved) with the newest block the card
    /// has finished, or silence when there is no new one.
    pub fn take(&mut self, out: &mut [f32]) -> bool {
        let Some(head) = self.reader.head() else {
            out.fill(0.0);
            return false;
        };
        // The first block taken is the newest there is.
        let next = *self.next.get_or_insert(head.wrapping_sub(self.block));
        let waiting = head.wrapping_sub(next) as i32 / self.block as i32;
        if waiting < 1 {
            out.fill(0.0);
            self.missed += 1;
            return false;
        }
        let passed_over = waiting as u32 - 1;
        self.skipped += passed_over as u64;
        let at = next.wrapping_add(passed_over * self.block);
        self.reader.read(at, out);
        self.next = Some(at.wrapping_add(self.block));
        true
    }

    /// Packets sent as silence because the card's block was not ready.
    pub fn missed(&self) -> u64 {
        self.missed
    }

    /// Blocks passed over because they arrived too late to send.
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
pub fn start(_name: &str, _channels: usize, _rate: u32, _block: u32) -> Result<Card, String> {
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
    /// `channels` channels at `rate`, handing over `block` frames a cycle.
    pub fn start(name: &str, channels: usize, rate: u32, block: u32) -> Result<Card, String> {
        // A second of audio: far more than the one block ever waiting.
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
                    block,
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
            feed: Feed::new(reader, block),
            description: format!(
                "\"{name}\", a PipeWire output at {rate} Hz, {channels} channels, \
                 {block} frames a cycle"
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
        let mut feed = Feed::new(reader, BLOCK);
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
        let mut feed = Feed::new(reader, BLOCK);
        assert_eq!(take(&mut feed), (false, vec![0.0; 4]));
        // Waiting for the card to start is not a fault.
        assert_eq!(feed.missed(), 0);
    }

    #[test]
    fn a_late_block_costs_one_silent_packet_and_is_then_passed_over() {
        let (mut writer, reader) = ring(1, 64);
        let mut feed = Feed::new(reader, BLOCK);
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
        let mut feed = Feed::new(reader, BLOCK);
        assert_eq!(take(&mut feed), (true, vec![8.0, 9.0, 10.0, 11.0]));
        assert_eq!((feed.missed(), feed.skipped()), (0, 0));
    }
}
