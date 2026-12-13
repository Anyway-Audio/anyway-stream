//! `paradiso`: discover streams, check the PTP clock, receive to a WAV file,
//! and send a test tone.

mod audio;
mod card;
mod wav;

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::{Parser, Subcommand};
use paradiso::clock::{ClockModel, ClockSource, MediaClock};
use paradiso::discovery::{Directory, Event};
use paradiso::follower::LockState;
use paradiso::net::{self, local_now_ns};
use paradiso::ordinary_clock::{ClockStatus, Role};
use paradiso::playout::{LinkOffset, Playout};
use paradiso::proto::dns;
use paradiso::proto::pcm::Encoding;
use paradiso::proto::ptp::ClockIdentity;
use paradiso::proto::sap;
use paradiso::proto::sdp::{RefClock, Sdp, StreamInfo};
use paradiso::ptp_service::{PtpOptions, PtpService};
use paradiso::ravenna::{RavennaBrowser, RavennaEvent};
use paradiso::receiver::{Receiver, ReceiverConfig};
use paradiso::resample::TAPS;
use paradiso::sender::Packetizer;
use paradiso::stream_clock::{SharedStreamClock, StreamClock};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// What a link offset leaves for the audio's trip across the network, on
/// top of whatever the sound card itself needs.
const NETWORK_ALLOWANCE_MS: f64 = 10.0;
/// The same when the stream is timed from its own packets, which is what
/// a receiver on Wi-Fi does: packets there come in bursts.
const STREAM_ALLOWANCE_MS: f64 = 60.0;
/// How far behind such a stream a recording reads it.
const STREAM_RECORD_BEHIND_MS: f64 = 250.0;

static STOP: AtomicBool = AtomicBool::new(false);

fn stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}

#[derive(Parser)]
#[command(name = "paradiso", version, about = "AES67 audio over IP tools")]
struct Cli {
    /// Address of the network interface to use (see `paradiso interfaces`)
    #[arg(long, global = true)]
    interface: Option<Ipv4Addr>,
    /// PTP domain
    #[arg(long, global = true, default_value_t = 0)]
    domain: u8,
    /// Serve as PTP grandmaster when no better clock is on the network
    #[arg(long, global = true)]
    grandmaster: bool,
    /// Election priority when --grandmaster is given; lower wins, and
    /// devices default to 128, so the default here yields to any of them
    #[arg(long, global = true, default_value_t = 254)]
    priority1: u8,
    /// This machine's PTP clock identity, as eight hex bytes
    /// (02-00-00-FF-FE-00-00-01). By default it comes from the network
    /// card when --grandmaster is given; set it to run two such clocks on
    /// one machine
    #[arg(long, global = true)]
    clock_id: Option<String>,
    /// Find streams without multicast: ask a DNS server for the RAVENNA
    /// sessions listed in this domain (such as audio.example.com). SAP
    /// and multicast DNS are then not used
    #[arg(long, global = true)]
    dns_domain: Option<String>,
    /// The DNS server to ask, as an address or address:port (default:
    /// the one this machine uses)
    #[arg(long, global = true)]
    dns_server: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the network interfaces that can be used
    Interfaces,
    /// List the sound card inputs and outputs
    Devices,
    /// List the streams announced on the network
    Discover {
        /// How long to listen; devices repeat announcements about every 30 s
        #[arg(long, default_value_t = 35)]
        seconds: u64,
    },
    /// Follow the PTP grandmaster and report how well
    Ptp {
        /// Stop after this long (default: until Ctrl-C)
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Receive a stream and report its health, optionally recording it
    Receive {
        /// Part of the stream's announced name
        stream: Option<String>,
        /// Read the stream's description from an SDP file instead
        #[arg(long)]
        sdp: Option<PathBuf>,
        /// Fetch the stream's description from its device instead, with
        /// no searching: rtsp://<device>/by-name/<session>
        #[arg(long)]
        rtsp: Option<String>,
        /// Record to this 24-bit WAV file
        #[arg(long)]
        wav: Option<PathBuf>,
        /// Stop after this long (default: until Ctrl-C)
        #[arg(long)]
        seconds: Option<u64>,
        /// Delay from a sample's timestamp to its playout (default: 10; when
        /// playing, the sound card's own delay, measured, plus 10). Raised
        /// when playing if the card cannot meet it
        #[arg(long)]
        link_offset_ms: Option<f64>,
        /// Play the stream on the default sound card output
        #[arg(long)]
        play: bool,
        /// Play on this output: an id, or part of a name that fits one device (see `paradiso devices`)
        #[arg(long)]
        device: Option<String>,
        /// Time the stream from its own packets and ignore PTP: for Wi-Fi.
        /// The delay is steady but not tied to the network's clock
        #[arg(long)]
        stream_clock: bool,
        /// With the stream clock, follow changes in the network's delay ten
        /// times more slowly
        #[arg(long)]
        hold_delay: bool,
    },
    /// Send a test tone as an announced stream (L24, 48 kHz, 1 ms packets)
    Send {
        /// Announced stream name
        #[arg(long, default_value = "Paradiso tone")]
        name: String,
        /// Multicast group (default: 239.69.x.y from this machine's address)
        #[arg(long)]
        dest: Option<Ipv4Addr>,
        #[arg(long, default_value_t = 5004)]
        port: u16,
        #[arg(long, default_value_t = 2)]
        channels: u16,
        /// Tone frequency in Hz
        #[arg(long, default_value_t = 1000.0)]
        tone: f64,
        /// Tone level in dBFS
        #[arg(long, default_value_t = -20.0, allow_negative_numbers = true)]
        level: f64,
        /// Send without a PTP master, timed by this machine's clock
        #[arg(long)]
        free_run: bool,
        /// Send the default sound card input instead of a tone
        #[arg(long)]
        input: bool,
        /// Send this input: an id, or part of a name that fits one device (see `paradiso devices`)
        #[arg(long)]
        input_device: Option<String>,
        /// How long after capture a sample is sent; must cover the sound
        /// card's block size
        #[arg(long, default_value_t = 25.0)]
        capture_delay_ms: f64,
        /// Send what programs play to a sound card made in PipeWire and
        /// clocked by the network; the card takes this name (Linux, in
        /// builds with the `pipewire` feature)
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "Paradiso")]
        card: Option<String>,
        /// With --card, how long each of the card's cycles is: the time
        /// a program playing to it has to produce its audio, and delay
        /// added to it. 1 leaves a program no room to wake late
        #[arg(long, value_name = "MS", default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=20))]
        card_cycle_ms: u32,
        /// Stop after this long (default: until Ctrl-C)
        #[arg(long)]
        seconds: Option<u64>,
    },
}

