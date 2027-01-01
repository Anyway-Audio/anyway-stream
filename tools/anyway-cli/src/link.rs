// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway link`: audio between two sites, over a private network or a VPN
//! (`anyway_stream::link_session`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::Duration;

use anyway_stream::capture::{CaptureSource, DEFAULT_CAPTURE_DELAY_MS};
use anyway_stream::delivery::FrameState;
use anyway_stream::link_session::{
    Choice, LinkAudio, LinkAudioFormat, LinkClock, LinkConfig, LinkRole, LinkSession, LinkStatus,
    Pcm, Situation, DEFAULT_PORT, DEFAULT_TAKES_CHANNELS, DEFAULT_TAKES_RATE,
};
use anyway_stream::net::local_now_ns;
use anyway_stream::playout::LinkOffset;
use anyway_stream::proto::text::shown;
use anyway_stream::ptp_service::{PtpConfig, PtpService};
use anyway_stream::receive_session::ReadCursor;
use anyway_stream::send_session::{frames_for_packet_time, PacketSource, Tone};
use anyway_stream_audio as audio;
use clap::{Args, Subcommand};

use crate::wav::{WavFormat, WavWriter};
use crate::{input_error_line, input_pick, link_status, ptp_status, running, until, Result};

/// What a player leaves beyond its card's own delay.
const PLAYER_MS: u32 = 2;
/// The most a sound card may need.
const CARD_MS: u32 = 250;

#[derive(Subcommand)]
pub enum LinkCommand {
    /// Wait for the other end to call, on one UDP port of one address.
    /// Only the addresses given with --from are answered
    Listen {
        /// The other end's private or VPN address. May be given more than
        /// once: any of them may call, one at a time
        #[arg(long, value_name = "ADDR", required = true)]
        from: Vec<IpAddr>,
        #[command(flatten)]
        link: LinkArgs,
    },
    /// Call an end that listens. Nothing has to be opened on this side
    Call {
        /// The other end's private or VPN address, as ADDR or ADDR:PORT
        /// (an IPv6 address with a port goes in brackets). Port 5010 unless
        /// given
        #[arg(value_name = "ADDR[:PORT]", value_parser = peer)]
        to: SocketAddr,
        #[command(flatten)]
        link: LinkArgs,
    },
    /// Show this user's running links on this machine, and why one is bad.
    /// Exit status 0 when all are well, 3 when one is not, 1 when none runs
    Status,
}

