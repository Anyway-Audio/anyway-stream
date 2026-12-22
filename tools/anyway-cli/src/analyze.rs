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

use anyway_analyzer::live::{self, LiveAnalyzer, LiveLeg, LiveOptions, LiveReport, Record, Stamp};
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
    /// and no privilege. Says what it cannot see this way: PTP and
    /// VLAN tags; DSCP and the time to live, because this command does
    /// not ask its socket for them; and it measures one leg only (of a
    /// description of two legs, the first). Runs until Ctrl-C or
    /// --seconds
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
    /// Exit with a status that says the worst verdict, for scripts
    ///
    /// The statuses with --strict (3 and 4 as `anyway doctor` gives them):
    ///
    ///   0  nothing warned or failed (with --live: and at least one
    ///      whole window was judged)
    ///   3  the worst verdict is WARN
    ///   4  a verdict is FAIL (with --live: also when the stream stopped,
    ///      or a window had no packet)
    ///   5  nothing was judged, which is not a pass and not a warning
    ///      (--live only: no whole window was judged, because the run
    ///      was shorter than a window or this program fell behind in
    ///      every one)
    ///
    /// Without --strict the status is 0 whenever the report was printed.
    #[arg(long, verbatim_doc_comment)]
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

/// Puts this command's own words in the report's list of what was not
/// seen: the library cannot know why no record carried DSCP or the
/// time to live, and this command does.
fn own_words(report: &mut LiveReport, described: usize) {
    for line in &mut report.not_seen {
        if line.starts_with("DSCP:") {
            *line = "DSCP: this command does not ask its socket for it. A capture shows it."
                .to_string();
        } else if line.starts_with("The time to live:") {
            *line =
                "The time to live: this command does not ask its socket for it. A capture shows it."
                    .to_string();
        }
    }
    report.not_seen.push(match described {
        0 | 1 => "One leg only: this command measures one stream on one leg. The second leg of a redundant pair (ST 2022-7), and what the two together lose, are not seen.".to_string(),
        n => format!("One leg only: the description holds {n} streams and the first is measured. The others, and what the legs of a redundant pair (ST 2022-7) lose together, are not seen."),
    });
}

/// The line printed when a window closes: its own word, which is "not
/// judged" for a window that was not, with the reason.
fn window_line(report: &LiveReport) -> Option<String> {
    let closed = report.last_closed.as_ref()?;
    let t = &report.totals;
    let so_far = format!(
        "{} packets, {} lost, {} reordered so far; largest TS-DF {:.1} µs",
        t.packets,
        t.lost,
        t.reordered,
        t.ts_df_max_ns as f64 / 1e3
    );
    let mut line = match closed.judged {
        true => format!(
            "window {}: {}; {} lost in it; {so_far}",
            closed.number,
            closed.worst.word().trim(),
            closed.lost
        ),
        false => format!("window {}: not judged; {so_far}", closed.number),
    };
    if !closed.why.is_empty() {
        line.push_str(". ");
        line.push_str(&closed.why);
    }
    Some(line)
}

