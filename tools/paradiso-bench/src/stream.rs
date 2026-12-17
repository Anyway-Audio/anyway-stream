// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sending the test signal, and receiving and checking it, each on a
//! thread of its own that reports what it has measured so far.
//!
//! The receiver reads the stream as a player does, from the
//! `ReceiveSession`'s ring a link offset ([`LINK_OFFSET_FRAMES`]) behind
//! the PTP clock, in two ways at once:
//!
//! - every frame, read with its mark (received or not), is checked
//!   against the signal ([`crate::pattern::Verifier`]): the exact check;
//! - a `Playout` at the stream's own rate renders the same reads into a
//!   sound card that is not there, one 5 ms block at a time on the local
//!   clock, and its `delivery` log counts what a player would have played
//!   as silence, and why (the library's "Counting dropouts" recipe).
//!
//! A second socket on the stream's group times each packet's arrival
//! against its RTP timestamp on this side's PTP clock.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use paradiso::clock::{ClockModel, MediaClock};
use paradiso::delivery::{FrameState, SilenceCause};
use paradiso::net::{self, local_now_ns};
use paradiso::playout::Playout;
use paradiso::proto::pcm::Encoding;
use paradiso::proto::rtp::RtpPacket;
use paradiso::proto::sdp::{RefClock, StreamInfo};
use paradiso::ptp_service::PtpService;
use paradiso::receive_session::{ReceiveOptions, ReceiveSession, Timing};
use paradiso::send_session::{
    PacketSource, SendConfig, SendSession, FRAMES_PER_PACKET, SAMPLE_RATE,
};

use crate::control::MEDIA_PORT;
use crate::figures::{Histogram, RecvFigures, SendFigures, LONG_KEPT};
use crate::pattern::{self, Verifier};
use crate::wire::JobState;

/// How far behind the PTP clock the receiver reads: 10 ms, as
/// `paradiso receive` does by default.
pub const LINK_OFFSET_FRAMES: u32 = 480;
/// The block the receiver's player renders: 5 ms.
const BLOCK_FRAMES: usize = 240;
/// The most frames checked in one read.
const READ_FRAMES: usize = 4_800;
/// How long after its planned length a receiver waits to be told where
/// the stream ended before it gives up.
pub const END_WAIT_S: u32 = 30;
/// How often a job publishes its figures.
const PUBLISH_NS: i64 = 100_000_000;
/// How long a receiver may take to begin reading before it is said to be
/// ready anyway (it then has no clock yet; what it misses is counted).
const READY_WAIT: Duration = Duration::from_secs(3);
/// A loop this far behind its blocks starts again from now.
const BEHIND_NS: i64 = 100_000_000;

/// A random number, not for secrets: a group or a seed.
pub fn random_u64() -> u64 {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_i64(local_now_ns());
    hasher.write_u64(COUNT.fetch_add(1, Ordering::Relaxed));
    hasher.finish()
}

/// Faults a test injects into what this side sends.
#[cfg(feature = "test-hooks")]
#[derive(Debug, Clone, Copy, Default)]
pub struct Faults {
    /// Drop one packet in this many (as if the network lost it), the
    /// middle one of each run of them: never the first or last of a
    /// stream unless it is shorter than this.
    pub drop_one_in: Option<u64>,
    /// Flip the lowest bit of one sample (frame 7, the last channel) of
    /// this packet, counted from 0.
    pub flip_in_packet: Option<u64>,
    /// On the receiving side: while a stream is received, another sender,
    /// from this address (a second loopback address), sends packets of
    /// the same format to the same group and port.
    pub foreign_from: Option<Ipv4Addr>,
    /// On the receiving side: the player reads this many frames behind
    /// the PTP clock instead of [`LINK_OFFSET_FRAMES`]. For the loopback
    /// tests, whose shared runners can stall a sending thread for longer
    /// than 10 ms allows; a real run is always at 10 ms.
    pub link_offset_frames: Option<u32>,
}

