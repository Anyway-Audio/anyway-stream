// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway record`: many channels of several streams to disk, as tracks
//! that lie beside each other sample for sample.
//!
//! - [`find`]: the streams that are asked for;
//! - [`mod@line`]: the one time all tracks lie on;
//! - [`track`]: a stream, brought to its place on it;
//! - [`disk`]: the files, written and kept safe by threads of their own;
//! - [`wav`] and [`names`]: what is in the files, and what they are called.

mod disk;
mod find;
mod line;
mod names;
#[cfg(test)]
mod tests;
mod track;
mod wav;

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyway_stream::anchor::ReceiveEvent;
use anyway_stream::browse::Lookup;
use anyway_stream::clock::ClockSource;
use anyway_stream::net::local_now_ns;
use anyway_stream::proto::sdp::{RefClock, Sdp};
use anyway_stream::proto::text::shown;
use anyway_stream::ptp_condition::Purpose;
use anyway_stream::ptp_service::{PtpOptions, PtpService};
use anyway_stream::receive_session::{
    OnSyncFailure, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiveTarget, RedundancyOptions,
    Timing,
};

use self::disk::{Disk, Message, StreamFiles};
use self::find::Found;
use self::line::Line;
use self::track::{Now, Track};
use self::wav::Shape;
use crate::lines::{say, Lines};
use crate::{ptp_status, redundant, OnOff, PtpNarration, Result};

/// Everything was recorded, but not without gaps, or not all of it.
const INCOMPLETE: i32 = 3;
/// How long the start waits for streams that are not heard yet.
const START_NS: i64 = 3_000_000_000;
/// Audio kept in memory while the disk is busy: this many seconds of all
/// tracks, and at most this many octets.
const QUEUE_SECONDS: u64 = 10;
const MOST_QUEUED: u64 = 256 << 20;
/// The name of the list beside the tracks.
const LIST: &str = "recording.txt";
/// Room for less than this many seconds is said, once each.
const LITTLE_ROOM: [f64; 3] = [1800.0, 600.0, 120.0];

#[derive(clap::Args)]
pub(crate) struct Args {
    /// The folder to record into, made if it is not there. If something is
    /// in it already, the recording goes into a new folder inside it
    /// (take-2, take-3 and so on): nothing is ever overwritten
    dir: PathBuf,
    /// The streams: a part of an announced name, an SDP file, an address a
    /// stream is sent to (with :PORT if need be), or an rtsp:// address
    #[arg(required_unless_present = "all", value_name = "STREAM")]
    streams: Vec<String>,
    /// Record every stream that is announced (as well as those named)
    #[arg(long)]
    all: bool,
    /// How long to look for the streams, in seconds. With --all the
    /// recording begins only after that; devices repeat their announcements
    /// about every 30 s
    #[arg(long, value_name = "SECONDS", default_value_t = 35)]
    look: u64,
    /// One WAV file for each stream, with all its channels, instead of one
    /// for each channel
    #[arg(long)]
    file_per_stream: bool,
    /// Stop after recording this many seconds (default: until Ctrl-C)
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=31_536_000))]
    seconds: Option<u64>,
    /// Ignore PTP: every stream is put into its place by when its packets
    /// come, which lines them up to a millisecond or so, not to the sample
    #[arg(long)]
    stream_clock: bool,
    /// For streams sent twice (SMPTE ST 2022-7): the interface the second
    /// path comes in on. Without it both are received on --interface
    #[arg(long, value_name = "ADDR")]
    secondary_interface: Option<Ipv4Addr>,
    /// For streams sent twice: receive the first path alone
    #[arg(long, conflicts_with = "secondary_interface")]
    primary_only: bool,
    /// For streams sent twice: how far apart the paths may be: a, 10 ms; b,
    /// 50 ms
    #[arg(long, value_name = "CLASS", default_value = "a", value_parser = ["a", "b", "d"])]
    redundancy_class: String,
    /// Tell the sender of a unicast stream every 5 s or so that it is
    /// received (RTCP receiver reports). off: tell it nothing
    #[arg(long, value_enum, default_value_t = OnOff::On)]
    rtcp: OnOff,
}

