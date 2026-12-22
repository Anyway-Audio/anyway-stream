// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway analyze`: reads a capture file and prints what
//! `anyway-analyzer` measures of its audio streams and PTP, as text or
//! as one JSON object. Reads files only: nothing is sent or received.
//!
//! With `--live` it joins one stream as a receiver does (a socket; no
//! capture, no privilege), measures its packets as they come and prints
//! a rolling report: nothing is sent but the group's join.

use std::fs::File;
use std::io::{BufReader, Write as _};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyway_analyzer::live::{self, Leg, LiveAnalyzer, LiveOptions, LiveReport, Record, Stamp};
use anyway_analyzer::{read_capture, Analyzer, CaptureClock, Level, Options, Report};
use anyway_stream::net;
use anyway_stream::proto::rtp::RtpPacket;
use anyway_stream::proto::sdp::Sdp;
use clap::{Args, ValueEnum};

/// What the capture's timestamps are.
#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
pub enum ClockArg {
    /// Not known: RTP timestamps are held against PTP only when the
    /// capture holds a leader's Syncs
    Unknown,
    /// UTC (a system clock kept by NTP or PTP, as tcpdump stamps)
    Utc,
    /// PTP time (stamped by a PTP hardware clock)
    Ptp,
}

/// The arguments of `anyway analyze`.
#[derive(Args, Debug)]
pub struct AnalyzeArgs {
    /// The capture file: pcap or pcapng (tcpdump, Wireshark). With
    /// --live: a session description (an SDP file), or a stream's name
    /// as `anyway discover` shows it
    #[arg(value_name = "CAPTURE|SDP|NAME")]
    pub capture: PathBuf,
    /// Join one stream and measure it as it arrives, with no capture
    /// and no privilege. Says what it cannot see this way (PTP, VLAN,
    /// DSCP). Runs until Ctrl-C or --seconds
    #[arg(long)]
    pub live: bool,
    /// With --live: stop after this many seconds
    #[arg(long, value_name = "N", requires = "live")]
    pub seconds: Option<u64>,
    /// With --live: the length of a window of the rolling report, in
    /// seconds (2 at least)
    #[arg(long, value_name = "SECONDS", default_value_t = 10, requires = "live",
          value_parser = clap::value_parser!(u32).range(2..=3600))]
    pub window: u32,
    /// Print the report as one JSON object on standard output
    #[arg(long)]
    pub json: bool,
    /// A session description (an SDP file) to hold the streams against;
    /// may be given more than once. SAP announcements in the capture are
    /// read without it
    #[arg(long, value_name = "FILE")]
    pub sdp: Vec<PathBuf>,
    /// What the capture's timestamps are, for holding RTP timestamps
    /// against PTP time when the capture holds no PTP. With --live: what
    /// this machine's clock is (`utc` when NTP or PTP keeps it)
    #[arg(long, value_enum, default_value = "unknown")]
    pub capture_clock: ClockArg,
    /// PTP time less UTC in seconds, with --capture-clock utc
    #[arg(long, default_value_t = 37, value_name = "SECONDS")]
    pub utc_offset: i16,
    /// Exit with status 3 when the worst verdict is WARN and 4 when it
    /// is FAIL (as `anyway doctor` does), for scripts
    #[arg(long)]
    pub strict: bool,
}

fn options(args: &AnalyzeArgs, domain: Option<u8>) -> Options {
    let mut options = Options::default();
    options.capture_clock = match args.capture_clock {
        ClockArg::Unknown => CaptureClock::Unknown,
        ClockArg::Utc => CaptureClock::Utc,
        ClockArg::Ptp => CaptureClock::Ptp,
    };
    options.utc_offset_s = args.utc_offset;
    options.ptp_domain = domain;
    options
}

/// Reads the capture and the descriptions, and gives the report.
/// `domain` is the PTP domain to hold RTP timestamps against (`--domain`).
pub fn analyze(
    args: &AnalyzeArgs,
    domain: Option<u8>,
) -> Result<Report, Box<dyn std::error::Error>> {
    let options = options(args, domain);
    let mut analyzer = Analyzer::new(options);
    for path in &args.sdp {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let streams = analyzer
            .describe(&text)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if streams == 0 {
            return Err(format!("{}: describes no audio stream", path.display()).into());
        }
    }
    let file = File::open(&args.capture)
        .map_err(|e| format!("cannot open {}: {e}", args.capture.display()))?;
    read_capture(&mut analyzer, BufReader::new(file))
        .map_err(|e| format!("{}: {e}", args.capture.display()))?;
    Ok(analyzer.report())
}