#[derive(Args)]
pub struct LinkArgs {
    /// This machine's address the link uses, and optionally its port:
    /// private or a VPN's [default: the one the system reaches the other
    /// end from; port 5010 to listen, any to call]
    #[arg(long, value_name = "ADDR[:PORT]", value_parser = bind)]
    bind: Option<Bind>,
    /// This end's name, shown at the other
    #[arg(long, default_value = "Anyway")]
    name: String,
    /// Send a test tone of this many Hz
    #[arg(long, value_name = "HZ", num_args = 0..=1, default_missing_value = "1000",
          conflicts_with_all = ["input", "input_device"])]
    tone: Option<f64>,
    /// The tone's level in dBFS
    #[arg(long, default_value_t = -20.0, allow_negative_numbers = true)]
    level: f64,
    /// Send the default sound card input
    #[arg(long)]
    input: bool,
    /// Send this input: an id, or part of a name that fits one device (see
    /// `anyway devices`)
    #[arg(long, value_name = "NAME")]
    input_device: Option<String>,
    /// How long after capture a sample is sent; must cover the sound
    /// card's block size
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_CAPTURE_DELAY_MS)]
    capture_delay_ms: f64,
    /// Channels sent
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..=8))]
    channels: u16,
    /// Sample rate sent, in Hz
    #[arg(long, default_value_t = 48_000)]
    rate: u32,
    /// Encoding sent: L24 or L16
    #[arg(long, default_value = "L24", value_parser = ["L24", "L16", "l24", "l16"])]
    encoding: String,
    /// Packet time sent, in µs: 1000 or 4000. 4000 needs less of the line,
    /// and fits two channels of L24 at 48 kHz
    #[arg(long, value_name = "US", default_value = "1000", value_parser = ["1000", "4000"])]
    packet_time: String,
    /// Play what the other end sends on the default sound card output
    #[arg(long)]
    play: bool,
    /// Play it on this output: an id, or part of a name that fits one
    /// device (see `anyway devices`)
    #[arg(long, value_name = "NAME")]
    device: Option<String>,
    /// Record what the other end sends to this WAV file (24-bit)
    #[arg(long, value_name = "FILE")]
    wav: Option<PathBuf>,
    /// The delay the other end's audio is played at: short, normal or safe,
    /// chosen from the line, measured for 10 s, and then held; or a number
    /// of milliseconds, 20 to 2000. Short is for talking, safe for
    /// transmitters and cellular lines
    #[arg(long, default_value = "normal", value_name = "DELAY")]
    delay: Choice,
    /// The most channels taken from the other end; with --max-rate and the
    /// longest delay this settles the memory taken for them
    #[arg(long, value_name = "N", default_value_t = DEFAULT_TAKES_CHANNELS,
          value_parser = clap::value_parser!(u16).range(1..=8))]
    max_channels: u16,
    /// The highest sample rate all those channels may have; fewer channels
    /// may have more (8 at 48000 allow 4 at 96000)
    #[arg(long, value_name = "HZ", default_value_t = DEFAULT_TAKES_RATE,
          value_parser = clap::value_parser!(u32).range(44_100..=192_000))]
    max_rate: u32,
    /// Time the audio sent by the PTP clock on --interface (this machine
    /// follows and never serves). When both ends' grandmasters say their
    /// time is traceable (GNSS at both sites), audio plays at its timestamp
    /// plus a fixed delay; otherwise each end follows the other's rate.
    /// PTP itself never crosses the link
    #[arg(long)]
    ptp: bool,
    /// Stop after this many seconds of real time (default: until Ctrl-C)
    #[arg(long)]
    seconds: Option<u64>,
}

fn address(text: &str) -> std::result::Result<(IpAddr, Option<u16>), String> {
    if let Ok(address) = text.parse::<IpAddr>() {
        return Ok((address, None));
    }
    text.parse::<SocketAddr>()
        .map(|both| (both.ip(), Some(both.port())))
        .map_err(|_| {
            "an address, or ADDR:PORT ([ADDR]:PORT for IPv6); a name is not looked up".to_string()
        })
}

/// An address of this machine, and the port if one was given.
#[derive(Debug, Clone, Copy)]
struct Bind {
    at: SocketAddr,
    has_port: bool,
}

fn bind(text: &str) -> std::result::Result<Bind, String> {
    let (address, port) = address(text)?;
    // A link-local IPv6 address keeps its zone only this way.
    let at = text.parse().unwrap_or_else(|_| SocketAddr::new(address, 0));
    Ok(Bind {
        at,
        has_port: port.is_some_and(|port| port != 0),
    })
}

fn peer(text: &str) -> std::result::Result<SocketAddr, String> {
    // A link-local IPv6 address keeps its scope this way.
    if let Ok(both) = text.parse::<SocketAddr>() {
        return Ok(both);
    }
    let (address, port) = address(text)?;
    Ok(SocketAddr::new(address, port.unwrap_or(DEFAULT_PORT)))
}

/// The address the system would send from to reach `to`. Sends nothing.
fn address_towards(to: SocketAddr) -> Result<SocketAddr> {
    let any: SocketAddr = match to.ip() {
        IpAddr::V4(_) => ([0, 0, 0, 0], 0).into(),
        IpAddr::V6(_) => ([0u16; 8], 0).into(),
    };
    let found = UdpSocket::bind(any)
        .and_then(|socket| {
            socket.connect(to)?;
            socket.local_addr()
        })
        .map_err(|error| format!("no way to {} from here ({error}): give --bind", to.ip()))?;
    Ok(found)
}