/// How far behind the PTP clock this side's player reads: 10 ms
/// ([`LINK_OFFSET_FRAMES`]), or what a test's faults say.
#[cfg(feature = "test-hooks")]
pub fn link_offset(faults: &Faults) -> u32 {
    faults.link_offset_frames.unwrap_or(LINK_OFFSET_FRAMES)
}

/// A second sender on a stream's group, for a test (see
/// [`Faults::foreign_from`]); it stops when dropped.
#[cfg(feature = "test-hooks")]
pub struct Foreign {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Starts a [`Foreign`] sender: from `from`, out of `interface` with a
/// multicast time to live of 0 (it cannot leave the machine), a packet a
/// millisecond of `channels` channels of noise, for `seconds`.
#[cfg(feature = "test-hooks")]
pub fn send_foreign(
    from: Ipv4Addr,
    interface: Ipv4Addr,
    group: Ipv4Addr,
    channels: u16,
    seconds: u32,
) -> io::Result<Foreign> {
    let socket = std::net::UdpSocket::bind((from, 0))?;
    let options = socket2::SockRef::from(&socket);
    options.set_multicast_if_v4(&interface)?;
    options.set_multicast_ttl_v4(0)?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("bench-foreign".into())
            .spawn(move || {
                let until = local_now_ns() + seconds as i64 * 1_000_000_000;
                let mut packet = vec![0x80, 97];
                packet.resize(
                    12 + FRAMES_PER_PACKET as usize * channels as usize * 3,
                    0x55,
                );
                packet[8..12].copy_from_slice(&0x0bad_f00du32.to_be_bytes());
                let mut sequence = 0u16;
                let mut due = local_now_ns();
                while !stop.load(Ordering::Relaxed) && local_now_ns() < until {
                    packet[2..4].copy_from_slice(&sequence.to_be_bytes());
                    let timestamp = u32::from(sequence).wrapping_mul(FRAMES_PER_PACKET);
                    packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
                    let _ = socket.send_to(&packet, (group, MEDIA_PORT));
                    sequence = sequence.wrapping_add(1);
                    due += 1_000_000;
                    net::sleep_until(due);
                }
            })?
    };
    Ok(Foreign {
        stop,
        thread: Some(thread),
    })
}

#[cfg(feature = "test-hooks")]
impl Drop for Foreign {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The signal as a library packet source; it notes the frames it sent.
struct PatternSource {
    seed: u64,
    channels: u16,
    first: Option<u32>,
    end: Option<u32>,
    packets: u64,
    #[cfg(feature = "test-hooks")]
    flip_in_packet: Option<u64>,
}

impl PacketSource for PatternSource {
    fn fill(&mut self, frame: i64, _: &ClockModel, media: &MediaClock, samples: &mut [f32]) -> i64 {
        let index = media.timestamp(frame);
        pattern::fill(self.seed, self.channels, index, samples);
        #[cfg(feature = "test-hooks")]
        if self.flip_in_packet == Some(self.packets) {
            let at = 7 * self.channels as usize + self.channels as usize - 1;
            samples[at] = pattern::to_f32(pattern::from_f32(samples[at]) ^ 1);
        }
        self.first.get_or_insert(index);
        self.end = Some(index.wrapping_add(FRAMES_PER_PACKET));
        self.packets += 1;
        frame
    }
}

/// A stream opened, not yet sending.
pub struct PreparedSend {
    session: SendSession,
    source: PatternSource,
    #[cfg(feature = "test-hooks")]
    faults: Faults,
}

/// Opens a stream of the signal to `group`, timed by `ptp` (which must
/// be locked). Nothing is sent until it is started.
pub fn open_send(
    interface: Ipv4Addr,
    ptp: &Arc<PtpService>,
    name: &str,
    group: Ipv4Addr,
    channels: u16,
    seed: u64,
    #[cfg(feature = "test-hooks")] faults: Faults,
) -> Result<PreparedSend, String> {
    let model = ptp.clock().ok_or("no PTP lock")?;
    let mut config = SendConfig::new(name, channels);
    config.destination = Some(group);
    config.port = MEDIA_PORT;
    config.domain = ptp.domain();
    let session = SendSession::open(interface, config, Some(ptp.clone()), model)
        .map_err(|error| format!("the stream could not be opened: {error}"))?;
    Ok(PreparedSend {
        session,
        source: PatternSource {
            seed,
            channels,
            first: None,
            end: None,
            packets: 0,
            #[cfg(feature = "test-hooks")]
            flip_in_packet: faults.flip_in_packet,
        },
        #[cfg(feature = "test-hooks")]
        faults,
    })
}

/// A stream being sent, on its own thread.
pub struct SendJob {
    stop: Arc<AtomicBool>,
    live: Arc<Mutex<(JobState, SendFigures)>>,
    thread: Option<JoinHandle<()>>,
}

impl PreparedSend {
    /// Sends for `seconds`, or until `stop_all` or [`SendJob::stop`]; the
    /// stream is withdrawn when it ends.
    pub fn start(self, seconds: u32, stop_all: Arc<AtomicBool>) -> io::Result<SendJob> {
        let stop = Arc::new(AtomicBool::new(false));
        let live = Arc::new(Mutex::new((JobState::Running, SendFigures::default())));
        let thread = {
            let (stop, live) = (stop.clone(), live.clone());
            std::thread::Builder::new()
                .name("bench-send".into())
                .spawn(move || self.run(seconds, &stop, &stop_all, &live))?
        };
        Ok(SendJob {
            stop,
            live,
            thread: Some(thread),
        })
    }