/// Runs `anyway analyze`.
pub fn run(args: &AnalyzeArgs, domain: Option<u8>) -> Result<(), Box<dyn std::error::Error>> {
    let report = analyze(args, domain)?;
    if report.capture.cut_short {
        eprintln!(
            "warning: {} breaks off part way: the report is of the {} frames before the break",
            args.capture.display(),
            report.capture.frames
        );
    }
    let mut out = std::io::stdout().lock();
    if args.json {
        serde_json::to_writer(&mut out, &report)?;
        writeln!(out)?;
    } else {
        write!(out, "{report}")?;
    }
    out.flush()?;
    if args.strict {
        match report.worst {
            Level::Warn => std::process::exit(3),
            Level::Fail => std::process::exit(4),
            _ => {}
        }
    }
    Ok(())
}

/// Finds a stream by name on the network and gives its description.
pub type Find<'a> = &'a dyn Fn(&str) -> Result<String, Box<dyn std::error::Error>>;

/// What `--live` needs of the command around it.
pub struct Live<'a> {
    /// The interface to join the stream on.
    pub interface: Ipv4Addr,
    /// Set when the user asks to stop (Ctrl-C).
    pub stop: &'a AtomicBool,
    /// Finds a stream by name on the network and gives its description.
    pub find: Find<'a>,
}

/// The tap's size: 8 s of a stream of 1 ms packets, 1 s at 125 µs.
const TAP_RECORDS: usize = 8192;
/// How often the records are taken out and measured.
const POLL: Duration = Duration::from_millis(100);

fn print_live(report: &LiveReport, json: bool) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    if json {
        serde_json::to_writer(&mut out, report)?;
        writeln!(out)?;
    } else {
        writeln!(out, "{report}")?;
    }
    out.flush()
}