/// The audio sent, and the input device that must be held meanwhile.
type Sending = (
    Option<(LinkAudioFormat, Box<dyn PacketSource + Send>)>,
    Option<audio::Input>,
);

fn sending(args: &LinkArgs) -> Result<Sending> {
    let packet_time = args.packet_time.parse()?;
    let frames = frames_for_packet_time(args.rate, packet_time)
        .ok_or_else(|| format!("--rate {}: not a rate a link sends", args.rate))?;
    let format = LinkAudioFormat {
        pcm: match args.encoding.as_str() {
            "L16" | "l16" => Pcm::L16,
            _ => Pcm::L24,
        },
        channels: args.channels,
        sample_rate: args.rate,
        frames: frames as u16,
    };
    if let Some(frequency) = args.tone {
        let tone = Tone::new(frequency, args.level, args.rate, args.channels as usize);
        return Ok((Some((format, Box::new(tone))), None));
    }
    if !args.input && args.input_device.is_none() {
        return Ok((None, None));
    }
    let input = audio::Input::open_at_rate_within(
        args.input_device.as_deref(),
        args.rate,
        args.capture_delay_ms,
        "--capture-delay-ms",
        |error| crate::lines::say_line(input_error_line(error)),
    )?;
    eprintln!("Capturing from {}", input.description);
    let source = CaptureSource::for_stream(
        input.reader(),
        input.channels(),
        input.rate(),
        &input_pick(args.channels, input.channels()),
        args.capture_delay_ms,
        args.rate,
        frames,
    )?;
    Ok((Some((format, Box::new(source))), Some(input)))
}

/// Writes the other end's audio to a file as it becomes due: every frame,
/// in order, with silence where nothing came.
struct Recorder {
    wav: Option<WavWriter>,
    audio: LinkAudio,
    cursor: ReadCursor,
    samples: Vec<f32>,
    marks: Vec<FrameState>,
    silent: u64,
    frames: u64,
}

impl Recorder {
    fn new(path: &std::path::Path, audio: LinkAudio) -> Result<Recorder> {
        let format = audio.format;
        Ok(Recorder {
            wav: Some(WavWriter::create(
                path,
                format.channels,
                format.sample_rate,
                WavFormat::Pcm24,
            )?),
            audio,
            cursor: ReadCursor::default(),
            samples: Vec::new(),
            marks: Vec::new(),
            silent: 0,
            frames: 0,
        })
    }