    fn run(
        mut self,
        seconds: u32,
        stop: &AtomicBool,
        stop_all: &AtomicBool,
        live: &Mutex<(JobState, SendFigures)>,
    ) {
        let realtime = paradiso::realtime::promote_current_thread(1_000_000, 100_000);
        let mut late = Histogram::new(-1_000, 100_000);
        let mut figures = SendFigures {
            realtime,
            ..SendFigures::default()
        };
        let until = local_now_ns() + seconds as i64 * 1_000_000_000;
        let mut publish = local_now_ns();
        #[cfg(feature = "test-hooks")]
        let mut attempted = 0u64;
        let state = loop {
            if stop.load(Ordering::Relaxed) || stop_all.load(Ordering::Relaxed) {
                break JobState::Stopped;
            }
            if local_now_ns() >= until {
                break JobState::Done;
            }
            #[cfg(feature = "test-hooks")]
            if let Some(n) = self.faults.drop_one_in.filter(|n| *n > 0) {
                if attempted % n == n / 2 {
                    self.session.drop_next_packet_for_tests();
                }
            }
            let sent = self.session.send_next(&mut self.source);
            if sent.resynced {
                figures.resyncs += 1;
                continue;
            }
            #[cfg(feature = "test-hooks")]
            {
                attempted += 1;
            }
            figures.failed += sent.failed as u64;
            figures.grandmaster_changes += sent.grandmaster_changed as u64;
            late.add(sent.late_ns / 1_000);
            figures.late_over_1ms += (sent.late_ns > 1_000_000) as u64;
            let now = local_now_ns();
            if now >= publish {
                publish = now + PUBLISH_NS;
                self.note(&mut figures, &late);
                *live.lock().unwrap_or_else(|p| p.into_inner()) =
                    (JobState::Running, figures.clone());
            }
        };
        self.session.withdraw();
        self.note(&mut figures, &late);
        *live.lock().unwrap_or_else(|p| p.into_inner()) = (state, figures);
    }

    fn note(&self, figures: &mut SendFigures, late: &Histogram) {
        figures.sent = self.session.sent();
        figures.resumes = self.session.resumes();
        figures.held = self.session.held();
        figures.first = self.source.first;
        figures.end = self.source.end;
        figures.late_us = late.spread();
    }
}

impl SendJob {
    /// What it has measured, and whether it is still sending.
    pub fn figures(&self) -> (JobState, SendFigures) {
        self.live.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Stops sending (the stream is withdrawn) and waits for the thread.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.join();
    }