impl Args {
    pub(crate) fn stream_clock(&self) -> bool {
        self.stream_clock
    }
}

/// Records; the exit status: 0, or 3 when something is missing.
pub(crate) fn run(
    args: Args,
    interface: Ipv4Addr,
    options: PtpOptions,
    lookup: &Lookup,
) -> Result<i32> {
    let found = find::find(interface, &args.streams, args.all, args.look, lookup)?;
    if crate::stopped() {
        return Err("stopped before the recording began".into());
    }
    let (domain, ptp) = common_clock(&found, interface, options, args.stream_clock)?;
    let _reporter = ptp
        .as_ref()
        .map(|ptp| ptp_status::Reporter::start("record", Purpose::Audio, ptp));
    if let Some(ptp) = &ptp {
        // (Not locked by then, it may be when a session is opened: each says below what it
        // goes by.)
        crate::wait_for_lock(ptp, 15);
    }
    if crate::stopped() {
        return Err("stopped before the recording began".into());
    }

    let mut tracks = Vec::new();
    for (index, found) in found.iter().enumerate() {
        let common = ptp.as_ref().filter(|_| named_domain(found, domain));
        let session = open(found, interface, &args, common.cloned())?;
        if let Timing::Stream { why } = session.timing() {
            let allowed = crate::SYNC_FALLBACK.load(Ordering::Relaxed);
            if let Some(refused) = crate::fallback_refused(why, allowed) {
                return Err(refused.into());
            }
        }
        tracks.push(Track::new(
            index,
            shown(&found.stream.name).to_string(),
            &found.stream,
            args.file_per_stream,
            session,
        ));
    }
    let common = tracks.iter().filter(|track| track.common()).count();
    for line in clock_lines(&tracks, common, &found, domain) {
        say!("{line}");
    }
    let clock = ptp
        .clone()
        .filter(|_| common > 0)
        .map(|ptp| ptp as Arc<dyn ClockSource>);
    let line = Line::new(clock, tracks.iter().map(|track| track.rate));

    let dir = folder(&args.dir)?;
    let mut lines = Lines::start()?;
    let mut narration = PtpNarration::default();
    let mut ptp_events = 0;
    if let Some(ptp) = &ptp {
        ptp.events(&mut ptp_events);
    }
    let outcome = record(
        tracks,
        line,
        &dir,
        args.file_per_stream,
        args.seconds,
        &crate::stopped,
        &mut |said| match said {
            Said::Event(line) => lines.say(format!("record: {line}.")),
            Said::Status(line) => lines.status(line, false),
            Said::Second => {
                for timed in ptp.iter().flat_map(|ptp| ptp.events(&mut ptp_events)) {
                    let link = ptp.as_ref().map(|ptp| ptp.link());
                    let line = link.and_then(|link| narration.event(&timed.event, link));
                    if let Some(line) = line {
                        lines.say(line);
                    }
                }
            }
        },
    );
    lines.finish();
    Ok(if outcome? { 0 } else { INCOMPLETE })
}

/// The PTP domain a stream names.
fn domain_of(found: &Found) -> Option<Option<u8>> {
    if !found.described.media_clock.follows_reference() {
        return None;
    }
    match &found.stream.ref_clock {
        RefClock::Ptp { domain, .. } => Some(Some(*domain)),
        RefClock::PtpTraceable => Some(None),
        _ => None,
    }
}

fn named_domain(found: &Found, domain: u8) -> bool {
    domain_of(found).is_some_and(|named| named.is_none_or(|named| named == domain))
}

/// The clock most of the streams name, followed on the interface.
fn common_clock(
    found: &[Found],
    interface: Ipv4Addr,
    mut options: PtpOptions,
    stream_clock: bool,
) -> Result<(u8, Option<Arc<PtpService>>)> {
    let named: Vec<Option<u8>> = found.iter().filter_map(domain_of).collect();
    let count = |domain: u8| named.iter().filter(|n| **n == Some(domain)).count();
    // The first of those named most often.
    let most = named.iter().flatten().rev().max_by_key(|d| count(**d));
    options.domain = most.copied().unwrap_or(options.domain);
    let domain = options.domain;
    if stream_clock || named.is_empty() {
        return Ok((domain, None));
    }
    let ptp = crate::start_ptp(interface, options)?;
    Ok((domain, Some(Arc::new(ptp))))
}