    fn record(&mut self) -> Result<()> {
        let target = self
            .audio
            .clock
            .clock()
            .map(|model| self.audio.media.timestamp_at(model.ptp_ns(local_now_ns())));
        let head = self.audio.reader.head();
        let rate = self.audio.format.sample_rate;
        let Some((from, frames)) = self.cursor.advance(head, target, rate) else {
            return Ok(());
        };
        self.samples
            .resize(frames * self.audio.format.channels as usize, 0.0);
        self.marks.resize(frames, FrameState::Audio);
        // Said first, so that the link counts as missing what this misses.
        self.audio
            .reader
            .mark_played(from.wrapping_add(frames as u32));
        self.audio
            .reader
            .read_marked(from, &mut self.samples, &mut self.marks);
        self.frames += frames as u64;
        self.silent += self
            .marks
            .iter()
            .filter(|mark| **mark != FrameState::Audio)
            .count() as u64;
        if let Some(wav) = &mut self.wav {
            if wav.write(&self.samples)? {
                eprintln!("The file is as long as a WAV file can be: recording ended.");
                if let Some(wav) = self.wav.take() {
                    wav.finish()?;
                }
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        if let Some(wav) = self.wav.take() {
            wav.finish()?;
        }
        eprintln!(
            "Recorded {:.1} s, {:.1} ms of it silence where audio was missing.",
            self.frames as f64 / self.audio.format.sample_rate as f64,
            self.silent as f64 * 1e3 / self.audio.format.sample_rate as f64
        );
        Ok(())
    }
}

/// One status line.
fn status_line(status: &LinkStatus) -> String {
    let mut parts = Vec::new();
    if !status.far_name.is_empty() {
        parts.push(shown(&status.far_name).to_string());
    }
    let ms = |ns: i64| (ns + 500_000) / 1_000_000;
    let playing = status.situation == Some(Situation::Up);
    if let Some(delay) = status.delay_ns {
        parts.push(match status.growing_to_ns {
            Some(to) => format!("{} ms, growing to {}", ms(delay), ms(to)),
            None => format!("{} ms", ms(delay)),
        });
    }
    match (&status.situation, status.health) {
        (Some(situation), health) if !playing || health.is_none() => {
            parts.push(situation.to_string())
        }
        (_, Some(health)) => parts.push(health.to_string()),
        _ => {}
    }
    if let Some(trip) = status.round_trip_ns {
        parts.push(format!("round trip {} ms", ms(trip)));
    }
    if status.health.is_some() {
        parts.push(format!(
            "lost {}, repaired {}, dropouts {}",
            status.lost, status.repaired, status.dropouts
        ));
        if let Some(margin) = status.margin_ns {
            parts.push(format!("margin {} ms", ms(margin)));
        }
        if status.common_time {
            parts.push("common time".into());
        } else if let Some(ppm) = status.far_ppm {
            parts.push(format!("following the other end, {ppm:+.1} ppm"));
        }
    }
    // A millisecond or two is ordinary.
    if status.held_up_ns >= 10_000_000 {
        parts.push(format!("held up here {} ms", ms(status.held_up_ns)));
    }
    if status.beyond_delay {
        parts.push("audio comes too late for this delay: give a longer one".into());
    }
    if status.far_clock_distrusted {
        parts.push("the other end's clock is not the traceable one it says it is".into());
    }
    if status.waits_for_ptp {
        parts.push("sending nothing until PTP gives a time".into());
    }
    if status.sent > 0 {
        parts.push(format!(
            "sent {} ({} again), dropouts there {}",
            status.sent, status.copies, status.far_dropouts
        ));
    }
    if status.failed > 0 {
        parts.push(format!("{} packets the system refused", status.failed));
    }
    if status.strangers > 0 {
        parts.push(format!(
            "{} packets from addresses not allowed",
            status.strangers
        ));
    }
    if status.unread > 0 {
        parts.push(format!(
            "{} packets dropped unread: more came than the link reads, from an allowed address \
             or a forged one",
            status.unread
        ));
    }
    parts.join(" | ")
}

pub fn run(command: LinkCommand, interface: Option<Ipv4Addr>, domain: Option<u8>) -> Result<()> {
    let (role, port, args) = match command {
        LinkCommand::Listen { from, link } => (LinkRole::Listen(from), DEFAULT_PORT, link),
        LinkCommand::Call { to, link } => (LinkRole::Call(to), 0, link),
        LinkCommand::Status => return link_status::run(),
    };
    let peer = match &role {
        LinkRole::Call(to) => *to,
        LinkRole::Listen(from) => SocketAddr::new(from[0], DEFAULT_PORT),
        _ => unreachable!("the two roles made above"),
    };
    // Refused before a socket asks the system the way there.
    for address in match &role {
        LinkRole::Listen(from) => from.clone(),
        _ => vec![peer.ip()],
    } {
        anyway_stream::link_session::core::address::check(address)?;
    }
    let (mut at, has_port) = match args.bind {
        Some(bind) => (bind.at, bind.has_port),
        None => (address_towards(peer)?, false),
    };
    if !has_port {
        at.set_port(port);
    }
    let mut config = LinkConfig::new(args.name.clone(), role.clone(), at);
    config.delay = args.delay;
    config.takes_channels = args.max_channels;
    config.takes_rate = args.max_rate;
    let mut _clock_reporter = None;
    if args.ptp {
        let interface = interface.ok_or("--ptp needs --interface: this site's audio network")?;
        let service = PtpService::start_with(interface, PtpConfig::follow(domain.unwrap_or(0)))?;
        let service = Arc::new(service);
        // `anyway ptp status` shows it.
        let purpose = anyway_stream::ptp_condition::Purpose::Audio;
        _clock_reporter = Some(ptp_status::Reporter::start("link", purpose, &service));
        config.clock = LinkClock::Ptp(service);
    }
    let (sends, input) = sending(&args)?;
    if let Some((format, _)) = &sends {
        eprintln!(
            "Sending {} channels of {:?} at {} Hz",
            format.channels, format.pcm, format.sample_rate
        );
    } else {
        eprintln!("Sending nothing (--tone, --input or --input-device would)");
    }
    let link = LinkSession::open(config, sends)?;
    let role = match &role {
        LinkRole::Call(to) => format!("Calling {to} from {}", link.local_addr()),
        LinkRole::Listen(from) => {
            let from: Vec<String> = from.iter().map(IpAddr::to_string).collect();
            format!(
                "Listening on UDP {} for calls from {}",
                link.local_addr(),
                from.join(", ")
            )
        }
        _ => String::new(),
    };
    eprintln!("{role}");
    eprintln!(
        "Link messages version {}: the other end needs the same",
        anyway_stream::link_session::core::wire::VERSION
    );
    eprintln!(
        "The audio is not encrypted by the link: only the private network or VPN keeps it private."
    );

    let mut reporter = link_status::Reporter::new(role);
    let mut next_report = local_now_ns();
    let until = until(args.seconds);
    let wants_playing = args.play || args.device.is_some();
    let mut player: Option<audio::Player> = None;
    let mut recorder: Option<Recorder> = None;
    // Why the recording ended before the link did, if it did.
    let mut unrecorded: Option<String> = None;
    let mut generation = 0;
    let mut next_line = local_now_ns();
    let mut last = LinkStatus::default();
    while running(until) {
        if !link.is_running() {
            return Err("the link's threads ended".into());
        }
        if let Some(audio) = link.audio().filter(|audio| audio.generation != generation) {
            generation = audio.generation;
            let format = audio.format;
            eprintln!(
                "The other end sends {} channels of {:?} at {} Hz",
                format.channels, format.pcm, format.sample_rate
            );
            if wants_playing {
                drop(player.take());
                let frames = |ms: u32| ms * format.sample_rate / 1000;
                let started = audio::start_playback(
                    args.device.as_deref(),
                    audio.reader.clone(),
                    audio.clock.clone(),
                    Arc::new(AtomicU32::new(0)),
                    audio.media,
                    LinkOffset::redundant(format.sample_rate, frames(PLAYER_MS), frames(CARD_MS)),
                    format.channels as usize,
                )?;
                eprintln!("Playing on {}", started.description);
                player = Some(started);
            }
            match (&args.wav, recorder.take()) {
                (Some(_), Some(old)) => {
                    eprintln!("Its format changed: recording ended.");
                    old.finish()?;
                }
                (Some(path), None) if generation == 1 => {
                    recorder = Some(Recorder::new(path, audio)?);
                }
                _ => {}
            }
        }
        // The link and the sound go on without the recording.
        if let Some(Err(error)) = recorder.as_mut().map(Recorder::record) {
            let why = format!("the recording stopped: {error}");
            eprintln!("link: {why}. The link goes on.");
            (recorder, unrecorded) = (None, Some(why));
        }
        if let Some(why) = player.as_ref().and_then(|player| player.failed()) {
            return Err(format!("the sound card output: {why}").into());
        }
        if let Some(why) = input.as_ref().and_then(|input| input.failed()) {
            return Err(format!("the sound card input: {why}").into());
        }
        let status = link.status();
        // Changes at once; the rest each second.
        let changed = status.situation.as_ref().map(std::mem::discriminant)
            != last.situation.as_ref().map(std::mem::discriminant);
        let grown = status.raises > last.raises;
        if grown {
            let delay = status.growing_to_ns.or(status.delay_ns).unwrap_or(0);
            println!(
                "Delay raised to {} ms: the path got slower",
                delay / 1_000_000
            );
        }
        if status.dropouts > last.dropouts {
            println!(
                "Dropout: the latest packet came {} ms {} the delay; this end's threads were held \
                 up {} ms at most",
                (status.margin_ns.unwrap_or(0).abs() + 500_000) / 1_000_000,
                match status.margin_ns {
                    Some(margin) if margin >= 0 => "inside",
                    _ => "past",
                },
                (status.held_up_ns + 500_000) / 1_000_000,
            );
        }
        if status.situation.is_some() && (changed || local_now_ns() >= next_line) {
            next_line = local_now_ns() + 1_000_000_000;
            println!("{}", status_line(&status));
        }
        if status.situation.is_some() && local_now_ns() >= next_report {
            next_report = local_now_ns() + 1_000_000_000;
            reporter.report(&status, status_line(&status));
        }
        last = status;
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(player);
    if let Some(recorder) = recorder {
        recorder.finish()?;
    }
    println!("Stopped. {}", status_line(&link.status()));
    match unrecorded {
        Some(why) => Err(why.into()),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream::link_session::Health;

    #[test]
    fn a_peer_is_an_address_with_or_without_a_port() {
        assert_eq!(
            peer("127.0.0.2").unwrap(),
            "127.0.0.2:5010".parse().unwrap()
        );
        assert_eq!(peer("127.0.0.2:7").unwrap(), "127.0.0.2:7".parse().unwrap());
        assert_eq!(peer("::1").unwrap(), "[::1]:5010".parse().unwrap());
        assert_eq!(peer("[::1]:7").unwrap(), "[::1]:7".parse().unwrap());
        assert!(peer("studio.example.com")
            .unwrap_err()
            .contains("not looked up"));
    }

    #[test]
    fn the_status_line_says_the_delay_and_one_word_first() {
        let mut status = LinkStatus::default();
        status.situation = Some(Situation::Up);
        status.far_name = "Studio B".into();
        status.delay_ns = Some(240_000_000);
        status.health = Some(Health::Good);
        status.round_trip_ns = Some(40_600_000);
        status.far_ppm = Some(3.1);
        status.margin_ns = Some(143_200_000);
        status.held_up_ns = 2_000_000;
        assert_eq!(
            status_line(&status),
            "Studio B | 240 ms | Good | round trip 41 ms | lost 0, repaired 0, dropouts 0 | \
             margin 143 ms | following the other end, +3.1 ppm"
        );
        (status.strangers, status.unread) = (5, 0);
        assert!(status_line(&status).ends_with("| 5 packets from addresses not allowed"));
        (status.strangers, status.unread) = (0, 9);
        let line = status_line(&status);
        assert!(line.contains("| 9 packets dropped unread") && !line.contains("not allowed"));
        status.situation = Some(Situation::Silent { seconds: 4 });
        assert!(status_line(&status).starts_with("Studio B | 240 ms | Nothing heard for 4 s"));
    }

    #[test]
    fn a_public_address_is_refused_before_anything_is_opened() {
        let args = <crate::Cli as clap::Parser>::parse_from(["anyway", "link", "call", "8.8.8.8"]);
        let crate::Command::Link { command } = args.command else {
            panic!("not the link command");
        };
        let why = run(command, None, None).unwrap_err().to_string();
        assert!(
            why.starts_with("8.8.8.8 is not a private or VPN address"),
            "{why}"
        );
    }
}