fn main() {
    let cli = Cli::parse();
    let _ = ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed));
    if let Err(error) = run(cli) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    if let Command::Interfaces = cli.command {
        for (name, address) in net::interfaces() {
            println!("{name}  {address}");
        }
        return Ok(());
    }
    if let Command::Devices = cli.command {
        return audio::list_devices();
    }
    let interface = match cli.interface {
        Some(address) => address,
        None => {
            let (name, address) = net::interfaces()
                .into_iter()
                .next()
                .ok_or("no network interface with an IPv4 address")?;
            eprintln!("Using interface {name} ({address}); choose another with --interface");
            address
        }
    };
    let identity = match &cli.clock_id {
        Some(text) => Some(
            ClockIdentity::parse(text)
                .ok_or("--clock-id takes eight hex bytes, like 02-00-00-FF-FE-00-00-01")?,
        ),
        None => None,
    };
    let options = PtpOptions {
        domain: cli.domain,
        grandmaster: cli.grandmaster,
        priority1: cli.priority1,
        identity,
    };
    let lookup = match (cli.dns_domain, cli.dns_server) {
        (Some(domain), server) => {
            let server = match server {
                Some(text) => text
                    .parse::<SocketAddrV4>()
                    .or_else(|_| {
                        text.parse()
                            .map(|ip| SocketAddrV4::new(ip, dns::SERVER_PORT))
                    })
                    .map_err(|_| "--dns-server takes an address, or address:port")?,
                None => SocketAddrV4::new(
                    net::system_dns_server()
                        .ok_or("this machine lists no DNS server; give one with --dns-server")?,
                    dns::SERVER_PORT,
                ),
            };
            Lookup::Dns { server, domain }
        }
        (None, Some(_)) => {
            return Err("--dns-server needs --dns-domain, the domain whose sessions to list".into())
        }
        (None, None) => Lookup::Multicast,
    };
    match cli.command {
        Command::Interfaces | Command::Devices => Ok(()),
        Command::Discover { seconds } => discover(interface, seconds, &lookup),
        Command::Ptp { seconds } => ptp(interface, options, seconds),
        Command::Receive {
            stream,
            sdp,
            rtsp,
            wav,
            seconds,
            link_offset_ms,
            play,
            device,
            stream_clock,
            hold_delay,
        } => {
            let output = match (play, device) {
                (_, Some(name)) => Output::Named(name),
                (true, None) => Output::Default,
                (false, None) => Output::None,
            };
            let source = match (sdp, rtsp, stream) {
                (Some(path), ..) => StreamSource::SdpFile(path),
                (None, Some(url), _) => StreamSource::Rtsp(url),
                (None, None, Some(name)) => StreamSource::Named(name, lookup),
                (None, None, None) => {
                    return Err("name a stream, or give --rtsp <url> or --sdp <file>".into())
                }
            };
            receive(
                interface,
                options,
                source,
                wav,
                seconds,
                link_offset_ms,
                output,
                stream_clock,
                hold_delay,
            )
        }
        Command::Send {
            name,
            dest,
            port,
            channels,
            tone,
            level,
            free_run,
            input,
            input_device,
            capture_delay_ms,
            card,
            card_cycle_ms,
            seconds,
        } => {
            let source = if let Some(name) = card {
                Source::Card {
                    name,
                    cycle_ms: card_cycle_ms,
                }
            } else if input || input_device.is_some() {
                Source::Input {
                    device: input_device,
                    delay_ms: capture_delay_ms,
                }
            } else {
                Source::Tone {
                    frequency: tone,
                    level_db: level,
                }
            };
            send(
                interface, options, name, dest, port, channels, source, free_run, seconds,
            )
        }
    }
}

fn deadline(seconds: Option<u64>) -> i64 {
    seconds.map_or(i64::MAX, |s| local_now_ns() + s as i64 * 1_000_000_000)
}

fn ptp_line(status: &ClockStatus) -> String {
    let follower = &status.follower;
    let grandmaster = status
        .grandmaster()
        .map(|g| g.to_string())
        .unwrap_or_default();
    match (status.role, follower.state) {
        (Role::Master, _) => format!("PTP grandmaster (this machine) {grandmaster}"),
        (Role::Listening, _) => "PTP no master".to_string(),
        (Role::Follower, LockState::Locked) => format!(
            "PTP locked {grandmaster}  delay {:.1} µs  jitter {:.1} µs  drift {:+.2} ppm",
            follower.path_delay_ns.unwrap_or(0) as f64 / 1e3,
            follower.jitter_ns / 1e3,
            follower.drift_ppm,
        ),
        (Role::Follower, _) => {
            format!(
                "PTP locking to {grandmaster} ({} syncs)",
                follower.sync_count
            )
        }
    }
}

/// Waits for the PTP clock to have a time, reporting progress.
/// Where the loop that records a stream and reads its level has got to.
#[derive(Default)]
struct ReadCursor {
    /// Where the stream stood when its first packet came: nothing before
    /// that can be read, and its absence is not a gap.
    began: Option<u32>,
    /// The next frame to read.
    cursor: Option<u32>,
}

impl ReadCursor {
    /// The frames to read now, as (first, count). `head` is one past the
    /// newest frame received and `target` where reading should have
    /// reached by now.
    fn advance(
        &mut self,
        head: Option<u32>,
        target: Option<u32>,
        rate: u32,
    ) -> Option<(u32, usize)> {
        self.began = self.began.or(head);
        let (Some(began), Some(target)) = (self.began, target) else {
            self.cursor = None;
            return None;
        };
        // More than a second out is no wait and no backlog: the clock or
        // the stream has jumped, and reading begins again from here.
        let begin_again = |reading: &mut ReadCursor| {
            reading.began = Some(target);
            reading.cursor = Some(target);
            None
        };
        match self.cursor {
            Some(from) => match target.wrapping_sub(from) as i32 {
                frames if frames < 0 || frames > rate as i32 => begin_again(self),
                0 => None,
                frames => {
                    self.cursor = Some(target);
                    Some((from, frames as usize))
                }
            },
            None => match target.wrapping_sub(began) as i32 {
                ahead if ahead < -(rate as i32) => begin_again(self),
                ahead if ahead < 0 => None,
                _ => {
                    self.cursor = Some(target);
                    None
                }
            },
        }
    }
}

/// What a received stream is timed by.
#[derive(Debug, PartialEq)]
enum Timing {
    /// The PTP clock the stream names.
    Ptp,
    /// The stream's own packets (see [`paradiso::stream_clock`]).
    Stream { why: String },
}

/// Decides, once, before anything is played. A lock with more jitter than
/// a wire gives (16 to 100 µs measured) is a lock over Wi-Fi or worse, and
/// would move the audio about more than it steadies it.
fn choose_timing(forced: bool, names_ptp: bool, locked: bool, jitter_ns: f64) -> Timing {
    let why = if forced {
        "--stream-clock".to_string()
    } else if !names_ptp {
        "the stream names no PTP clock".to_string()
    } else if !locked {
        "no PTP lock in 15 s".to_string()
    } else if jitter_ns > 1_000_000.0 {
        format!(
            "the PTP lock is too noisy (jitter {:.1} ms)",
            jitter_ns / 1e6
        )
    } else {
        return Timing::Ptp;
    };
    Timing::Stream { why }
}