/// What there is to say of how the streams are timed.
fn clock_lines(tracks: &[Track], common: usize, found: &[Found], domain: u8) -> Vec<String> {
    let mut lines = Vec::new();
    let apart: Vec<String> = tracks
        .iter()
        .filter(|track| !track.common())
        .map(|track| format!("\"{}\"", track.name))
        .collect();
    if common > 1 {
        lines.push(format!(
            "{common} streams have the common clock (PTP domain {domain}): their tracks line up \
             to the sample."
        ));
    }
    if !apart.is_empty() && tracks.len() > 1 {
        lines.push(format!(
            "Not on a common clock: {}. Lined up by when their packets come, a millisecond or so; \
             over hours each may drift against the others as its own clock does.",
            apart.join(", ")
        ));
    }
    for (track, found) in tracks.iter().zip(found) {
        if let (Timing::Stream { why }, true) = (track.session.timing(), tracks.len() > 1) {
            let other = domain_of(found).flatten().filter(|named| *named != domain);
            lines.push(match other {
                Some(other) => format!("\"{}\": it names PTP domain {other}.", track.name),
                None => format!("\"{}\": {}.", track.name, crate::why_words(why)),
            });
        }
    }
    lines
}

/// Starts receiving a stream, on both paths if it is sent on two.
fn open(
    found: &Found,
    interface: Ipv4Addr,
    args: &Args,
    ptp: Option<Arc<PtpService>>,
) -> Result<ReceiveSession> {
    let name = shown(&found.stream.name).to_string();
    let sdp = Sdp::parse(&found.text)?;
    let plan = redundant::plan(
        &sdp,
        &found.stream,
        interface,
        args.secondary_interface,
        args.primary_only,
    );
    let stream = plan.primary.as_ref().unwrap_or(&found.stream);
    say!("Recording {stream}");
    let options = {
        let mut options = receive_options(stream.sample_rate);
        options.stream_clock = args.stream_clock;
        options.no_reports = args.rtcp == OnOff::Off;
        if !crate::SYNC_FALLBACK.load(Ordering::Relaxed) {
            options.on_sync_failure = OnSyncFailure::Report;
        }
        options
    };
    if let Some(legs) = &plan.legs {
        let class = redundant::class_of(&args.redundancy_class);
        let redundancy = RedundancyOptions::new(class);
        let started = ReceiveSession::start_redundant(
            legs,
            ReceiveClock::Ptp(ptp.clone()),
            options,
            redundancy,
            found.described.clone().sources(Vec::new()),
        );
        match started {
            Ok(session) => {
                say!(
                    "{}",
                    redundant::start_line(legs, class, redundancy.network_allowance_ms())
                );
                return Ok(session);
            }
            Err(error) => say!(
                "record: the two paths of \"{name}\" cannot be received together ({error}); \
                 its first is received alone."
            ),
        }
    }
    let described = match &plan.primary {
        Some(first) => found
            .described
            .clone()
            .sources(sdp.include_sources(first.destination).unwrap_or_default()),
        None => found.described.clone(),
    };
    ReceiveSession::start_with(
        ReceiveTarget::one(interface, stream),
        ReceiveClock::Ptp(ptp),
        options,
        described,
    )
    .map_err(|error| format!("\"{name}\" cannot be received: {error}").into())
}

/// What a session is told for a recording.
fn receive_options(rate: u32) -> ReceiveOptions {
    let mut options = ReceiveOptions::default();
    // So far behind it is read: it keeps what is waited for.
    let behind = track::BEHIND_NS as u64 * u64::from(rate) / 1_000_000_000;
    options.read_behind_frames = Some(behind as u32);
    options.keep_float_bits = true;
    options
}

