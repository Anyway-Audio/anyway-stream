//! `paradiso`: discover streams, check the PTP clock, receive to a WAV file,
//! and send a test tone.

mod wav;

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::{Parser, Subcommand};
use paradiso::clock::{ClockModel, MediaClock};
use paradiso::discovery::{Directory, Event};
use paradiso::follower::{LockState, Status};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::pcm::Encoding;
use paradiso::proto::sap;
use paradiso::proto::sdp::{RefClock, Sdp, StreamInfo};
use paradiso::ptp_service::PtpService;
use paradiso::receiver::{Receiver, ReceiverConfig};
use paradiso::sender::Packetizer;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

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
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the network interfaces that can be used
    Interfaces,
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
        /// Record to this 24-bit WAV file
        #[arg(long)]
        wav: Option<PathBuf>,
        /// Stop after this long (default: until Ctrl-C)
        #[arg(long)]
        seconds: Option<u64>,
        /// Delay from a sample's timestamp to its playout
        #[arg(long, default_value_t = 10.0)]
        link_offset_ms: f64,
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
    match cli.command {
        Command::Interfaces => Ok(()),
        Command::Discover { seconds } => discover(interface, seconds),
        Command::Ptp { seconds } => ptp(interface, cli.domain, seconds),
        Command::Receive {
            stream,
            sdp,
            wav,
            seconds,
            link_offset_ms,
        } => receive(
            interface,
            cli.domain,
            stream,
            sdp,
            wav,
            seconds,
            link_offset_ms,
        ),
        Command::Send {
            name,
            dest,
            port,
            channels,
            tone,
            level,
            free_run,
            seconds,
        } => {
            let tone = Tone {
                frequency: tone,
                level_db: level,
            };
            send(
                interface, cli.domain, name, dest, port, channels, tone, free_run, seconds,
            )
        }
    }
}

fn deadline(seconds: Option<u64>) -> i64 {
    seconds.map_or(i64::MAX, |s| local_now_ns() + s as i64 * 1_000_000_000)
}

fn ptp_line(status: &Status) -> String {
    let grandmaster = status
        .grandmaster
        .map(|g| g.to_string())
        .unwrap_or_default();
    match status.state {
        LockState::NoMaster => "PTP no master".to_string(),
        LockState::Locking => {
            format!("PTP locking to {grandmaster} ({} syncs)", status.sync_count)
        }
        LockState::Locked => format!(
            "PTP locked {grandmaster}  delay {:.1} µs  jitter {:.1} µs  drift {:+.2} ppm",
            status.path_delay_ns.unwrap_or(0) as f64 / 1e3,
            status.jitter_ns / 1e3,
            status.drift_ppm,
        ),
    }
}

