// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The tracks on the disk, with two threads of their own: whoever receives
//! hands audio over and never waits.
//!
//! One thread writes. Each block says where in the track it belongs, so what
//! was not written (a gap, a block the disk refused) stays silence of exactly
//! its length, and nothing after it moves. The other thread sees to it, about
//! once a second, that what was written is on the disk itself, and only then
//! says so in the headers: cut short at any moment, a file is a whole one up
//! to there.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::line::{Gap, Silences, Why};
use super::names::{at_text, long_text};
use super::wav::{self, Marker, Shape};

/// How often the headers follow what was written.
const SAFE_EVERY: Duration = Duration::from_secs(1);
/// Markers kept for a stream's files; the list beside them has every gap.
const MOST_MARKERS: usize = 10_000;
/// Lines of the list for each stream's gaps: past it they are only counted.
const MOST_LINES: u64 = 100_000;
/// Text of the list kept while the disk does not take it.
const MOST_UNWRITTEN: usize = 1 << 20;

/// A stream's files.
pub(super) struct StreamFiles {
    /// As people are told it.
    pub name: String,
    pub rate: u32,
    pub channels: u16,
    /// 32-bit float; else 24-bit PCM.
    pub float: bool,
    pub one_file: bool,
    pub paths: Vec<PathBuf>,
}

pub(super) enum Message {
    /// Audio at a position: each file's samples one after the other.
    Audio {
        stream: usize,
        at: u64,
        frames: u64,
        samples: Vec<u8>,
    },
    /// The stream's tracks reach to here, silence where nothing came.
    Upto { stream: usize, frames: u64 },
    /// A gap, over by now.
    Gap { stream: usize, gap: Gap },
    /// Something at a position, for the list and the files' markers.
    Mark {
        stream: usize,
        at: u64,
        text: String,
    },
    /// A line for the list.
    Note(String),
}

struct Track {
    file: File,
    shape: Shape,
    /// Frames the file holds, silence included.
    frames: AtomicU64,
}

/// What the two threads say to whoever watches.
#[derive(Default)]
struct Told {
    queued: AtomicU64,
    written: AtomicU64,
    /// Frames the disk did not take, over all streams.
    refused: AtomicU64,
    failed: AtomicBool,
    said: Mutex<Vec<String>>,
}

impl Told {
    fn say(&self, line: String) {
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        if said.len() < 100 {
            said.push(line);
        }
    }
}

pub(super) struct Disk {
    to: Sender<Message>,
    told: Arc<Told>,
    most_queued: u64,
    stop: Arc<AtomicBool>,
    writer: JoinHandle<Writer>,
    safe: JoinHandle<()>,
    tracks: Arc<Vec<Vec<Track>>>,
    #[cfg(test)]
    pub hold: Arc<AtomicBool>,
}

/// What came of a recording's files.
pub(super) struct Finished {
    /// What could not be done at the end.
    pub errors: Vec<String>,
    /// What was to be said of the last of it, and was not taken yet.
    pub said: Vec<String>,
    /// Whether the disk ever failed.
    pub failed: bool,
    /// As [`Disk::refused`], with all written that was queued.
    pub refused: u64,
}