/// Runs `anyway analyze --live`: joins the stream, measures it until
/// asked to stop or `--seconds` have passed, printing the rolling report
/// at each whole window and once more at the end.
pub fn run_live(
    args: &AnalyzeArgs,
    domain: Option<u8>,
    live: &Live<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !args.sdp.is_empty() {
        return Err(
            "--sdp is for a capture file; with --live the description is the argument".into(),
        );
    }
    let text = if args.capture.is_file() {
        std::fs::read_to_string(&args.capture)
            .map_err(|e| format!("cannot read {}: {e}", args.capture.display()))?
    } else {
        (live.find)(&args.capture.to_string_lossy())?
    };
    let sdp = Sdp::parse(&text).map_err(|e| format!("{}: {e}", args.capture.display()))?;
    let streams = sdp.streams();
    let stream = streams
        .first()
        .ok_or_else(|| format!("{}: describes no audio stream", args.capture.display()))?;
    if streams.len() > 1 {
        eprintln!(
            "The description holds {} streams: the first is measured ({}:{}).",
            streams.len(),
            stream.destination,
            stream.port
        );
    }
    let sources: Vec<Ipv4Addr> = stream.source.into_iter().collect();
    let (socket, _) = net::open_receiver_from(
        stream.destination,
        stream.port,
        live.interface,
        true,
        &sources,
    )
    .map_err(|e| format!("cannot receive {}:{}: {e}", stream.destination, stream.port))?;
    let kernel_stamps = net::enable_rx_timestamps(&socket);
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    // Arrival times are on this machine's steady clock; one reading of
    // the wall clock at the start brings them to it.
    let wall_minus_local = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
        - net::local_now_ns();
    eprintln!(
        "Measuring {}:{} on {} ({}). Ctrl-C to stop.",
        stream.destination,
        stream.port,
        live.interface,
        if kernel_stamps {
            "arrival times from the kernel"
        } else {
            "arrival times taken by this program: the kernel gave none"
        }
    );

    let began = Instant::now();
    let over = |began: Instant| {
        live.stop.load(Ordering::Relaxed)
            || args
                .seconds
                .is_some_and(|s| began.elapsed() >= Duration::from_secs(s))
    };
    // The first packet says who sends.
    let mut buf = vec![0u8; 2048];
    let mut told = false;
    let (first, source) = loop {
        if over(began) {
            return Err(format!(
                "no RTP packet arrived for {}:{} on {}",
                stream.destination, stream.port, live.interface
            )
            .into());
        }
        match net::recv_timestamped_from(&socket, &mut buf) {
            Ok((received, from)) => {
                let Ok(packet) = RtpPacket::parse(&buf[..received.length.min(buf.len())]) else {
                    continue;
                };
                let source = from.map_or(stream.source.unwrap_or(stream.origin), |a| *a.ip());
                break (record(&received, &packet, wall_minus_local), source);
            }
            Err(e) if net::is_timeout(&e) || net::is_interrupted(&e) => {
                if !told && began.elapsed() > Duration::from_secs(5) {
                    told = true;
                    eprintln!(
                        "No packet yet. Is the stream running, and is this the interface it is on?"
                    );
                }
            }
            Err(e) => return Err(format!("receiving: {e}").into()),
        }
    };

    let (writer, reader) = live::tap(TAP_RECORDS);
    let leg = Leg {
        source: IpAddr::V4(source),
        destination: IpAddr::V4(stream.destination),
        port: stream.port,
    };
    let mut analyzer = LiveAnalyzer::new(
        reader,
        &[leg],
        Some(&text),
        LiveOptions {
            window_ns: i64::from(args.window) * 1_000_000_000,
            analyzer: options(args, domain),
        },
    )
    .map_err(|e| format!("{}: {e}", args.capture.display()))?;
    writer.push(&first);

    let done = Arc::new(AtomicBool::new(false));
    let other_sources = Arc::new(AtomicU64::new(0));
    let reading = {
        let (done, other_sources) = (done.clone(), other_sources.clone());
        std::thread::Builder::new()
            .name("analyze-live".into())
            .spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let Ok((received, from)) = net::recv_timestamped_from(&socket, &mut buf) else {
                        // A timeout, or a datagram that could not be
                        // read: the next one.
                        continue;
                    };
                    if from.is_some_and(|a| *a.ip() != source) {
                        other_sources.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if let Ok(packet) = RtpPacket::parse(&buf[..received.length.min(buf.len())]) {
                        writer.push(&record(&received, &packet, wall_minus_local));
                    }
                }
            })?
    };

    let mut windows = 0;
    while !over(began) {
        std::thread::sleep(POLL);
        analyzer.poll();
        let report = analyzer.report();
        let closed = report.totals.windows + report.totals.windows_discarded;
        if closed > windows {
            windows = closed;
            if args.json {
                print_live(&report, true)?;
            } else {
                let t = &report.totals;
                println!(
                    "window {closed}: {}; {} packets, {} lost, {} reordered so far; largest TS-DF {:.1} µs",
                    report.last_window.as_ref().map_or("not judged", |w| w.worst.word()),
                    t.packets,
                    t.lost,
                    t.reordered,
                    t.ts_df_max_ns as f64 / 1e3
                );
            }
        }
    }
    done.store(true, Ordering::Relaxed);
    let _ = reading.join();
    analyzer.poll();
    let report = analyzer.report();
    print_live(&report, args.json)?;
    let others = other_sources.load(Ordering::Relaxed);
    if others > 0 {
        eprintln!("{others} datagram(s) from other sources than {source} were left out.");
    }
    if args.strict {
        match report.totals.worst {
            Level::Warn => std::process::exit(3),
            Level::Fail => std::process::exit(4),
            _ => {}
        }
    }
    Ok(())
}

/// The record of one received packet, its arrival brought to the wall
/// clock.
fn record(received: &net::Received, packet: &RtpPacket<'_>, wall_minus_local: i64) -> Record {
    Record {
        arrival_ns: received.arrival_ns.saturating_add(wall_minus_local),
        stamp: if received.kernel_stamped {
            Stamp::Kernel
        } else {
            Stamp::User
        },
        leg: 0,
        sequence: packet.header.sequence,
        timestamp: packet.header.timestamp,
        ssrc: packet.header.ssrc,
        payload_type: packet.header.payload_type,
        marker: packet.header.marker,
        payload_len: packet.payload.len().min(usize::from(u16::MAX)) as u16,
        payload_hash: live::payload_hash(packet.payload),
        // The receiving socket is not asked for them: see the report's
        // "not seen".
        dscp: None,
        ttl: None,
        // This machine's wall clock: `--capture-clock` says what it is.
        on_ptp: false,
    }
}