/// Waits for the PTP clock to lock, reporting progress.
fn wait_for_lock(ptp: &PtpService, seconds: u64) -> Option<ClockModel> {
    let give_up = local_now_ns() + seconds as i64 * 1_000_000_000;
    let mut last = String::new();
    while !stopped() && local_now_ns() < give_up {
        if let Some(model) = ptp.clock() {
            eprintln!("{}", ptp_line(&ptp.status()));
            return Some(model);
        }
        let status = ptp.status();
        let line = match status.state {
            LockState::NoMaster => "PTP: waiting for a master...".to_string(),
            _ => format!(
                "PTP: locking to {}...",
                status.grandmaster.unwrap_or_default()
            ),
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

fn discover(interface: Ipv4Addr, seconds: u64) -> Result<()> {
    let socket = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)?;
    eprintln!("Listening for announcements for {seconds} s...");
    let mut directory = Directory::new();
    let mut buf = [0u8; 4096];
    let until = deadline(Some(seconds));
    while !stopped() && local_now_ns() < until {
        match socket.recv_from(&mut buf) {
            Ok((length, _)) => match directory.handle_packet(&buf[..length], local_now_ns()) {
                Some(Event::Added(session)) => {
                    for stream in &session.streams {
                        println!("+ {stream}  from {}", session.origin);
                    }
                }
                Some(Event::Removed(session)) => println!("- \"{}\" withdrawn", session.name()),
                None => {}
            },
            Err(error) if net::is_timeout(&error) => {}
            Err(error) => return Err(error.into()),
        }
    }
    eprintln!("{} session(s) announced.", directory.sessions().len());
    Ok(())
}

/// Listens for announcements until one names a stream containing `text`.
fn find_stream(interface: Ipv4Addr, text: &str) -> Result<StreamInfo> {
    let socket = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)?;
    eprintln!("Looking for a stream named like \"{text}\" (up to 35 s)...");
    let mut directory = Directory::new();
    let mut buf = [0u8; 4096];
    let until = deadline(Some(35));
    while !stopped() && local_now_ns() < until {
        if let Ok((length, _)) = socket.recv_from(&mut buf) {
            directory.handle_packet(&buf[..length], local_now_ns());
            if let Some(stream) = directory.find(text) {
                return Ok(stream.clone());
            }
        }
    }
    let heard: Vec<&str> = directory.sessions().iter().map(|s| s.name()).collect();
    Err(format!("no stream named like \"{text}\" was announced; heard: {heard:?}").into())
}

// --------------------------------------------------------------------- ptp

fn ptp(interface: Ipv4Addr, domain: u8, seconds: Option<u64>) -> Result<()> {
    let service = PtpService::start(interface, domain)?;
    eprintln!("Following PTP domain {domain}...");
    let until = deadline(seconds);
    while !stopped() && local_now_ns() < until {
        std::thread::sleep(Duration::from_secs(1));
        let status = service.status();
        println!("{}", ptp_line(&status));
        if let (LockState::Locking, Some(a)) = (status.state, status.announce) {
            println!(
                "  grandmaster priority {}/{} class {} accuracy 0x{:02x} steps {}",
                a.priority1, a.priority2, a.clock_class, a.clock_accuracy, a.steps_removed
            );
        }
    }
    Ok(())
}

// ----------------------------------------------------------------- receive

fn receive(
    interface: Ipv4Addr,
    domain: u8,
    name: Option<String>,
    sdp_path: Option<PathBuf>,
    wav_path: Option<PathBuf>,
    seconds: Option<u64>,
    link_offset_ms: f64,
) -> Result<()> {
    let stream = match (sdp_path, name) {
        (Some(path), _) => Sdp::parse(&std::fs::read_to_string(&path)?)?
            .streams()
            .into_iter()
            .next()
            .ok_or("the SDP file describes no L16 or L24 audio stream")?,
        (None, Some(name)) => find_stream(interface, &name)?,
        (None, None) => return Err("name a stream, or give --sdp <file>".into()),
    };
    eprintln!("Receiving {stream}");

    let rate = stream.sample_rate;
    let channels = stream.channels as usize;
    let media = MediaClock {
        sample_rate: rate,
        offset: stream.media_clock_offset.unwrap_or(0),
    };
    let link_offset = (link_offset_ms * rate as f64 / 1000.0).round() as u32;
    let frames_to_ms = |frames: f64| frames * 1000.0 / rate as f64;

    // The stream's timestamps mean something only against the clock it
    // names. Without that clock, play out relative to arrival instead.
    let ptp = match &stream.ref_clock {
        RefClock::Ptp {
            domain: stream_domain,
            ..
        } => Some(Arc::new(PtpService::start(interface, *stream_domain)?)),
        RefClock::PtpTraceable => Some(Arc::new(PtpService::start(interface, domain)?)),
        _ => None,
    };
    if let Some(ptp) = &ptp {
        if wait_for_lock(ptp, 15).is_none() {
            eprintln!("No PTP lock; playing out relative to packet arrival instead.");
        } else if let RefClock::Ptp { grandmaster, .. } = &stream.ref_clock {
            if ptp.status().grandmaster != Some(*grandmaster) {
                eprintln!(
                    "warning: the stream is timed by grandmaster {grandmaster}, \
                     but this network's grandmaster is {}",
                    ptp.status().grandmaster.unwrap_or_default()
                );
            }
        }
    } else {
        eprintln!("The stream names no PTP clock; playing out relative to packet arrival.");
    }

    let receiver = Arc::new(Mutex::new(Receiver::new(ReceiverConfig {
        payload_type: stream.payload_type,
        encoding: stream.encoding,
        channels,
        sample_rate: rate,
        capacity_frames: (rate as usize / 2).max(link_offset as usize * 2),
    })));

    let socket = net::open_receiver(stream.destination, stream.port, interface, true)?;
    {
        let receiver = receiver.clone();
        let ptp = ptp.clone();
        std::thread::Builder::new()
            .name("rtp-receive".into())
            .spawn(move || {
                let mut buf = [0u8; 2048];
                while !stopped() {
                    if let Ok((length, _)) = socket.recv_from(&mut buf) {
                        let arrival = local_now_ns();
                        let arrival_timestamp = ptp
                            .as_ref()
                            .and_then(|p| p.clock())
                            .map(|model| media.timestamp_at(model.ptp_ns(arrival)));
                        let _ = receiver.lock().unwrap().push(
                            &buf[..length],
                            arrival,
                            arrival_timestamp,
                        );
                    }
                }
            })?;
    }

    let mut wav = match &wav_path {
        Some(path) => Some(wav::WavWriter::create(path, stream.channels, rate)?),
        None => None,
    };

    let until = deadline(seconds);
    let mut cursor: Option<u32> = None;
    let mut audio = Vec::new();
    let mut peak = 0f32;
    let mut frames_written = 0u64;
    let mut last = receiver.lock().unwrap().stats();
    let mut next_report = local_now_ns() + 1_000_000_000;

    while !stopped() && local_now_ns() < until {
        std::thread::sleep(Duration::from_millis(5));
        let now = local_now_ns();
        let model = ptp.as_ref().and_then(|p| p.clock());

        let target = match model {
            Some(model) => Some(
                media
                    .timestamp_at(model.ptp_ns(now))
                    .wrapping_sub(link_offset),
            ),
            None => receiver
                .lock()
                .unwrap()
                .head()
                .map(|head| head.wrapping_sub(link_offset)),
        };
        if let Some(target) = target {
            let from = cursor.unwrap_or(target);
            let frames = target.wrapping_sub(from) as i32;
            if frames < 0 || frames > rate as i32 {
                cursor = Some(target); // the clock or the stream jumped
            } else if frames > 0 {
                audio.resize(frames as usize * channels, 0.0);
                receiver.lock().unwrap().read(from, &mut audio);
                peak = audio.iter().fold(peak, |p, s| p.max(s.abs()));
                if let Some(wav) = &mut wav {
                    wav.write(&audio)?;
                }
                frames_written += frames as u64;
                cursor = Some(target);
            } else {
                cursor = Some(from);
            }
        }

        if now >= next_report {
            next_report += 1_000_000_000;
            let (stats, transit) = {
                let mut receiver = receiver.lock().unwrap();
                (receiver.stats(), receiver.take_transit())
            };
            let clock = match (&ptp, model) {
                (Some(ptp), Some(_)) => {
                    format!("PTP locked, jitter {:.0} µs", ptp.status().jitter_ns / 1e3)
                }
                (Some(_), None) => "PTP unlocked".to_string(),
                (None, _) => "arrival-timed".to_string(),
            };
            let transit = match transit {
                Some((low, high)) => format!(
                    "{:.2} to {:.2} ms",
                    frames_to_ms(low as f64),
                    frames_to_ms(high as f64)
                ),
                None => "n/a".to_string(),
            };
            let level = if peak > 0.0 {
                format!("{:.1} dBFS", 20.0 * peak.log10())
            } else {
                "silent".to_string()
            };
            println!(
                "{clock} | {} pkt/s  lost {}  late {}  reordered {} | arrival jitter {:.3} ms | \
                 transit {transit} | gaps {:.1} ms | peak {level}",
                stats.packets - last.packets,
                stats.lost,
                stats.too_late,
                stats.reordered,
                stats.jitter_ns / 1e6,
                frames_to_ms((stats.underrun_frames - last.underrun_frames) as f64),
            );
            last = stats;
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
    if let Some(wav) = wav {
        wav.finish()?;
    }
    Ok(())
}

// -------------------------------------------------------------------- send

struct Tone {
    frequency: f64,
    level_db: f64,
}

#[allow(clippy::too_many_arguments)]
fn send(
    interface: Ipv4Addr,
    domain: u8,
    name: String,
    dest: Option<Ipv4Addr>,
    port: u16,
    channels: u16,
    tone: Tone,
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
        Some(PtpService::start(interface, domain)?)
    };
    let (mut model, ref_clock) = match &ptp {
        Some(ptp) => {
            let model = wait_for_lock(ptp, 15).ok_or(
                "no PTP master on this network; AES67 receivers need one. \
                 To send anyway, timed by this machine's clock, add --free-run",
            )?;
            let grandmaster = ptp.status().grandmaster.unwrap_or_default();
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

    let octets = interface.octets();
    let destination = dest.unwrap_or(Ipv4Addr::new(239, 69, octets[2], octets[3]));
    if !destination.is_multicast() {
        return Err(format!("{destination} is not a multicast address").into());
    }
    let session = net::system_tai_ns() as u64 / 1_000_000_000;
    let stream = StreamInfo {
        name,
        origin: interface,
        session_id: session,
        session_version: session,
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
    let sdp = stream.to_sdp();
    let sap_hash = sap::id_hash(&sdp);
    let sap_to = SocketAddrV4::new(sap::MULTICAST, sap::PORT);
    let sap_socket = net::open_sender(interface, stream.ttl as u32, 0)?;
    eprintln!("Sending {stream}");

    let media = MediaClock {
        sample_rate: RATE,
        offset: 0,
    };
    let socket = net::open_sender(interface, stream.ttl as u32, net::DSCP_MEDIA)?;
    let to = SocketAddrV4::new(destination, port);
    let seed = local_now_ns() as u64 ^ session;
    let mut packetizer = Packetizer::new(
        stream.payload_type,
        stream.encoding,
        channels as usize,
        seed as u32,
        (seed >> 32) as u16,
    );

    let amplitude = 10f64.powf(tone.level_db / 20.0);
    let phase_step = std::f64::consts::TAU * tone.frequency / RATE as f64;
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
        worst_late = worst_late.max(local_now_ns() - due);

        for frame_samples in samples.chunks_exact_mut(channels as usize) {
            frame_samples.fill((amplitude * phase.sin()) as f32);
            phase = (phase + phase_step) % std::f64::consts::TAU;
        }
        packetizer.packet(media.timestamp(frame), &samples, &mut packet);
        if socket.send_to(&packet, to).is_ok() {
            sent += 1;
        }
        frame += FRAMES;

        let now = local_now_ns();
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
            println!(
                "{clock} | {sent} packets sent | worst send lateness {:.2} ms | resyncs {resyncs}",
                worst_late as f64 / 1e6
            );
            worst_late = 0;
        }
    }

    // Tell receivers the stream is gone rather than leaving them to time out.
    let _ = sap_socket.send_to(
        &sap::write(true, sap_hash, interface, &stream.origin_line()),
        sap_to,
    );
    eprintln!("Stopped after {sent} packets; announcement withdrawn.");
    Ok(())
}