/// The folder to record into: `dir` if it is new or empty, else a new one in
/// it.
fn folder(dir: &Path) -> Result<PathBuf> {
    let failed = |dir: &Path, error| format!("{}: {error}", dir.display());
    std::fs::create_dir_all(dir).map_err(|error| failed(dir, error))?;
    let mut inside = std::fs::read_dir(dir).map_err(|error| failed(dir, error))?;
    if inside.next().is_none() {
        return Ok(dir.to_path_buf());
    }
    for take in 2u32.. {
        let new = dir.join(format!("take-{take}"));
        match std::fs::create_dir(&new) {
            Ok(()) => return Ok(new),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(failed(&new, error).into()),
        }
    }
    Err("no name is left for a new folder".into())
}

/// What a recording tells while it runs.
enum Said {
    /// Something happened.
    Event(String),
    /// How it stands.
    Status(String),
    /// Another second went by.
    Second,
}

/// Records until `stopped`, or for `seconds`. Whether nothing is missing.
fn record(
    mut tracks: Vec<Track>,
    mut line: Line,
    dir: &Path,
    one_file: bool,
    seconds: Option<u64>,
    stopped: &dyn Fn() -> bool,
    tell: &mut dyn FnMut(Said),
) -> Result<bool> {
    let mut say = Vec::new();
    // The tracks begin when every stream is heard, and its place known.
    let give_up = local_now_ns() + START_NS;
    let mut now;
    loop {
        now = at(&mut line, &mut tracks, &mut say);
        if tracks.iter().all(Track::placed) && tracks.iter().all(Track::heard) {
            break;
        }
        if now.here >= give_up || stopped() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if stopped() {
        return Err("stopped before the recording began".into());
    }
    let names: Vec<&str> = tracks.iter().map(|track| track.name.as_str()).collect();
    let files: Vec<StreamFiles> = names::stream_names(&names)
        .iter()
        .zip(&tracks)
        .map(|(name, track)| StreamFiles {
            name: track.name.clone(),
            rate: track.rate,
            channels: track.channels(),
            float: track.float,
            one_file,
            paths: names::track_files(name, track.channels(), one_file)
                .iter()
                .map(|file| dir.join(file))
                .collect(),
        })
        .collect();
    let shapes: Vec<Shape> = files
        .iter()
        .filter_map(|file| Shape::new(file.channels, file.rate, file.float))
        .collect();
    let count: usize = files.iter().map(|file| file.paths.len()).sum();
    let a_second: u64 = shapes.iter().map(Shape::octets_a_second).sum();
    let queue = QUEUE_SECONDS * a_second;
    let disk = Disk::start(
        dir,
        files,
        &dir.join(LIST),
        queue.clamp(8 << 20, MOST_QUEUED),
    )?;

    now = at(&mut line, &mut tracks, &mut say);
    line.begin(now.time);
    disk.give(Message::Note(format!(
        "Recorded by anyway {} from {} on (this computer's clock).\n\
         Times and samples count from the beginning of the tracks.",
        env!("CARGO_PKG_VERSION"),
        names::utc_text(SystemTime::now())
    )));
    for track in &mut tracks {
        track.begin(&mut say);
        disk.give(Message::Note(format!(
            "\"{}\": {} channel(s), {} Hz, {}, {}",
            track.name,
            track.channels(),
            track.rate,
            if track.float {
                "32 bit float"
            } else {
                "24 bit"
            },
            if track.common() {
                "on the common clock"
            } else {
                "lined up by when its packets came"
            }
        )));
    }
    let room = || Some(disk::free(dir)? as f64 / a_second.max(1) as f64);
    say.push(match room() {
        Some(room) => format!(
            "recording {count} track(s) into {}; there is room for about {}",
            dir.display(),
            names::minutes_text(room)
        ),
        None => format!("recording {count} track(s) into {}", dir.display()),
    });

    let units = i64::from(line.unit());
    let mut end = seconds.map(|s| s as i64 * units);
    let mut little = LITTLE_ROOM.iter().peekable();
    let mut events = vec![0u64; tracks.len()];
    let mut ended = vec![false; tracks.len()];
    let mut next = now.here + 1_000_000_000;
    let mut second = 0u64;
    // Once it is over: when what is still on its way is given up.
    let mut closing: Option<i64> = None;
    loop {
        now = at(&mut line, &mut tracks, &mut say);
        if closing.is_none() {
            if stopped() {
                // As long as the stream that has come furthest.
                let far = tracks
                    .iter()
                    .map(|track| line.units_for(track.rate, track.position(&line, now)))
                    .max();
                end = far.into_iter().chain(end).min();
            }
            let over = |end| line.position(line.unit(), now.time) >= end;
            if stopped() || end.is_some_and(over) {
                closing = Some(now.here + track::WAIT_NS);
            }
        }
        let last = closing.is_some_and(|give_up| now.here >= give_up);
        let mut done = closing.is_some();
        for track in &mut tracks {
            let end = end.map_or(i64::MAX, |end| line.frames(track.rate, end));
            track.take(&line, now, end, last, &disk, &mut say);
            done &= track.done(end);
        }
        for (n, track) in tracks.iter().enumerate() {
            for event in track.session.events(&mut events[n]) {
                if let Some(text) = event_text(&event) {
                    say.push(format!("\"{}\": {text}", track.name));
                }
            }
            if let (false, Some(why)) = (ended[n], track.session.ended()) {
                ended[n] = true;
                say.push(format!(
                    "\"{}\" is not received any more: {why}. Its tracks have silence from here on",
                    track.name
                ));
            }
        }
        if now.here >= next {
            next = crate::lines::next_due(next, now.here);
            second += 1;
            let left = room();
            if let (Some(room), Some(limit)) = (left, little.peek()) {
                if room < **limit
                    && end.is_none_or(|end| {
                        // Not when all that was asked for fits.
                        let to_go = end - line.position(line.unit(), now.time);
                        room < to_go as f64 / units as f64
                    })
                {
                    say.push(format!(
                        "the disk is nearly full: room for about {} more",
                        match room {
                            r if r < 120.0 => format!("{r:.0} s"),
                            r => names::minutes_text(r),
                        }
                    ));
                    while little.next_if(|limit| room < **limit).is_some() {}
                }
            }
            tell(Said::Second);
            if second % 10 == 1 {
                let done = line.position(line.unit(), now.time).max(0) as u64;
                tell(Said::Status(status(
                    &tracks,
                    count,
                    names::at_text(done, line.unit()),
                    disk.written(),
                    left,
                    disk.refused(),
                )));
            }
        }
        for text in say.drain(..).chain(disk.said()) {
            disk.give(Message::Note(format!("- {text}")));
            tell(Said::Event(text));
        }
        if done || last {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let end = end.unwrap_or(0);
    let lengths: Vec<u64> = tracks
        .iter()
        .map(|track| line.frames(track.rate, end) as u64)
        .collect();
    let mut summary = vec![format!(
        "\nThe end: every track is {} long.",
        names::at_text(end as u64, line.unit())
    )];
    summary.extend(tracks.iter().map(|track| match track.gaps {
        0 => format!("\"{}\": no gaps", track.name),
        gaps => format!(
            "\"{}\": {gaps} gap(s), {} samples ({}) are missing",
            track.name,
            track.missing,
            names::long_text(track.missing, track.rate)
        ),
    }));
    summary.extend(tracks.iter().filter(|t| t.not_numbers > 0).map(|track| {
        format!(
            "\"{}\": {} samples are not numbers (NaN or infinity), kept as they came",
            track.name, track.not_numbers
        )
    }));
    let gaps = received_text(&tracks);
    // Receiving ends before the files are closed, which may take a while.
    let whole = tracks.iter().all(|track| track.gaps == 0);
    drop(tracks);
    // What is still queued is written first: only then is it known what the disk took.
    let finished = disk.finish(&lengths, |refused| {
        if refused > 0 {
            summary.push(format!("{}: see the gaps above", DISK_SHORT));
        }
        summary.join("\n")
    });
    for line in &finished.said {
        tell(Said::Event(line.clone()));
    }
    for error in &finished.errors {
        tell(Said::Event(format!("at the end: {error}")));
    }
    tell(Said::Event(format!(
        "done: {count} track(s) of {} in {}. {gaps}{}",
        names::at_text(end as u64, line.unit()),
        dir.display(),
        disk_text(finished.refused)
    )));
    Ok(whole && !finished.failed)
}

/// What the time is on the line, and every track's look at what came.
fn at(line: &mut Line, tracks: &mut [Track], say: &mut Vec<String>) -> Now {
    let local = local_now_ns();
    let before = line.first(line.unit());
    let (time, step) = line.time(local);
    let moved = line.first(line.unit()) - before;
    if let Some(step) = step {
        say.push(format!(
            "the common clock was set by {:+.3} s: the tracks go on without a jump",
            step as f64 / 1e9
        ));
    }
    let now = Now { here: local, time };
    for track in tracks {
        let moved = line.frames(track.rate, moved);
        track.look(line, now, moved, say);
    }
    now
}

const DISK_SHORT: &str = "The disk did not take everything";

fn gaps_text(tracks: &[Track], refused: u64) -> String {
    received_text(tracks) + &disk_text(refused)
}

fn disk_text(refused: u64) -> String {
    match refused {
        0 => String::new(),
        _ => format!(". {DISK_SHORT}"),
    }
}

fn received_text(tracks: &[Track]) -> String {
    let gaps: u64 = tracks.iter().map(|track| track.gaps).sum();
    match gaps {
        0 => "No gaps".to_string(),
        _ => {
            let long = |t: &&Track| t.missing as f64 / f64::from(t.rate);
            let worst = tracks.iter().max_by(|a, b| long(a).total_cmp(&long(b)));
            let worst = worst.map_or(String::new(), |track| {
                format!(
                    ", the most in \"{}\" ({})",
                    track.name,
                    names::long_text(track.missing, track.rate)
                )
            });
            format!("{gaps} gap(s){worst}")
        }
    }
}

fn status(
    tracks: &[Track],
    count: usize,
    time: String,
    written: u64,
    room: Option<f64>,
    refused: u64,
) -> String {
    let time = time.split('.').next().unwrap_or_default().to_string();
    let room = room.map_or(String::new(), |room| {
        format!(", room for {} more", names::minutes_text(room))
    });
    format!(
        "{time} recorded: {count} track(s) of {} stream(s), {}{room}. {}.",
        tracks.len(),
        names::size_text(written),
        gaps_text(tracks, refused)
    )
}

/// What a session noticed, where it matters to a recording.
fn event_text(event: &ReceiveEvent) -> Option<String> {
    Some(match event {
        ReceiveEvent::SenderRestarted { kind } => format!("its sender restarted ({kind})"),
        ReceiveEvent::TimestampsImpossible { .. } => {
            "its timestamps do not fit its description: silence until they do".into()
        }
        ReceiveEvent::Reanchored { .. } | ReceiveEvent::ReanchoredOnReturn { .. } => {
            "it goes on by its new description, in its place".into()
        }
        ReceiveEvent::TimestampsAgreeAgain { .. } => "its timestamps fit again".into(),
        ReceiveEvent::DescriptionRefused { reason } => {
            format!("its new description is not taken: {reason}")
        }
        ReceiveEvent::InterfaceGone => "the network interface is gone".into(),
        ReceiveEvent::InterfaceBack { .. } => "the network interface is back".into(),
        ReceiveEvent::Slept { slept_ns } => {
            format!("this computer slept for {:.1} s", *slept_ns as f64 / 1e9)
        }
        ReceiveEvent::ProtectionLost { leg, .. } => {
            format!(
                "path {} does not bring it: no spare path now",
                redundant::leg_name(*leg)
            )
        }
        ReceiveEvent::ProtectionRestored => "both paths bring it again".into(),
        ReceiveEvent::SyncFailure { ppm, .. } => {
            format!("its sender's clock is not the common one ({ppm:+.1} ppm apart)")
        }
        _ => return None,
    })
}