/// The status `--strict` ends with: 4 for a failure (a verdict of any
/// window, or a stream that stopped), 3 for a warning, and 5 when no
/// whole window was judged, which is neither a pass nor a warning: a
/// script that watches a stream must be able to tell the two.
fn strict_status(report: &LiveReport) -> i32 {
    match report.totals.worst {
        Level::Fail => 4,
        Level::Warn => 3,
        _ if report.totals.windows == 0 => 5,
        _ => 0,
    }
}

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
    let leg = LiveLeg {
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

    // The windows run on this program's steady clock, so they close
    // whether packets come or not.
    let now = |began: Instant| began.elapsed().as_nanos().min(i64::MAX as u128) as i64;
    let described = streams.len();
    let mut windows = 0;
    let mut silent = false;
    while !over(began) {
        std::thread::sleep(POLL);
        analyzer.poll(now(began));
        let mut report = analyzer.report();
        own_words(&mut report, described);
        // The stream stopping, and coming back, are said at once and
        // not at the window's end.
        let leg = &report.legs[0];
        if (leg.verdict.level == Level::Fail) != silent {
            silent = !silent;
            match silent {
                true => eprintln!(
                    "No packet for {:.1} s: the stream has stopped, or no longer reaches this machine.",
                    leg.silent_ns.unwrap_or(0) as f64 / 1e9
                ),
                false => eprintln!("Packets are coming again."),
            }
        }
        let closed = report.last_closed.as_ref().map_or(0, |c| c.number);
        if closed > windows {
            windows = closed;
            if args.json {
                print_live(&report, true)?;
            } else if let Some(line) = window_line(&report) {
                println!("{line}");
            }
        }
    }
    done.store(true, Ordering::Relaxed);
    let _ = reading.join();
    analyzer.poll(now(began));
    let mut report = analyzer.report();
    own_words(&mut report, described);
    print_live(&report, args.json)?;
    if report.totals.windows == 0 {
        eprintln!(
            "No whole window was judged ({} not judged; a window is {} s): the figures above are of part of a window, and are not a pass.",
            report.totals.windows_discarded, args.window
        );
    }
    let others = other_sources.load(Ordering::Relaxed);
    if others > 0 {
        eprintln!("{others} datagram(s) from other sources than {source} were left out.");
    }
    if args.strict {
        match strict_status(&report) {
            0 => {}
            status => std::process::exit(status),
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

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    fn leg() -> LiveLeg {
        LiveLeg {
            source: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
            destination: IpAddr::V4(Ipv4Addr::new(239, 69, 1, 1)),
            port: 5004,
        }
    }

    /// A 1 ms stream of 48 kHz for `ms` milliseconds through a tap of
    /// `tap` records, polled every 50 ms but in `away`; the line of
    /// each window as it closed, and the last report.
    fn measured(
        tap: usize,
        ms: std::ops::Range<u32>,
        until: u32,
        away: std::ops::Range<u32>,
    ) -> (Vec<String>, LiveReport) {
        let (writer, reader) = live::tap(tap);
        let mut analyzer = LiveAnalyzer::new(
            reader,
            &[leg()],
            None,
            LiveOptions {
                window_ns: 2000 * MS,
                analyzer: Options::default(),
            },
        )
        .unwrap();
        let (mut lines, mut printed) = (Vec::new(), 0);
        for n in 0..until {
            if ms.contains(&n) {
                writer.push(&Record {
                    arrival_ns: i64::from(n) * MS,
                    stamp: Stamp::Kernel,
                    leg: 0,
                    sequence: n as u16,
                    timestamp: n * 48,
                    ssrc: 7,
                    payload_type: 97,
                    marker: false,
                    payload_len: 288,
                    payload_hash: n,
                    dscp: None,
                    ttl: None,
                    on_ptp: false,
                });
            }
            if n % 50 == 49 && !away.contains(&n) {
                analyzer.poll(i64::from(n + 1) * MS);
                let report = analyzer.report();
                let closed = report.last_closed.as_ref().map_or(0, |c| c.number);
                if closed > printed {
                    printed = closed;
                    lines.push(window_line(&report).unwrap());
                }
            }
        }
        (lines, analyzer.report())
    }

    #[test]
    fn a_window_not_judged_prints_that_and_not_the_word_of_the_one_before() {
        // This program is away from 2.7 s to 3.7 s: the tap of 256
        // records overflows in the second window.
        let (lines, report) = measured(256, 0..9000, 9000, 2700..3700);
        assert_eq!(report.totals.windows_discarded, 1);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].starts_with("window 1: info;"), "{lines:?}");
        assert!(lines[1].starts_with("window 2: not judged;"), "{lines:?}");
        assert!(lines[1].contains("the tap dropped records"), "{lines:?}");
        assert!(lines[2].starts_with("window 3: info;"), "{lines:?}");
        assert_eq!(strict_status(&report), 0);
    }

    #[test]
    fn strict_is_not_satisfied_by_nothing_judged_or_by_a_stream_that_stopped() {
        // Less than a window.
        let (lines, report) = measured(8192, 0..1500, 1500, 0..0);
        assert!(lines.is_empty());
        assert_eq!(report.totals.windows, 0);
        assert_eq!(strict_status(&report), 5);
        // The only window that closed was not judged.
        let (lines, report) = measured(256, 0..2600, 2600, 500..1500);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("window 1: not judged;"), "{lines:?}");
        assert_eq!(
            (report.totals.windows, report.totals.windows_discarded),
            (0, 1)
        );
        assert_eq!(strict_status(&report), 5);
        // The stream stops after 3 s.
        let (lines, report) = measured(8192, 0..3000, 9000, 0..0);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].starts_with("window 1: info;"), "{lines:?}");
        assert!(lines[1].starts_with("window 2: FAIL;"), "{lines:?}");
        assert!(
            lines[1].contains("no packet came on leg 1 for the last 1.1 s of it"),
            "{lines:?}"
        );
        assert!(lines[3].starts_with("window 4: FAIL;"), "{lines:?}");
        assert!(
            lines[3].contains("no packet came on leg 1 in it"),
            "{lines:?}"
        );
        assert_eq!(strict_status(&report), 4);
        // A good stream, with windows judged.
        let (_, report) = measured(8192, 0..7000, 7000, 0..0);
        assert_eq!(strict_status(&report), 0);
    }

    #[test]
    fn what_this_command_does_not_ask_for_is_said_in_its_own_words() {
        let (_, mut report) = measured(8192, 0..500, 500, 0..0);
        own_words(&mut report, 2);
        let said = report.not_seen.join("\n");
        assert_eq!(said.matches("does not ask its socket").count(), 2, "{said}");
        assert!(!said.contains("no record carried it"), "{said}");
        assert!(
            said.contains("One leg only: the description holds 2 streams"),
            "{said}"
        );
        let (_, mut report) = measured(8192, 0..500, 500, 0..0);
        own_words(&mut report, 1);
        assert!(report
            .not_seen
            .join("\n")
            .contains("One leg only: this command"));
    }
}