impl Disk {
    /// Makes the files (never one that is there already) and starts the
    /// threads. `most_queued`: octets of audio kept while the disk is busy.
    pub fn start(
        dir: &Path,
        streams: Vec<StreamFiles>,
        list: &Path,
        most_queued: u64,
    ) -> io::Result<Disk> {
        let mut made: Vec<PathBuf> = Vec::new();
        let opened = open_all(&streams, list, &mut made);
        let (tracks, list) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                // Nothing is recorded: leave nothing that looks like it.
                for path in made {
                    let _ = std::fs::remove_file(path);
                }
                return Err(error);
            }
        };
        let tracks = Arc::new(tracks);
        let place = File::open(dir).ok();
        if let Some(place) = &place {
            let _ = place.sync_all(); // the files' names
        }
        let told = Arc::new(Told::default());
        let stop = Arc::new(AtomicBool::new(false));
        let hold = Arc::new(AtomicBool::new(false));
        let (to, from) = mpsc::channel();
        let writer = Writer {
            streams: streams.into_iter().map(Written::new).collect(),
            tracks: tracks.clone(),
            told: told.clone(),
            list,
            unwritten: VecDeque::new(),
            lost_text: false,
            scratch: Vec::new(),
        };
        let held = hold.clone();
        let writer = std::thread::Builder::new()
            .name("record-write".into())
            .spawn(move || writer.run(from, &held))?;
        let safe = {
            let (tracks, told, stop) = (tracks.clone(), told.clone(), stop.clone());
            std::thread::Builder::new()
                .name("record-safe".into())
                .spawn(move || keep_safe(&tracks, place.as_ref(), &told, &stop))?
        };
        Ok(Disk {
            to,
            told,
            most_queued,
            stop,
            writer,
            safe,
            tracks,
            #[cfg(test)]
            hold,
        })
    }

    /// Hands something over; false, and nothing done, for audio there is no
    /// room to keep while the disk is busy. Never waits.
    pub fn give(&self, message: Message) -> bool {
        if let Message::Audio { samples, .. } = &message {
            let more = samples.len() as u64;
            if self.told.queued.load(Ordering::Relaxed) + more > self.most_queued {
                return false;
            }
            self.told.queued.fetch_add(more, Ordering::Relaxed);
        }
        self.to.send(message).is_ok()
    }

    /// Octets of audio written.
    pub fn written(&self) -> u64 {
        self.told.written.load(Ordering::Relaxed)
    }

    /// Frames the disk did not take, over all streams.
    pub fn refused(&self) -> u64 {
        self.told.refused.load(Ordering::Relaxed)
    }

    /// What there is to say since last asked.
    pub fn said(&self) -> Vec<String> {
        let mut said = self
            .told
            .said
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut said)
    }

    /// Writes what is left, makes every stream's files `lengths` frames long,
    /// and closes them with their markers.
    pub fn finish(self, lengths: &[u64], last: impl FnOnce(u64) -> String) -> Finished {
        let Disk {
            to,
            told,
            stop,
            writer,
            safe,
            tracks,
            ..
        } = self;
        for (stream, frames) in lengths.iter().enumerate() {
            let _ = to.send(Message::Upto {
                stream,
                frames: *frames,
            });
        }
        drop(to);
        let mut errors = Vec::new();
        let writer = writer.join();
        stop.store(true, Ordering::Relaxed);
        safe.thread().unpark();
        let _ = safe.join();
        let said = std::mem::take(&mut *told.said.lock().unwrap_or_else(PoisonError::into_inner));
        let refused = told.refused.load(Ordering::Relaxed);
        match writer {
            Ok(mut writer) => {
                for ((stream, tracks), length) in
                    writer.streams.iter_mut().zip(tracks.iter()).zip(lengths)
                {
                    stream.markers.sort_by_key(|marker| marker.at);
                    for (track, path) in tracks.iter().zip(&stream.files.paths) {
                        if let Err(error) = close(track, *length, &stream.markers) {
                            told.failed.store(true, Ordering::Relaxed);
                            errors.push(format!("{}: {error}", path.display()));
                        }
                    }
                }
                for line in &said {
                    writer.note(&format!("- {line}"));
                }
                writer.note(&last(refused));
                if let Err(error) = writer.write_list().and_then(|()| writer.list.sync_all()) {
                    errors.push(format!("the list of gaps: {error}"));
                }
            }
            Err(_) => errors.push("the writing thread failed".into()),
        }
        Finished {
            failed: told.failed.load(Ordering::Relaxed) || refused > 0 || !errors.is_empty(),
            errors,
            said,
            refused,
        }
    }
}

type Opened = (Vec<Vec<Track>>, File);

fn open_all(streams: &[StreamFiles], list: &Path, made: &mut Vec<PathBuf>) -> io::Result<Opened> {
    let mut create = |path: &Path| -> io::Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| {
                io::Error::new(error.kind(), format!("{}: {error}", path.display()))
            })?;
        made.push(path.to_path_buf());
        Ok(file)
    };
    let mut tracks = Vec::new();
    for stream in streams {
        let channels = if stream.one_file { stream.channels } else { 1 };
        let shape = Shape::new(channels, stream.rate, stream.float).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "a WAV file cannot hold {channels} channels at {} Hz",
                    stream.rate
                ),
            )
        })?;
        let mut of_stream = Vec::new();
        for path in &stream.paths {
            let file = create(path)?;
            write_at(&file, 0, &shape.header(0, 0))?;
            of_stream.push(Track {
                file,
                shape,
                frames: AtomicU64::new(0),
            });
        }
        tracks.push(of_stream);
    }
    Ok((tracks, create(list)?))
}

struct Written {
    files: StreamFiles,
    markers: Vec<Marker>,
    lines: u64,
    /// What the disk refused, as it goes on.
    refused: Silences,
}

impl Written {
    fn new(files: StreamFiles) -> Written {
        Written {
            files,
            markers: Vec::new(),
            lines: 0,
            refused: Silences::default(),
        }
    }
}

struct Writer {
    streams: Vec<Written>,
    tracks: Arc<Vec<Vec<Track>>>,
    told: Arc<Told>,
    list: File,
    unwritten: VecDeque<u8>,
    lost_text: bool,
    scratch: Vec<u8>,
}

