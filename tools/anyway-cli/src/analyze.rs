// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway analyze`: reads a capture file and prints what
//! `anyway-analyzer` measures of its audio streams and PTP, as text or
//! as one JSON object. Reads files only: nothing is sent or received.

use std::fs::File;
use std::io::{BufReader, Write as _};
use std::path::PathBuf;

use anyway_analyzer::{read_capture, Analyzer, CaptureClock, Level, Options, Report};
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
    /// The capture file: pcap or pcapng (tcpdump, Wireshark)
    pub capture: PathBuf,
    /// Print the report as one JSON object on standard output
    #[arg(long)]
    pub json: bool,
    /// A session description (an SDP file) to hold the streams against;
    /// may be given more than once. SAP announcements in the capture are
    /// read without it
    #[arg(long, value_name = "FILE")]
    pub sdp: Vec<PathBuf>,
    /// What the capture's timestamps are, for holding RTP timestamps
    /// against PTP time when the capture holds no PTP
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

/// Reads the capture and the descriptions, and gives the report.
/// `domain` is the PTP domain to hold RTP timestamps against (`--domain`).
pub fn analyze(
    args: &AnalyzeArgs,
    domain: Option<u8>,
) -> Result<Report, Box<dyn std::error::Error>> {
    let mut options = Options::default();
    options.capture_clock = match args.capture_clock {
        ClockArg::Unknown => CaptureClock::Unknown,
        ClockArg::Utc => CaptureClock::Utc,
        ClockArg::Ptp => CaptureClock::Ptp,
    };
    options.utc_offset_s = args.utc_offset;
    options.ptp_domain = domain;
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