fn wait_for_lock(ptp: &PtpService, seconds: u64) -> Option<ClockModel> {
    let give_up = local_now_ns() + seconds as i64 * 1_000_000_000;
    let mut last = String::new();
    while !stopped() && local_now_ns() < give_up {
        if let Some(model) = ptp.clock() {
            eprintln!("{}", ptp_line(&ptp.status()));
            return Some(model);
        }
        let status = ptp.status();
        let line = match status.role {
            Role::Follower => format!(
                "PTP: locking to {}...",
                status.grandmaster().unwrap_or_default()
            ),
            _ => "PTP: listening for a master...".to_string(),
        };
        if line != last {
            eprintln!("{line}");
            last = line;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

// ---------------------------------------------------------------- discover

/// Where to look for streams.
enum Lookup {
    /// On the local network, with multicast: SAP announcements, and
    /// multicast DNS for the sessions RAVENNA devices list.
    Multicast,
    /// By asking a DNS server for the sessions listed in a domain. Nothing
    /// is sent to, or heard from, a multicast group.
    Dns {
        server: SocketAddrV4,
        domain: String,
    },
}

/// The ways streams are being looked for.
struct Search {
    sap: Option<std::net::UdpSocket>,
    ravenna: Option<RavennaBrowser>,
    directory: Directory,
}

impl Search {
    fn start(interface: Ipv4Addr, lookup: &Lookup) -> Result<Self> {
        let (sap, ravenna) = match lookup {
            Lookup::Multicast => (
                Some(net::open_receiver(
                    sap::MULTICAST,
                    sap::PORT,
                    interface,
                    true,
                )?),
                // Streams announced over SAP are still found without this.
                RavennaBrowser::start(interface)
                    .map_err(|error| eprintln!("Not looking for RAVENNA sessions: {error}"))
                    .ok(),
            ),
            Lookup::Dns { server, domain } => (
                None,
                Some(RavennaBrowser::start_with_server(*server, domain)?),
            ),
        };
        Ok(Search {
            sap,
            ravenna,
            directory: Directory::new(),
        })
    }

    /// Waits a moment for a SAP announcement, and says what it changed.
    fn sap_event(&mut self) -> Result<Option<Event>> {
        let Some(socket) = &self.sap else {
            std::thread::sleep(Duration::from_millis(50));
            return Ok(None);
        };
        let mut buf = [0u8; 4096];
        match socket.recv_from(&mut buf) {
            Ok((length, _)) => Ok(self.directory.handle_packet(&buf[..length], local_now_ns())),
            Err(error) if net::is_timeout(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn ravenna_event(&self) -> Option<RavennaEvent> {
        self.ravenna.as_ref().and_then(|r| r.next_event())
    }
}

fn discover(interface: Ipv4Addr, seconds: u64, lookup: &Lookup) -> Result<()> {
    let mut search = Search::start(interface, lookup)?;
    match lookup {
        Lookup::Multicast => {
            eprintln!("Listening for SAP announcements and RAVENNA sessions for {seconds} s...")
        }
        Lookup::Dns { server, domain } => eprintln!(
            "Asking the DNS server {server} for RAVENNA sessions in {domain} for {seconds} s \
             (no multicast)..."
        ),
    }
    let mut ravenna_sessions: Vec<String> = Vec::new();
    let until = deadline(Some(seconds));
    while !stopped() && local_now_ns() < until {
        match search.sap_event()? {
            Some(Event::Added(session)) => {
                for stream in &session.streams {
                    println!("+ {stream}  from {}", session.origin);
                }
            }
            Some(Event::Removed(session)) => println!("- \"{}\" withdrawn", session.name()),
            None => {}
        }
        while let Some(event) = search.ravenna_event() {
            match event {
                RavennaEvent::Added(session) => {
                    for stream in &session.streams {
                        println!(
                            "+ {stream}  from {} (RAVENNA session \"{}\")",
                            session.address, session.name
                        );
                    }
                    if !ravenna_sessions.contains(&session.name) {
                        ravenna_sessions.push(session.name);
                    }
                }
                RavennaEvent::Removed(name) => {
                    println!("- \"{name}\" withdrawn (RAVENNA session)");
                    ravenna_sessions.retain(|held| *held != name);
                }
            }
        }
    }
    eprintln!(
        "{} session(s) announced over SAP, {} listed by RAVENNA devices.",
        search.directory.sessions().len(),
        ravenna_sessions.len()
    );
    Ok(())
}

/// Looks for streams until one is named like `text`.
fn find_stream(interface: Ipv4Addr, text: &str, lookup: &Lookup) -> Result<StreamInfo> {
    let mut search = Search::start(interface, lookup)?;
    let wanted = text.to_lowercase();
    let mut listed: Vec<String> = Vec::new();
    eprintln!("Looking for a stream named like \"{text}\" (up to 35 s)...");
    let until = deadline(Some(35));
    while !stopped() && local_now_ns() < until {
        search.sap_event()?;
        if let Some(stream) = search.directory.find(text) {
            return Ok(stream.clone());
        }
        while let Some(event) = search.ravenna_event() {
            let RavennaEvent::Added(session) = event else {
                continue;
            };
            // A device may list a session under one name and describe
            // its stream under another; either will do.
            let by_session = session.name.to_lowercase().contains(&wanted);
            let named = |s: &&StreamInfo| by_session || s.name.to_lowercase().contains(&wanted);
            if let Some(stream) = session.streams.iter().find(named) {
                return Ok(stream.clone());
            }
            listed.push(session.name);
        }
    }
    let mut heard: Vec<&str> = search
        .directory
        .sessions()
        .iter()
        .map(|s| s.name())
        .collect();
    heard.extend(listed.iter().map(String::as_str));
    Err(format!("no stream named like \"{text}\" was found; heard: {heard:?}").into())
}

/// Notices a stream whose packets have stopped arriving, which the
/// counts of lost and late packets never show.
#[derive(Default)]
struct Quiet {
    heard_s: u32,
    quiet_s: u32,
    told: bool,
}

impl Quiet {
    /// Takes the number of packets that arrived in the last second, and
    /// gives something to say when the stream stops or comes back.
    fn second(&mut self, packets: u64) -> Option<String> {
        /// Quiet for this long is worth a line.
        const QUIET_S: u32 = 5;
        if packets > 0 {
            self.quiet_s = 0;
            if self.told {
                self.told = false;
                self.heard_s = 0;
                return Some("Packets are arriving again.".to_string());
            }
            self.heard_s += 1;
            return None;
        }
        self.quiet_s += 1;
        if self.quiet_s != QUIET_S || self.told {
            return None;
        }
        self.told = true;
        Some(if self.heard_s == 0 {
            format!(
                "No packets have arrived in {QUIET_S} s. Check that the sender is running, that \
                 this machine's firewall lets the stream's port in, and that the network \
                 sends multicast this way."
            )
        } else {
            format!(
                "No packets for {QUIET_S} s: the stream stopped after {} s. Either the sender \
                 stopped, or the network stopped sending it here. A stream that stops a minute \
                 or so after it starts, every time, usually means this machine's firewall \
                 drops IGMP, so the network never hears that the stream is still wanted \
                 (with firewalld: sudo firewall-cmd --add-protocol=igmp).",
                self.heard_s
            )
        })
    }
}

// --------------------------------------------------------------------- ptp

fn ptp(interface: Ipv4Addr, options: PtpOptions, seconds: Option<u64>) -> Result<()> {
    let service = PtpService::start(interface, options)?;
    eprintln!(
        "PTP domain {}, arrivals stamped by {}",
        options.domain,
        if service.kernel_timestamps() {
            "the kernel"
        } else {
            "this program"
        }
    );
    let until = deadline(seconds);
    while !stopped() && local_now_ns() < until {
        std::thread::sleep(Duration::from_secs(1));
        let status = service.status();
        println!("{}", ptp_line(&status));
        if let (LockState::Locking, Some(a)) = (status.follower.state, status.follower.announce) {
            println!(
                "  grandmaster priority {}/{} class {} accuracy 0x{:02x} steps {}",
                a.priority1, a.priority2, a.clock_class, a.clock_accuracy, a.steps_removed
            );
        }
    }
    Ok(())
}

// ----------------------------------------------------------------- receive

/// Where received audio is played.
enum Output {
    None,
    Default,
    Named(String),
}

/// How the stream to receive is described.
enum StreamSource {
    /// Found by name on the network.
    Named(String, Lookup),
    /// Fetched from its device, whose address is known.
    Rtsp(String),
    SdpFile(PathBuf),
}

#[allow(clippy::too_many_arguments)]
fn receive(
    interface: Ipv4Addr,
    options: PtpOptions,
    source: StreamSource,
    wav_path: Option<PathBuf>,
    seconds: Option<u64>,
    link_offset_ms: Option<f64>,
    output: Output,
    stream_clock: bool,
    hold_delay: bool,
) -> Result<()> {
    let first_stream = |sdp: &str| -> Result<StreamInfo> {
        Ok(Sdp::parse(sdp)?
            .streams()
            .into_iter()
            .next()
            .ok_or("the description holds no L16 or L24 audio stream")?)
    };
    let stream = match source {
        StreamSource::SdpFile(path) => first_stream(&std::fs::read_to_string(&path)?)?,
        StreamSource::Rtsp(url) => {
            let sdp = paradiso::ravenna::describe_url(&url, Duration::from_secs(3))
                .map_err(|error| format!("could not fetch {url}: {error}"))?;
            first_stream(&sdp)?
        }
        StreamSource::Named(name, lookup) => find_stream(interface, &name, &lookup)?,
    };
    eprintln!("Receiving {stream}");

    let rate = stream.sample_rate;
    let channels = stream.channels as usize;
    let ms_to_frames = |ms: f64| (ms * rate as f64 / 1000.0).round() as u32;
    let frames_to_ms = |frames: f64| frames * 1000.0 / rate as f64;

    // The stream's timestamps mean something only against the clock it
    // names. Where that clock cannot be had, or cannot be trusted (over
    // Wi-Fi, say), the stream is timed from its own packets instead.
    let names_ptp = matches!(
        stream.ref_clock,
        RefClock::Ptp { .. } | RefClock::PtpTraceable
    );
    let ptp = if names_ptp && !stream_clock {
        let options = match &stream.ref_clock {
            RefClock::Ptp { domain, .. } => PtpOptions {
                domain: *domain,
                ..options
            },
            _ => options,
        };
        Some(Arc::new(PtpService::start(interface, options)?))
    } else {
        None
    };
    let locked = ptp
        .as_ref()
        .is_some_and(|ptp| wait_for_lock(ptp, 15).is_some());
    let jitter_ns = ptp
        .as_ref()
        .map_or(0.0, |ptp| ptp.status().follower.jitter_ns);
    let timing = choose_timing(stream_clock, names_ptp, locked, jitter_ns);
    let stream_timed = matches!(timing, Timing::Stream { .. });
    match &timing {
        Timing::Ptp => {
            if let (Some(ptp), RefClock::Ptp { grandmaster, .. }) = (&ptp, &stream.ref_clock) {
                if ptp.status().grandmaster() != Some(*grandmaster) {
                    eprintln!(
                        "warning: the stream is timed by grandmaster {grandmaster}, \
                         but this network's grandmaster is {}",
                        ptp.status().grandmaster().unwrap_or_default()
                    );
                }
            }
        }
        Timing::Stream { why } => eprintln!("Timing from the stream's own packets: {why}."),
    }
    if hold_delay && !stream_timed {
        eprintln!(
            "--hold-delay applies only when the stream is timed from its own packets; ignored."
        );
    }
    // A lock that comes after all is worth a word.
    let mut awaiting_lock = stream_timed && ptp.is_some() && !locked;

    // The clock playback and this loop ask for the time. Recovered from the
    // stream, it counts in the stream's own timestamps.
    let recovered = Arc::new(SharedStreamClock::new());
    let settled = Arc::new(AtomicBool::new(false));
    // How late packets have been running, in frames, for playback to allow.
    let running_late = Arc::new(AtomicU32::new(0));
    let (clock, media): (Arc<dyn ClockSource>, MediaClock) = match &ptp {
        Some(ptp) if !stream_timed => (
            ptp.clone(),
            MediaClock {
                sample_rate: rate,
                offset: stream.media_clock_offset.unwrap_or(0),
            },
        ),
        _ => (
            recovered.clone(),
            MediaClock {
                sample_rate: rate,
                offset: 0,
            },
        ),
    };
    // The offset this loop reads the stream at, for the file and the
    // level; the sound card keeps its own (see `audio::start_playback`).
    // A recording has no need to be prompt, so over Wi-Fi it reads well
    // behind.
    let link_offset = ms_to_frames(link_offset_ms.unwrap_or(if stream_timed {
        STREAM_RECORD_BEHIND_MS
    } else {
        NETWORK_ALLOWANCE_MS
    }));

    let receiver = Receiver::new(ReceiverConfig {
        payload_type: stream.payload_type,
        encoding: stream.encoding,
        channels,
        sample_rate: rate,
        // Twice the furthest the playout offset can be raised to, which
        // is further when the stream is timed from its own packets.
        capacity_frames: (rate as usize / if stream_timed { 1 } else { 2 })
            .max(link_offset as usize * 2),
    });
    // Audio is read without this lock; it guards only the counters, which
    // are looked at once a second.
    let mut reader = receiver.reader();
    let receiver = Arc::new(Mutex::new(receiver));

    let socket = net::open_receiver(stream.destination, stream.port, interface, true)?;
    net::enable_rx_timestamps(&socket);
    {
        let receiver = receiver.clone();
        let clock = clock.clone();
        let recovered = recovered.clone();
        let settled = settled.clone();
        let running_late = running_late.clone();
        let mut recovering = stream_timed.then(|| StreamClock::new(rate, hold_delay));
        std::thread::Builder::new()
            .name("rtp-receive".into())
            .spawn(move || {
                // Woken promptly, so a packet is in the ring well before
                // the sound card needs it.
                paradiso::realtime::promote_current_thread(1_000_000, 100_000);
                let mut buf = [0u8; 2048];
                while !stopped() {
                    if let Ok(received) = net::recv_timestamped(&socket, &mut buf) {
                        let (length, arrival) = (received.length, received.arrival_ns);
                        let arrival_timestamp = clock
                            .clock()
                            .map(|model| media.timestamp_at(model.ptp_ns(arrival)));
                        let taken = receiver.lock().unwrap().push(
                            &buf[..length],
                            arrival,
                            arrival_timestamp,
                        );
                        if let (Some(recovering), Ok(Some(timestamp))) = (&mut recovering, taken) {
                            if recovering.packet(arrival, timestamp) {
                                recovered.publish(recovering.model());
                                settled.store(recovering.settled(), Ordering::Relaxed);
                                let late = recovering.lateness_ns() * rate as i64 / 1_000_000_000;
                                running_late.store(late as u32, Ordering::Relaxed);
                            }
                        }
                    }
                }
            })?;
    }

    let mut wav = match &wav_path {
        Some(path) => Some(wav::WavWriter::create(path, stream.channels, rate)?),
        None => None,
    };

    let device_name = match &output {
        Output::None => None,
        Output::Default => Some(None),
        Output::Named(name) => Some(Some(name.as_str())),
    };
    let player = match device_name {
        Some(name) => {
            let offset = match link_offset_ms {
                Some(ms) => LinkOffset::fixed(rate, ms_to_frames(ms)),
                None if stream_timed => LinkOffset::told(rate, ms_to_frames(STREAM_ALLOWANCE_MS)),
                None => LinkOffset::automatic(rate, ms_to_frames(NETWORK_ALLOWANCE_MS)),
            };
            let player = audio::start_playback(
                name,
                reader.clone(),
                clock.clone(),
                running_late.clone(),
                media,
                offset,
                channels,
            )?;
            eprintln!("Playing on {}", player.description);
            Some(player)
        }
        None => None,
    };

    let until = deadline(seconds);
    let mut reading = ReadCursor::default();
    let mut audio = Vec::new();
    let mut peak = 0f32;
    let mut frames_written = 0u64;
    let mut last = receiver.lock().unwrap().stats();
    let mut last_gaps = 0u64;
    let mut last_faded = 0u64;
    let mut last_raises = 0u64;
    let mut quiet = Quiet::default();
    // A clock that goes away is carried on from the last it gave.
    let mut held: Option<ClockModel> = None;
    let mut next_report = local_now_ns() + 1_000_000_000;

    while !stopped() && local_now_ns() < until {
        std::thread::sleep(Duration::from_millis(5));
        let now = local_now_ns();
        let current = clock.clock();
        held = current.or(held);

        let target = held.map(|model| {
            media
                .timestamp_at(model.ptp_ns(now))
                .wrapping_sub(link_offset)
        });
        if let Some((from, frames)) = reading.advance(reader.head(), target, rate) {
            audio.resize(frames * channels, 0.0);
            reader.read(from, &mut audio);
            peak = audio.iter().fold(peak, |p, s| p.max(s.abs()));
            if let Some(wav) = &mut wav {
                wav.write(&audio)?;
            }
            frames_written += frames as u64;
        }

        if now >= next_report {
            next_report += 1_000_000_000;
            let (stats, transit) = {
                let mut receiver = receiver.lock().unwrap();
                (receiver.stats(), receiver.take_transit())
            };
            let timed = match (&ptp, current) {
                (_, Some(model)) if stream_timed && settled.load(Ordering::Relaxed) => format!(
                    "stream-timed, {:+.1} ppm{}",
                    model.drift * 1e6,
                    if hold_delay { ", holding delay" } else { "" }
                ),
                _ if stream_timed => "stream-timed, settling".to_string(),
                (Some(ptp), Some(_)) => match ptp.status().role {
                    Role::Master => "PTP grandmaster".to_string(),
                    _ => format!(
                        "PTP locked, jitter {:.0} µs",
                        ptp.status().follower.jitter_ns / 1e3
                    ),
                },
                _ => "PTP unlocked".to_string(),
            };
            if awaiting_lock && ptp.as_ref().is_some_and(|ptp| ptp.clock().is_some()) {
                awaiting_lock = false;
                eprintln!("PTP lock is now available; restart to use it.");
            }
            // Audio is read one link offset behind the clock, so a packet
            // must be in by then. Senders that stamp audio with the time it
            // was captured (a sound card input) can be tens of
            // milliseconds behind.
            let needed = transit.map(|(_, high)| high + stream.frames_per_packet as i32);
            let transit = match transit {
                Some((low, high)) => format!(
                    "{:.2} to {:.2} ms",
                    frames_to_ms(low as f64),
                    frames_to_ms(high as f64)
                ),
                None => "n/a".to_string(),
            };
            let transit = match needed {
                Some(needed) if needed > link_offset as i32 && player.is_none() => format!(
                    "{transit} (audio arrives after it is read: raise --link-offset-ms to {:.0})",
                    (frames_to_ms(needed as f64) + 2.0).ceil()
                ),
                _ => transit,
            };
            let others = match stats.other_senders - last.other_senders {
                0 => String::new(),
                n => format!(" | {n} pkt/s ignored from another sender on this address"),
            };
            let level = if peak > 0.0 {
                format!("{:.1} dBFS", 20.0 * peak.log10())
            } else {
                "silent".to_string()
            };
            let card = match &player {
                Some(player) => {
                    let (ppm, error_ms, resyncs) = player.stats.read();
                    let margin = match player.stats.take_margin_ms() {
                        Some(ms) if ms < 0.0 => format!("{ms:+.1} ms (audio arrived late)"),
                        Some(ms) => format!("{ms:+.1} ms"),
                        None => "n/a".to_string(),
                    };
                    let offset = match player.stats.offset() {
                        None => "offset learning the card".to_string(),
                        Some((ms, 0)) => format!("offset {ms:.1} ms"),
                        Some((ms, raised)) => format!("offset {ms:.1} ms (raised {raised}x)"),
                    };
                    format!(
                        " | card {ppm:+.1} ppm, off {error_ms:+.3} ms, resyncs {resyncs}, {offset}, margin {margin}"
                    )
                }
                None => String::new(),
            };
            // A raised delay undoes any measurement made across it.
            if let Some((ms, raises)) = player.as_ref().and_then(|p| p.stats.offset()) {
                if raises > last_raises {
                    last_raises = raises;
                    eprintln!(
                        "Delay raised to {ms:.1} ms: packets were running late, \
                         or the sound card needed longer."
                    );
                }
            }
            let faded = player.as_ref().map_or(0, |p| p.stats.gaps());
            let fades = match faded - last_faded {
                0 => String::new(),
                n => format!(" | {n} gaps faded"),
            };
            last_faded = faded;
            // What the sound card played as silence, when there is one;
            // otherwise what this loop read as silence.
            let gaps = match &player {
                Some(player) => player.stats.underrun_frames(),
                None => reader.underrun_frames(),
            };
            println!(
                "{timed} | {} pkt/s  lost {}  late {}  reordered {} | arrival jitter {:.3} ms | \
                 transit {transit} | gaps {:.1} ms | peak {level}{card}{others}{fades}",
                stats.packets - last.packets,
                stats.lost,
                stats.too_late,
                stats.reordered,
                stats.jitter_ns / 1e6,
                frames_to_ms((gaps - last_gaps) as f64),
            );
            if let Some(line) = quiet.second(stats.packets - last.packets) {
                eprintln!("{line}");
            }
            last = stats;
            last_gaps = gaps;
            peak = 0.0;
        }
    }

    let stats = receiver.lock().unwrap().stats();
    eprintln!(
        "Done: {} packets, {} lost, {} too late, {} reordered; {:.1} s of audio{}.",
        stats.packets,
        stats.lost,
        stats.too_late,
        stats.reordered,
        frames_written as f64 / rate as f64,
        match &wav_path {
            Some(path) => format!(" written to {}", path.display()),
            None => String::new(),
        },
    );
    if last_faded > 0 {
        eprintln!("{last_faded} gaps in the audio played were faded at their edges.");
    }
    if let Some(wav) = wav {
        wav.finish()?;
    }
    Ok(())
}

// -------------------------------------------------------------------- send

/// The multicast address a stream is sent to when none is given: in the
/// range Dante devices accept (239.69.x.x), and settled by the sender's
/// address and the stream's name, so that it is the same every run and two
/// streams from one machine do not share an address.
fn default_group(interface: Ipv4Addr, name: &str) -> Ipv4Addr {
    let hash = stream_hash(interface, name);
    let folded = (hash ^ (hash >> 16) ^ (hash >> 32) ^ (hash >> 48)) as u16;
    Ipv4Addr::new(239, 69, (folded >> 8) as u8, folded as u8)
}

/// The number that identifies a sent stream's session (the `o=` line). A
/// receiver takes a new number for a new stream, so it must not change
/// from run to run.
fn session_id(interface: Ipv4Addr, name: &str) -> u64 {
    let hash = stream_hash(interface, name);
    ((hash ^ (hash >> 32)) as u32).max(1) as u64
}

/// A hash (FNV-1a) of what tells one sent stream from another: the address
/// it is sent from and its name.
fn stream_hash(interface: Ipv4Addr, name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in interface.octets().iter().chain(name.as_bytes()) {
        hash = (hash ^ *byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// What a sent stream carries.
enum Source {
    Tone {
        frequency: f64,
        level_db: f64,
    },
    Input {
        device: Option<String>,
        delay_ms: f64,
    },
    /// What programs play to a card this sender clocks (see [`card`]).
    Card {
        name: String,
        /// The length of the card's cycle, in packets of one millisecond.
        cycle_ms: u32,
    },
}

#[allow(clippy::too_many_arguments)]
fn send(
    interface: Ipv4Addr,
    options: PtpOptions,
    name: String,
    dest: Option<Ipv4Addr>,
    port: u16,
    channels: u16,
    source: Source,
    free_run: bool,
    seconds: Option<u64>,
) -> Result<()> {
    const RATE: u32 = 48_000;
    const FRAMES: i64 = 48; // 1 ms, the packet time every AES67 device accepts
    const SAP_INTERVAL_NS: i64 = 30_000_000_000;
    // Announce often at first so a listener finds the stream quickly.
    const SAP_BURST_S: [i64; 5] = [1, 2, 4, 8, 16];
    const RESYNC_NS: i64 = 100_000_000;

    if channels == 0 || channels > 8 {
        return Err(
            "channels must be 1 to 8 (the most a 1 ms L24 packet interoperates with)".into(),
        );
    }

    // The clock the stream is timed by.
    let ptp = if free_run {
        None
    } else {
        Some(PtpService::start(interface, options)?)
    };
    let (mut model, ref_clock) = match &ptp {
        Some(ptp) => {
            let model = wait_for_lock(ptp, 15).ok_or(
                "no PTP master on this network; AES67 receivers need one. \
                 Add --grandmaster to serve the clock from this machine, or \
                 --free-run to send without one",
            )?;
            let grandmaster = ptp.status().grandmaster().unwrap_or_default();
            let domain = options.domain;
            (
                model,
                RefClock::Ptp {
                    grandmaster,
                    domain,
                },
            )
        }
        None => (
            ClockModel::fixed(local_now_ns(), net::system_tai_ns()),
            RefClock::Local,
        ),
    };

    let destination = dest.unwrap_or_else(|| default_group(interface, &name));
    if !destination.is_multicast() {
        return Err(format!("{destination} is not a multicast address").into());
    }
    // The same session every run, so that a receiver takes a restart as a
    // new version of the stream it knows and not as another stream. The
    // version is the time, so each run's is higher than the last.
    let session_id = session_id(interface, &name);
    let mut stream = StreamInfo {
        name,
        origin: interface,
        session_id,
        session_version: net::system_tai_ns() as u64 / 1_000_000_000,
        destination,
        port,
        ttl: 32,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: RATE,
        channels,
        frames_per_packet: FRAMES as u32,
        ref_clock,
        media_clock_offset: Some(0),
        source: None,
    };
    let mut sdp = stream.to_sdp();
    let mut sap_hash = sap::id_hash(&sdp);
    let sap_to = SocketAddrV4::new(sap::MULTICAST, sap::PORT);
    let sap_socket = net::open_sender(interface, stream.ttl as u32, 0)?;
    eprintln!("Sending {stream}");

    let media = MediaClock {
        sample_rate: RATE,
        offset: 0,
    };
    let socket = net::open_sender(interface, stream.ttl as u32, net::DSCP_MEDIA)?;
    let to = SocketAddrV4::new(destination, port);
    let seed = local_now_ns() as u64 ^ stream.session_version;
    let mut packetizer = Packetizer::new(
        stream.payload_type,
        stream.encoding,
        channels as usize,
        seed as u32,
        (seed >> 32) as u16,
    );

    let (amplitude, phase_step) = match &source {
        Source::Tone {
            frequency,
            level_db,
        } => (
            10f64.powf(level_db / 20.0),
            std::f64::consts::TAU * frequency / RATE as f64,
        ),
        Source::Input { .. } | Source::Card { .. } => (0.0, 0.0),
    };
    // A sound card input, read at the network's rate.
    let mut capture = match &source {
        Source::Input { device, delay_ms } => {
            let recorder = audio::start_capture(device.as_deref(), channels as usize)?;
            eprintln!("Capturing from {}", recorder.description);
            let reader = Playout::new(channels as usize, recorder.device_rate, RATE);
            let delay_frames = (delay_ms * RATE as f64 / 1000.0).round() as i64;
            Some((recorder, reader, delay_frames))
        }
        Source::Tone { .. } | Source::Card { .. } => None,
    };
    // A card in the sound server that runs when this loop says so: one
    // cycle, and so a few packets of audio, every few packets.
    let cycle_packets = match &source {
        Source::Card { cycle_ms, .. } => *cycle_ms,
        _ => 1,
    };
    let mut cycle_due = 0u32;
    let mut card = match &source {
        Source::Card { name, .. } => {
            let (packet, cycle) = (FRAMES as u32, FRAMES as u32 * cycle_packets);
            let card = card::start(name, channels as usize, RATE, packet, cycle)?;
            eprintln!("Programs can play to {}", card.description);
            Some(card)
        }
        _ => None,
    };
    let (mut peak, mut margin_frames) = (0f32, i32::MAX);
    let mut phase = 0f64;
    let mut samples = vec![0f32; FRAMES as usize * channels as usize];
    let mut packet = Vec::new();

    let next_packet = |model: &ClockModel, now: i64| {
        let frame = media.frame(model.ptp_ns(now));
        frame - frame.rem_euclid(FRAMES) + FRAMES
    };
    let until = deadline(seconds);
    let mut frame = next_packet(&model, local_now_ns());
    let mut next_sap = 0i64;
    let mut announcements = 0usize;
    if !paradiso::realtime::promote_current_thread(1_000_000, 100_000) {
        eprintln!("Real-time scheduling was refused; packet timing will be looser.");
    }
    let mut next_report = local_now_ns() + 1_000_000_000;
    let (mut sent, mut resyncs, mut worst_late) = (0u64, 0u64, 0i64);
    let (mut late_sum, mut late_count, mut over_quarter) = (0i64, 0u32, 0u32);

    while !stopped() && local_now_ns() < until {
        if let Some(locked) = ptp.as_ref().and_then(|p| p.clock()) {
            model = locked; // otherwise hold the last model
        }
        // A packet leaves once its last frame has been "captured".
        let due = model.local_ns(media.ptp_ns(frame + FRAMES));
        let now = local_now_ns();
        if (now - due).abs() > RESYNC_NS {
            // This machine stalled, or the clock stepped: rejoin the present.
            frame = next_packet(&model, now);
            resyncs += 1;
            continue;
        }
        net::sleep_until(due);
        let late = local_now_ns() - due;
        worst_late = worst_late.max(late);
        late_sum += late;
        late_count += 1;
        over_quarter += (late > 250_000) as u32;

        // A packet's timestamp is when its first sample was taken. A tone
        // is "taken" now; captured audio was taken a little while ago.
        let first_frame = match &mut capture {
            None if card.is_some() => {
                // A packet of what an earlier cycle produced was played
                // "now" by the network's clock; and every few packets the
                // next cycle starts.
                let card = card.as_mut().expect("checked above");
                card.feed.take(&mut samples);
                if cycle_due == 0 && card.start_cycle() {
                    cycle_due = cycle_packets;
                }
                cycle_due = cycle_due.saturating_sub(1);
                peak = samples.iter().fold(peak, |p, s| p.max(s.abs()));
                frame
            }
            Some((recorder, reader, delay_frames)) => {
                let first_frame = frame - *delay_frames;
                let taken_at = model.local_ns(media.ptp_ns(first_frame));
                let buffer = &mut recorder.buffer;
                match buffer.position_at(taken_at) {
                    Some(target) => {
                        reader.render(buffer, target, &mut samples);
                        if let Some((next, _)) = reader.position() {
                            let needed = next.wrapping_add((TAPS / 2) as u32);
                            let margin = buffer.head().wrapping_sub(needed) as i32;
                            margin_frames = margin_frames.min(margin);
                        }
                    }
                    None => samples.fill(0.0),
                }
                peak = samples.iter().fold(peak, |p, s| p.max(s.abs()));
                first_frame
            }
            None => {
                for frame_samples in samples.chunks_exact_mut(channels as usize) {
                    frame_samples.fill((amplitude * phase.sin()) as f32);
                    phase = (phase + phase_step) % std::f64::consts::TAU;
                }
                frame
            }
        };
        packetizer.packet(media.timestamp(first_frame), &samples, &mut packet);
        if socket.send_to(&packet, to).is_ok() {
            sent += 1;
        }
        frame += FRAMES;

        let now = local_now_ns();
        if now >= next_report {
            // The description names the grandmaster, so a new one means a
            // new version of the session, announced straight away.
            let grandmaster = ptp.as_ref().and_then(|p| p.status().grandmaster());
            if grandmaster.is_some_and(|g| stream.follow_grandmaster(g)) {
                sdp = stream.to_sdp();
                sap_hash = sap::id_hash(&sdp);
                (next_sap, announcements) = (0, 0);
                eprintln!("The grandmaster changed. Now sending {stream}");
            }
        }
        if now >= next_sap {
            let wait = SAP_BURST_S.get(announcements).map(|s| s * 1_000_000_000);
            next_sap = now + wait.unwrap_or(SAP_INTERVAL_NS);
            announcements += 1;
            let _ = sap_socket.send_to(&sap::write(false, sap_hash, interface, &sdp), sap_to);
        }
        if now >= next_report {
            next_report += 1_000_000_000;
            let clock = match &ptp {
                Some(ptp) => ptp_line(&ptp.status()),
                None => "free-running".to_string(),
            };
            let input = match &capture {
                Some((recorder, reader, _)) => {
                    let level = if peak > 0.0 {
                        format!("{:.1} dBFS", 20.0 * peak.log10())
                    } else {
                        "silent".to_string()
                    };
                    let margin_ms = margin_frames as f64 * 1000.0 / recorder.device_rate as f64;
                    let margin = if margin_frames == i32::MAX {
                        "n/a".to_string()
                    } else if margin_ms < 0.0 {
                        format!(
                            "{margin_ms:+.1} ms (audio captured too late: raise --capture-delay-ms by {:.0})",
                            (-margin_ms).ceil() + 2.0
                        )
                    } else {
                        format!("{margin_ms:+.1} ms")
                    };
                    format!(
                        " | input {:+.1} ppm, margin {margin}, peak {level}",
                        reader.stats().correction_ppm
                    )
                }
                None => match &card {
                    Some(card) => {
                        let level = if peak > 0.0 {
                            format!("{:.1} dBFS", 20.0 * peak.log10())
                        } else {
                            "silent".to_string()
                        };
                        format!(
                            " | card: {} packets without audio in time, {} passed over, peak {level}",
                            card.feed.missed(),
                            card.feed.skipped()
                        )
                    }
                    None => String::new(),
                },
            };
            println!(
                "{clock} | {sent} packets sent | send lateness {:.3} ms typical, {:.2} ms worst, {over_quarter} over 0.25 ms | resyncs {resyncs}{input}",
                late_sum as f64 / late_count.max(1) as f64 / 1e6,
                worst_late as f64 / 1e6
            );
            worst_late = 0;
            (late_sum, late_count, over_quarter) = (0, 0, 0);
            peak = 0.0;
            margin_frames = i32::MAX;
        }
    }

    // Tell receivers the stream is gone rather than leaving them to time
    // out. Said three times, since one lost packet would leave the stream
    // listed until then. The withdrawal carries the whole description, as
    // a Dante device's does: Dante Controller ignores one that carries only
    // the origin line.
    let withdrawal = sap::write(true, sap_hash, interface, &sdp);
    for n in 0..3 {
        if n > 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = sap_socket.send_to(&withdrawal, sap_to);
    }
    eprintln!("Stopped after {sent} packets; announcement withdrawn.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds a second-by-second packet count and collects what is said.
    fn said(quiet: &mut Quiet, seconds: &[u64]) -> Vec<String> {
        seconds.iter().filter_map(|&n| quiet.second(n)).collect()
    }

    #[test]
    fn a_stream_that_stops_is_reported_once_with_how_long_it_ran() {
        let mut quiet = Quiet::default();
        let mut seconds = vec![1000; 70];
        seconds.extend([0; 4]);
        assert!(said(&mut quiet, &seconds).is_empty());
        // The fifth quiet second in a row.
        let lines = said(&mut quiet, &[0]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("No packets for 5 s"), "{}", lines[0]);
        assert!(lines[0].contains("after 70 s"), "{}", lines[0]);
        // A stream that dies about a minute in is the mark of a firewall
        // that drops IGMP: say so, and what to do.
        assert!(lines[0].contains("IGMP"), "{}", lines[0]);
        assert!(lines[0].contains("--add-protocol=igmp"), "{}", lines[0]);
        // And not again while it stays quiet.
        assert!(said(&mut quiet, &[0; 600]).is_empty());
    }

    #[test]
    fn a_stream_that_comes_back_is_reported_and_can_stop_again() {
        let mut quiet = Quiet::default();
        let mut seconds = vec![1000; 10];
        seconds.extend([0; 8]);
        assert_eq!(said(&mut quiet, &seconds).len(), 1);
        let lines = said(&mut quiet, &[998]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("arriving again"), "{}", lines[0]);
        assert!(said(&mut quiet, &[1000; 30]).is_empty());
        assert_eq!(said(&mut quiet, &[0; 5]).len(), 1);
    }

    #[test]
    fn a_short_pause_or_a_thin_second_is_not_reported() {
        let mut quiet = Quiet::default();
        let seconds = [1000, 0, 0, 0, 0, 1000, 3, 0, 0, 1000];
        assert!(said(&mut quiet, &seconds).is_empty());
    }

    #[test]
    fn a_stream_that_never_arrives_is_reported_differently() {
        let mut quiet = Quiet::default();
        let lines = said(&mut quiet, &[0; 5]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("No packets have arrived"), "{}", lines[0]);
        assert!(!lines[0].contains("after"), "{}", lines[0]);
    }

    #[test]
    fn the_stream_clock_is_chosen_when_ptp_cannot_be_trusted() {
        let why = |forced, names_ptp, locked, jitter_ns| match choose_timing(
            forced, names_ptp, locked, jitter_ns,
        ) {
            Timing::Ptp => None,
            Timing::Stream { why } => Some(why),
        };
        assert_eq!(why(false, true, true, 60_000.0), None);
        assert_eq!(why(false, true, true, 1_000_000.0), None);
        assert_eq!(
            why(false, true, true, 1_000_001.0).as_deref(),
            Some("the PTP lock is too noisy (jitter 1.0 ms)")
        );
        assert_eq!(
            why(false, true, false, 0.0).as_deref(),
            Some("no PTP lock in 15 s")
        );
        assert_eq!(
            why(false, false, false, 0.0).as_deref(),
            Some("the stream names no PTP clock")
        );
        // Asked for, it wins over a good lock.
        assert_eq!(
            why(true, true, true, 60_000.0).as_deref(),
            Some("--stream-clock")
        );
    }

    #[test]
    fn recording_carries_on_after_the_stream_starts_again_elsewhere() {
        let mut reading = ReadCursor::default();
        // Nothing from before the stream's first packet.
        assert_eq!(reading.advance(Some(1480), Some(1000), 48_000), None);
        assert_eq!(reading.advance(Some(2000), Some(1480), 48_000), None);
        assert_eq!(
            reading.advance(Some(2480), Some(1960), 48_000),
            Some((1480, 480))
        );
        // The sender starts again with timestamps half the range away.
        let base = 1960u32.wrapping_sub(1 << 31).wrapping_add(7);
        assert_eq!(reading.advance(Some(base + 480), Some(base), 48_000), None);
        assert_eq!(
            reading.advance(Some(base + 960), Some(base + 480), 48_000),
            Some((base, 480))
        );
        // The same while still waiting for the first audio.
        let mut reading = ReadCursor::default();
        assert_eq!(reading.advance(Some(1480), Some(1000), 48_000), None);
        assert_eq!(reading.advance(Some(base + 480), Some(base), 48_000), None);
        assert_eq!(
            reading.advance(Some(base + 960), Some(base + 480), 48_000),
            Some((base, 480))
        );
    }

    #[test]
    fn receive_accepts_the_wifi_options() {
        let cli =
            Cli::try_parse_from(["paradiso", "receive", "x", "--stream-clock", "--hold-delay"]);
        match cli.map(|cli| cli.command) {
            Ok(Command::Receive {
                stream_clock,
                hold_delay,
                ..
            }) => assert!(stream_clock && hold_delay),
            _ => panic!("not parsed as receive"),
        }
        let cli = Cli::try_parse_from(["paradiso", "receive", "x"]);
        match cli.map(|cli| cli.command) {
            Ok(Command::Receive {
                stream_clock,
                hold_delay,
                ..
            }) => assert!(!stream_clock && !hold_delay),
            _ => panic!("not parsed as receive"),
        }
    }

    #[test]
    fn streams_from_one_machine_get_different_addresses() {
        let here = Ipv4Addr::new(192, 0, 2, 130);
        let a = default_group(here, "Paradiso test");
        let b = default_group(here, "AVIO input loop");
        assert_ne!(a, b);
        assert_eq!(a.octets()[..2], [239, 69]);
        // The same every run, so a subscription survives a restart.
        assert_eq!(a, default_group(here, "Paradiso test"));
        // And different on another machine sending the same name.
        assert_ne!(
            a,
            default_group(Ipv4Addr::new(192, 0, 2, 131), "Paradiso test")
        );
    }

    #[test]
    fn a_stream_keeps_its_session_identity_from_run_to_run() {
        // Found with Dante Controller: each run of one stream was listed as
        // another stream, because its session id was the time it started.
        let here = Ipv4Addr::new(192, 0, 2, 130);
        let id = session_id(here, "Paradiso test");
        assert_eq!(id, session_id(here, "Paradiso test"));
        assert_ne!(id, session_id(here, "Paradiso loop"));
        assert_ne!(
            id,
            session_id(Ipv4Addr::new(192, 0, 2, 131), "Paradiso test")
        );
        // A number any SDP reader takes: not zero, and within 32 bits.
        assert!(id != 0 && id <= u32::MAX as u64);
    }
}