impl Writer {
    fn run(mut self, from: Receiver<Message>, hold: &AtomicBool) -> Writer {
        loop {
            while hold.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            match from.recv_timeout(Duration::from_millis(500)) {
                Ok(message) => self.take(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let _ = self.write_list(); // kept, and tried again
        }
        for stream in 0..self.streams.len() {
            if let Some(gap) = self.streams[stream].refused.close() {
                self.gap(stream, gap);
            }
        }
        self
    }

    fn take(&mut self, message: Message) {
        match message {
            Message::Audio {
                stream,
                at,
                frames,
                samples,
            } => {
                let tracks = self.tracks.clone();
                let tracks = &tracks[stream];
                let each = samples.len() / tracks.len().max(1);
                let mut refused = None;
                for (track, samples) in tracks.iter().zip(samples.chunks(each.max(1))) {
                    let to = track.shape.samples_at() + at * track.shape.frame();
                    match write_at(&track.file, to, samples) {
                        Ok(()) => {
                            self.told
                                .written
                                .fetch_add(samples.len() as u64, Ordering::Relaxed);
                            track.frames.fetch_max(at + frames, Ordering::Release);
                        }
                        Err(error) => refused = Some(error),
                    }
                }
                self.told
                    .queued
                    .fetch_sub(samples.len() as u64, Ordering::Relaxed);
                self.refused(stream, at, frames, refused);
            }
            Message::Upto { stream, frames } => {
                for track in &self.tracks[stream] {
                    if track.frames.load(Ordering::Acquire) < frames {
                        let end = track.shape.samples_at() + frames * track.shape.frame();
                        // Longer only: this thread alone writes samples.
                        if track.file.set_len(end).is_ok() {
                            track.frames.store(frames, Ordering::Release);
                        }
                    }
                }
            }
            Message::Gap { stream, gap } => self.gap(stream, gap),
            Message::Mark { stream, at, text } => {
                self.mark(
                    stream,
                    at,
                    0,
                    text.clone(),
                    &format!("{text}, from sample {at} on"),
                );
            }
            Message::Note(line) => self.note(&line),
        }
    }

    /// Whether the disk took a block of the stream, and what to say of it.
    fn refused(&mut self, stream: usize, at: u64, frames: u64, error: Option<io::Error>) {
        let written = &mut self.streams[stream];
        let was = written.refused.open().is_some();
        let over = match &error {
            Some(_) => {
                self.told.refused.fetch_add(frames, Ordering::Relaxed);
                self.told.failed.store(true, Ordering::Relaxed);
                written.refused.silent(Gap {
                    at: at as i64,
                    frames: frames as i64,
                    why: Why::DiskError,
                })
            }
            None => written.refused.close(),
        };
        let name = &written.files.name;
        match error {
            Some(error) if !was => self.told.say(format!(
                "\"{name}\" is not being written: {error}. It is tried again and again; until \
                 then its tracks have silence"
            )),
            None if was => self.told.say(format!("\"{name}\" is being written again")),
            _ => {}
        }
        if let Some(gap) = over {
            self.gap(stream, gap);
        }
    }

    fn gap(&mut self, stream: usize, gap: Gap) {
        let (at, frames) = (gap.at.max(0) as u64, gap.frames as u64);
        let long = long_text(frames, self.streams[stream].files.rate);
        let why = gap.why.text();
        self.mark(
            stream,
            at,
            frames,
            format!("Silence, {long}: {why}"),
            &format!("silence of {frames} samples ({long}) from sample {at}: {why}"),
        );
    }

    /// A marker for the stream's files, and a line for the list.
    fn mark(&mut self, stream: usize, at: u64, frames: u64, marker: String, line: &str) {
        let written = &mut self.streams[stream];
        let rate = written.files.rate;
        if written.markers.len() < MOST_MARKERS {
            written.markers.push(Marker {
                at,
                frames,
                text: marker,
            });
        }
        written.lines += 1;
        let line = match written.lines {
            n if n < MOST_LINES => {
                format!("{}  \"{}\"  {line}", at_text(at, rate), written.files.name)
            }
            MOST_LINES => format!(
                "{}  \"{}\"  further gaps and jumps of this stream are only counted",
                at_text(at, rate),
                written.files.name
            ),
            _ => return,
        };
        self.note(&line);
    }

    fn note(&mut self, line: &str) {
        if self.unwritten.len() + line.len() > MOST_UNWRITTEN {
            self.lost_text = true;
            return;
        }
        if std::mem::take(&mut self.lost_text) {
            self.unwritten
                .extend(b"(lines are missing here: the disk did not take them)\n");
        }
        self.unwritten.extend(line.as_bytes());
        self.unwritten.push_back(b'\n');
    }

    fn write_list(&mut self) -> io::Result<()> {
        while !self.unwritten.is_empty() {
            self.scratch.clear();
            self.scratch.extend(self.unwritten.iter().take(1 << 16));
            match self.list.write(&self.scratch) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => drop(self.unwritten.drain(..n)),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// The last of a track: its length, the markers and the header.
fn close(track: &Track, frames: u64, markers: &[Marker]) -> io::Result<()> {
    let shape = track.shape;
    let data = frames * shape.frame();
    let end = shape.samples_at() + data;
    let bare = |error| -> io::Result<()> {
        // Without markers it is still a whole file.
        track.file.set_len(end)?;
        write_at(&track.file, 0, &shape.header(frames & !1, 0))?;
        Err(error)
    };
    track.file.set_len(end)?;
    let tail = wav::tail(data, markers);
    if let Err(error) = write_at(&track.file, end, &tail) {
        return bare(error);
    }
    // What the header will say is on the disk before the header says it.
    track.file.sync_data()?;
    write_at(&track.file, 0, &shape.header(frames, tail.len() as u64))?;
    track.file.sync_all()
}

/// Keeps the headers up to what is safely on the disk, until told to stop.
fn keep_safe(tracks: &[Vec<Track>], place: Option<&File>, told: &Told, stop: &AtomicBool) {
    let tracks: Vec<&Track> = tracks.iter().flatten().collect();
    let mut said_until = vec![0u64; tracks.len()];
    let mut slow = false;
    let mut failing = false;
    while !stop.load(Ordering::Relaxed) {
        std::thread::park_timeout(SAFE_EVERY);
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // An even number of frames needs no pad octet.
        let lengths: Vec<u64> = tracks
            .iter()
            .map(|track| track.frames.load(Ordering::Acquire) & !1)
            .collect();
        if lengths == said_until {
            continue;
        }
        let began = Instant::now();
        let done = sync(&tracks, place).and_then(|()| {
            for ((track, frames), said) in tracks.iter().zip(&lengths).zip(&mut said_until) {
                if *frames != *said {
                    write_at(&track.file, 0, &track.shape.header(*frames, 0))?;
                    *said = *frames;
                }
            }
            sync(&tracks, place)
        });
        match done {
            Ok(()) => failing = false,
            Err(error) if !failing => {
                failing = true;
                told.failed.store(true, Ordering::Relaxed);
                told.say(format!(
                    "the disk reports an error: {error}. What was recorded last may be lost"
                ));
            }
            Err(_) => {}
        }
        let took = began.elapsed();
        if took > Duration::from_secs(5) && !slow {
            slow = true;
            told.say(format!(
                "the disk is slow: a power cut now would cost the last {:.0} s",
                (took + SAFE_EVERY).as_secs_f64()
            ));
        }
        slow &= took > Duration::from_secs(1);
    }
}

/// What was written is on the disk itself when this returns.
#[cfg(target_os = "linux")]
fn sync(tracks: &[&Track], place: Option<&File>) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // Once for the whole file system: 64 tracks each on their own are 64
    // commits of its journal.
    if let Some(place) = place {
        // SAFETY: a descriptor that is open for the length of the call.
        return match unsafe { libc::syncfs(place.as_raw_fd()) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        };
    }
    each(tracks)
}

#[cfg(not(target_os = "linux"))]
fn sync(tracks: &[&Track], _place: Option<&File>) -> io::Result<()> {
    each(tracks)
}

fn each(tracks: &[&Track]) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // fsync hands a file to the drive; the last one's sync_data
        // (F_FULLFSYNC) has the drive itself write all it was handed.
        let Some((last, others)) = tracks.split_last() else {
            return Ok(());
        };
        for track in others {
            // SAFETY: a descriptor that is open for the length of the call.
            if unsafe { libc::fsync(track.file.as_raw_fd()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        last.file.sync_data()
    }
    #[cfg(not(target_os = "macos"))]
    tracks.iter().try_for_each(|track| track.file.sync_data())
}

#[cfg(unix)]
fn write_at(file: &File, at: u64, what: &[u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, what, at)
}

#[cfg(windows)]
fn write_at(file: &File, mut at: u64, mut what: &[u8]) -> io::Result<()> {
    while !what.is_empty() {
        match std::os::windows::fs::FileExt::seek_write(file, what, at) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                what = &what[n..];
                at += n as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Octets free for this user on the disk `dir` is on, if the system says.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // the fields' types differ between systems
pub(super) fn free(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: a zeroed statvfs is a valid one, and the call fills it.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the length of the call.
    let done = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
    (done == 0).then(|| (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(windows)]
pub(super) fn free(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0u64;
    // SAFETY: a path that ends in 0, a place for one answer, and none asked
    // for the others.
    let done = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (done != 0).then_some(available)
}