    pub fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for SendJob {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the receiver has been told of a stream: which frames were sent.
type End = Arc<Mutex<Option<(u32, u32)>>>;

/// A stream being received and checked, on its own threads.
pub struct RecvJob {
    stop: Arc<AtomicBool>,
    end: End,
    live: Arc<Mutex<(JobState, RecvFigures)>>,
    thread: Option<JoinHandle<()>>,
}

/// Joins `group`, as described by the control channel (no SAP), and
/// starts checking what arrives, its player `link_offset` frames behind
/// the PTP clock ([`LINK_OFFSET_FRAMES`] but in tests). Gives up
/// `seconds` plus [`END_WAIT_S`] later if it has not been told where the
/// stream ended.
#[allow(clippy::too_many_arguments)]
pub fn start_recv(
    interface: Ipv4Addr,
    ptp: &Arc<PtpService>,
    origin: Ipv4Addr,
    group: Ipv4Addr,
    channels: u16,
    seed: u64,
    seconds: u32,
    link_offset: u32,
    stop_all: Arc<AtomicBool>,
) -> io::Result<RecvJob> {
    let grandmaster = ptp.status().grandmaster().unwrap_or_default();
    let stream = describe(origin, group, channels, grandmaster, ptp.domain());
    // Only the peer's packets: any other sender's on the group is left
    // out before it is checked or counted, and counted as foreign.
    let session = ReceiveSession::start_from(
        interface,
        &stream,
        Some(ptp.clone()),
        {
            let mut options = ReceiveOptions::default();
            options.read_behind_frames = Some(link_offset);
            options
        },
        origin,
    )?;
    let side = net::open_receiver(group, MEDIA_PORT, interface, true)?;
    let kernel_stamps = net::enable_rx_timestamps(&side);
    let stop = Arc::new(AtomicBool::new(false));
    let end: End = Arc::new(Mutex::new(None));
    let live = Arc::new(Mutex::new((JobState::Running, RecvFigures::default())));
    let arrivals = Arc::new(Mutex::new(Histogram::new(-50_000, 250_000)));
    // Its own flag: the check stops it when it ends, however it ends.
    let timing = Arc::new(AtomicBool::new(false));
    let timer = {
        let (timing, arrivals, ptp) = (timing.clone(), arrivals.clone(), ptp.clone());
        std::thread::Builder::new()
            .name("bench-arrival".into())
            .spawn(move || time_arrivals(&side, origin, &ptp, &timing, &arrivals))?
    };
    let reading = Arc::new(AtomicBool::new(false));
    let thread = {
        let (stop, end, live) = (stop.clone(), end.clone(), live.clone());
        let checking = Checking {
            link_offset,
            reading: reading.clone(),
            session,
            seed,
            channels,
            seconds,
            kernel_stamps,
            arrivals,
            timing,
            timer: Some(timer),
        };
        std::thread::Builder::new()
            .name("bench-check".into())
            .spawn(move || checking.run(&stop, &stop_all, &end, &live))?
    };
    // Ready only once every frame from now on will be read: a sender told
    // to start must not begin before the check does.
    wait_for(READY_WAIT, &stop, || reading.load(Ordering::Relaxed));
    Ok(RecvJob {
        stop,
        end,
        live,
        thread: Some(thread),
    })
}

/// The stream as the control channel describes it (no SAP): the
/// signal's format, from `origin` to `group` on the media port.
fn describe(
    origin: Ipv4Addr,
    group: Ipv4Addr,
    channels: u16,
    grandmaster: paradiso::proto::ptp::ClockIdentity,
    domain: u8,
) -> StreamInfo {
    StreamInfo {
        name: "paradiso-bench".into(),
        origin,
        session_id: 1,
        session_version: 1,
        destination: group,
        port: MEDIA_PORT,
        ttl: 32,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: SAMPLE_RATE,
        channels,
        frames_per_packet: FRAMES_PER_PACKET,
        ref_clock: RefClock::Ptp {
            grandmaster,
            domain,
        },
        media_clock_offset: Some(0),
        source: None,
    }
}

/// Times each packet's arrival against its RTP timestamp, on this side's
/// PTP clock, in microseconds.
fn time_arrivals(
    socket: &std::net::UdpSocket,
    origin: Ipv4Addr,
    ptp: &PtpService,
    stop: &AtomicBool,
    arrivals: &Mutex<Histogram>,
) {
    let media = MediaClock {
        sample_rate: SAMPLE_RATE,
        offset: 0,
    };
    // As the session's own receiving thread asks: where the kernel does
    // not stamp arrivals, the stamp is the read's, and a thread woken late
    // would add its lateness to the transit measured.
    paradiso::realtime::promote_current_thread(1_000_000, 100_000);
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        let Ok((received, source)) = net::recv_timestamped_from(socket, &mut buf) else {
            continue; // a timeout every 50 ms, to look at the flag
        };
        // Only the peer's packets are timed (the session counts the rest).
        if source.is_none_or(|source| *source.ip() != origin) {
            continue;
        }
        let Ok(packet) = RtpPacket::parse(&buf[..received.length]) else {
            continue;
        };
        let Some(model) = ptp.clock() else {
            continue;
        };
        let arrival = model.ptp_ns(received.arrival_ns);
        let frame = media.frame(arrival);
        let behind = media.timestamp(frame).wrapping_sub(packet.header.timestamp) as i32;
        let sent_ns = media.ptp_ns(frame - behind as i64);
        arrivals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .add((arrival - sent_ns).div_euclid(1_000));
    }
}

struct Checking {
    /// How far behind the PTP clock its player reads, in frames.
    link_offset: u32,
    /// Set once the check has begun reading.
    reading: Arc<AtomicBool>,
    session: ReceiveSession,
    seed: u64,
    channels: u16,
    seconds: u32,
    kernel_stamps: bool,
    arrivals: Arc<Mutex<Histogram>>,
    /// Stops the arrival timer.
    timing: Arc<AtomicBool>,
    timer: Option<JoinHandle<()>>,
}

impl Checking {
    fn run(
        mut self,
        stop: &AtomicBool,
        stop_all: &AtomicBool,
        end: &Mutex<Option<(u32, u32)>>,
        live: &Mutex<(JobState, RecvFigures)>,
    ) {
        paradiso::realtime::promote_current_thread(5_000_000, 1_000_000);
        let channels = self.channels as usize;
        let clock = self.session.clock();
        let media = self.session.media();
        let mut play_reader = self.session.reader();
        let mut check_reader = self.session.reader();
        let mut playout = Playout::new(channels, SAMPLE_RATE, SAMPLE_RATE);
        let log = playout.delivery();
        let mut runs = log.cursor();
        let threshold = log.long_run_threshold();
        let mut verifier = Verifier::new(self.seed, self.channels);
        let mut out = vec![0f32; BLOCK_FRAMES * channels];
        let mut read = vec![0f32; READ_FRAMES * channels];
        let mut marks = vec![FrameState::Audio; READ_FRAMES];
        let mut long_lengths = Vec::new();
        let mut cursor: Option<u32> = None;
        let mut held: Option<ClockModel> = None;
        let block_ns = BLOCK_FRAMES as i64 * 1_000_000_000 / SAMPLE_RATE as i64;
        let give_up = local_now_ns() + (self.seconds + END_WAIT_S) as i64 * 1_000_000_000;
        let mut due = local_now_ns();
        let mut publish = due;
        let state = loop {
            if stop.load(Ordering::Relaxed) || stop_all.load(Ordering::Relaxed) {
                break JobState::Stopped;
            }
            net::sleep_until(due);
            let now = local_now_ns();
            if now - due > BEHIND_NS {
                due = now; // this thread stalled: carry on from now
            }
            let at = due;
            due += block_ns;
            held = clock.clock().or(held);
            let Some(model) = held else {
                playout.deliver_silence(BLOCK_FRAMES, Some(at));
                continue;
            };
            // What a player at the link offset plays now, as a card whose
            // clock is this machine's would.
            let (frame, fraction) = media.position(model.ptp_ns(at));
            let target = media.timestamp(frame).wrapping_sub(self.link_offset);
            playout.render_timed(&mut play_reader, (target, fraction), &mut out, at);
            // And every frame up to there, checked.
            let from = *cursor.get_or_insert(target);
            self.reading.store(true, Ordering::Relaxed);
            let ahead = target.wrapping_sub(from) as i32;
            if ahead < 0 {
                // The clock stepped back: wait for it to come past again.
            } else {
                let mut from = from;
                let mut left = ahead as usize;
                while left > 0 {
                    let n = left.min(READ_FRAMES);
                    check_reader.read_marked(from, &mut read[..n * channels], &mut marks[..n]);
                    for i in 0..n {
                        verifier.frame(
                            from.wrapping_add(i as u32),
                            &read[i * channels..(i + 1) * channels],
                            marks[i] == FrameState::Audio,
                        );
                    }
                    from = from.wrapping_add(n as u32);
                    left -= n;
                }
                cursor = Some(target);
            }
            while let Some(run) = runs.next_run() {
                if run.cause != SilenceCause::NotStarted
                    && run.frames >= threshold
                    && long_lengths.len() < LONG_KEPT
                {
                    long_lengths.push(run.frames);
                }
            }
            let told = *end.lock().unwrap_or_else(|p| p.into_inner());
            let finished = match (told, cursor) {
                (Some((_, end)), Some(at)) => at.wrapping_sub(end) as i32 >= 0,
                _ => false,
            };
            if finished {
                break JobState::Done;
            }
            if now >= give_up {
                break JobState::Stopped;
            }
            if now >= publish {
                publish = now + PUBLISH_NS;
                let figures = self.figures(&verifier, &log, &long_lengths, told);
                *live.lock().unwrap_or_else(|p| p.into_inner()) = (JobState::Running, figures);
            }
        };
        let told = *end.lock().unwrap_or_else(|p| p.into_inner());
        let figures = self.figures(&verifier, &log, &long_lengths, told);
        self.session.stop();
        self.timing.store(true, Ordering::Relaxed);
        if let Some(timer) = self.timer.take() {
            let _ = timer.join();
        }
        *live.lock().unwrap_or_else(|p| p.into_inner()) = (state, figures);
    }

    fn figures(
        &self,
        verifier: &Verifier,
        log: &paradiso::delivery::DeliveryLog,
        long_lengths: &[u64],
        end: Option<(u32, u32)>,
    ) -> RecvFigures {
        let tally = verifier.closed_tally();
        let counts = self.session.counts();
        let delivery = log.counts();
        let arrivals = self
            .arrivals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut f = RecvFigures {
            timing: match self.session.timing() {
                Timing::Ptp => "ptp",
                _ => "stream",
            }
            .into(),
            checked: tally.correct + tally.wrong + tally.missing,
            correct: tally.correct,
            wrong: tally.wrong,
            missing: tally.missing,
            slipped: tally.slipped,
            slip_offset: tally.slip_offset.map(|(offset, _)| offset as i64),
            swapped: tally.swapped,
            corrupt: tally.corrupt,
            unclassified: tally.unclassified,
            wrong_at: tally.wrong_at.clone(),
            missing_runs: tally.missing_runs,
            longest_missing: tally.longest_missing,
            missing_at: tally.missing_at.clone(),
            startup_silence: delivery.silent_frames_for(SilenceCause::NotStarted),
            silent_missing: delivery.silent_frames_for(SilenceCause::Missing),
            silent_late: delivery.silent_frames_for(SilenceCause::Late),
            silent_resync: delivery.silent_frames_for(SilenceCause::Resync),
            silent_restart: delivery.silent_frames_for(SilenceCause::SenderRestart),
            silent_held: delivery.silent_frames_for(SilenceCause::AwaitingDescription),
            silent_sleep: delivery.silent_frames_for(SilenceCause::Sleep),
            open_silence: delivery.open.map_or(0, |open| open.frames),
            long_runs: delivery.long_runs,
            long_threshold: delivery.long_run_threshold,
            long_lengths: long_lengths.to_vec(),
            arrived_late: delivery.arrived_late_frames,
            packets: counts.packets,
            // Missed while this side's interface was away: for a bench
            // of the network, that is the network's loss.
            lost: counts.lost + counts.away,
            slept: counts.slept,
            late: counts.late,
            duplicates: counts.duplicates,
            reordered: counts.reordered,
            too_late: counts.too_late,
            other_senders: counts.other_senders,
            restarts: counts.restarts(),
            foreign: self.session.foreign_packets(),
            arrivals: arrivals.count(),
            arrival_us: arrivals.spread(),
            kernel_stamps: self.kernel_stamps,
            failure: match self.session.health() {
                paradiso::receive_session::Health::Failing { error } => Some(error),
                _ => None,
            },
            ..RecvFigures::default()
        };
        if let Some((first, end)) = end {
            let window = pattern::window(verifier.tally(), first, end);
            f.missing_runs = window.gaps;
            f.longest_missing = window.longest_gap;
            f.missing_at = window.gaps_at;
            f.expected = window.expected;
            f.correct = window.correct;
            f.wrong = window.wrong;
            f.missing = window.missing;
            f.head_missing = window.head_missing;
            f.tail_missing = window.tail_missing;
            f.unaccounted = window.unaccounted;
        }
        f
    }
}

impl RecvJob {
    /// Says which frames were sent: from `first` to one before `end`. The
    /// check ends once it has read past `end`.
    pub fn tell_end(&self, first: u32, end: u32) {
        *self.end.lock().unwrap_or_else(|p| p.into_inner()) = Some((first, end));
    }

    pub fn figures(&self) -> (JobState, RecvFigures) {
        self.live.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Stops receiving and waits for the threads.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for RecvJob {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Waits up to `limit` for `done`, looking every 50 ms, unless `stop`.
pub fn wait_for(limit: Duration, stop: &AtomicBool, done: impl Fn() -> bool) -> bool {
    let until = std::time::Instant::now() + limit;
    while std::time::Instant::now() < until {
        if done() {
            return true;
        }
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    done()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A stream as the receiver describes one, for tests.
    pub(crate) fn stream_info() -> StreamInfo {
        describe(
            Ipv4Addr::new(192, 0, 2, 10),
            Ipv4Addr::new(239, 69, 200, 1),
            2,
            Default::default(),
            0,
        )
    }

    #[test]
    fn random_numbers_differ() {
        assert_ne!(random_u64(), random_u64());
    }

    #[test]
    fn the_source_sends_the_signal_and_notes_its_frames() {
        let mut source = PatternSource {
            seed: 9,
            channels: 2,
            first: None,
            end: None,
            packets: 0,
            #[cfg(feature = "test-hooks")]
            flip_in_packet: None,
        };
        let media = MediaClock {
            sample_rate: SAMPLE_RATE,
            offset: 0,
        };
        let model = ClockModel::fixed(0, 0);
        let mut samples = vec![0f32; 96];
        let first = (1i64 << 32) - 48;
        assert_eq!(source.fill(first, &model, &media, &mut samples), first);
        source.fill(first + 48, &model, &media, &mut samples);
        assert_eq!(source.first, Some(u32::MAX - 47));
        assert_eq!(source.end, Some(48));
        assert_eq!(pattern::from_f32(samples[1]), pattern::value(9, 1, 0));
    }
}
