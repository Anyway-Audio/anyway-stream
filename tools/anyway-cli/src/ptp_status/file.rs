// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The state file of a running PTP clock: where it is, who may write and
//! read it, and what it holds.
//!
//! Each clock has one file of its own, written whole and put in place with a
//! rename, in a folder that nobody but its owner may write. Its age goes by
//! the local clock and the boot, never by the time of day, which `ptp sys`
//! moves.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyway_stream::net::local_now_ns;
use anyway_stream::ptp_condition::{Condition, Event, Field, Level, Purpose, Ready, State};
use anyway_stream::ptp_service::Timestamping;
use serde::{Deserialize, Serialize};

/// The most that is read of a file.
const LARGEST: u64 = 64 * 1024;
/// A state older than this is of a clock that hangs, ns.
pub(super) const SILENT_NS: i64 = 3_000_000_000;

/// A value a reason names.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct WrittenField {
    pub(super) name: String,
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(default)]
    pub(super) list: Option<Vec<String>>,
    #[serde(default)]
    pub(super) number: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct WrittenReason {
    pub(super) code: String,
    /// `stops`, `note` or `silent`, for audio and for the time of day.
    pub(super) audio: String,
    pub(super) time_of_day: String,
    pub(super) since_ns: i64,
    /// Shown only to those who ask for everything.
    pub(super) on_request: bool,
    pub(super) text: String,
    #[serde(rename = "do")]
    pub(super) next: String,
    #[serde(default)]
    pub(super) fields: Vec<WrittenField>,
}

/// The leader followed, as its Announce says.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct WrittenLeader {
    pub(super) grandmaster: String,
    #[serde(default)]
    pub(super) port: Option<String>,
    #[serde(default)]
    pub(super) class: Option<u8>,
    #[serde(default)]
    pub(super) accuracy: Option<u8>,
    #[serde(default)]
    pub(super) time_traceable: Option<bool>,
    #[serde(default)]
    pub(super) ptp_timescale: Option<bool>,
    #[serde(default)]
    pub(super) utc_offset: Option<i16>,
    #[serde(default)]
    pub(super) utc_offset_valid: Option<bool>,
}

/// What `ptp sys` adds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct WrittenSystemClock {
    pub(super) steers: bool,
    pub(super) state: String,
    #[serde(default)]
    pub(super) offset_ns: Option<i64>,
    /// `None`: this program tells the kernel nothing.
    #[serde(default)]
    pub(super) kernel_synchronised: Option<bool>,
    #[serde(default)]
    pub(super) max_error_ns: Option<i64>,
    pub(super) utc_offset: i32,
    pub(super) utc_offset_source: String,
}

/// The network card's clock, where this clock sets it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct WrittenCard {
    /// `/dev/ptpN`.
    pub(super) device: String,
    /// Whether it runs on the leader's time.
    pub(super) held: bool,
    #[serde(default)]
    pub(super) offset_ns: Option<i64>,
    pub(super) steps: u64,
    #[serde(default)]
    pub(super) last_step_ns: Option<i64>,
}

/// One more network that this clock leads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct WrittenNetwork {
    /// Empty while no interface has the address.
    pub(super) interface: String,
    pub(super) address: String,
    pub(super) state: String,
    #[serde(default)]
    pub(super) since_ns: Option<i64>,
    /// Whether this computer gives time there now.
    pub(super) gets_time: bool,
    pub(super) text: String,
}

/// What a person is asked about the networks led.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct WrittenQuestion {
    pub(super) code: String,
    pub(super) since_ns: i64,
    /// By how much their time would jump; `None` when that is not known, or
    /// another thing is asked.
    #[serde(default)]
    pub(super) jump_ns: Option<i64>,
    /// Why the first network's time is not believed: `worse` or `again`.
    #[serde(default)]
    pub(super) doubt: Option<String>,
    /// The networks that ask it, and those that get no time until it is
    /// answered, by address.
    pub(super) networks: Vec<String>,
    pub(super) without_time: Vec<String>,
    pub(super) text: String,
    #[serde(rename = "do")]
    pub(super) next: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct WrittenChange {
    pub(super) number: u64,
    pub(super) at_ns: i64,
    pub(super) event: String,
    pub(super) code: String,
}

/// What one clock writes. Times are of the local clock, ns.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Written {
    pub(super) pid: u32,
    /// When the process began, as the system counts it, where it says.
    #[serde(default)]
    pub(super) process_began: Option<u64>,
    /// Where its number counts: a container has numbers of its own.
    #[serde(default)]
    pub(super) process_space: Option<String>,
    #[serde(default)]
    pub(super) boot: Option<String>,
    pub(super) written_ns: i64,
    pub(super) program: String,
    pub(super) version: String,
    pub(super) interface: String,
    pub(super) address: String,
    pub(super) domain: u8,
    pub(super) state: String,
    pub(super) state_since_ns: i64,
    /// What the clock is there for: `audio` or `time_of_day`.
    pub(super) purpose: String,
    pub(super) audio: String,
    #[serde(default)]
    pub(super) audio_since_ns: Option<i64>,
    pub(super) time_of_day: String,
    #[serde(default)]
    pub(super) time_of_day_since_ns: Option<i64>,
    #[serde(default)]
    pub(super) offset_ns: Option<i64>,
    #[serde(default)]
    pub(super) scatter_ns: Option<i64>,
    #[serde(default)]
    pub(super) time_error_ns: Option<i64>,
    #[serde(default)]
    pub(super) path_delay_ns: Option<i64>,
    #[serde(default)]
    pub(super) path_delay_age_ns: Option<i64>,
    pub(super) delay_mechanism: String,
    /// `card`, `system` or `program`.
    pub(super) stamps: String,
    #[serde(default)]
    pub(super) leader_minus_computer_ns: Option<i64>,
    pub(super) compared: String,
    pub(super) ethernet_look: String,
    #[serde(default)]
    pub(super) leader: Option<WrittenLeader>,
    #[serde(default)]
    pub(super) system_clock: Option<WrittenSystemClock>,
    #[serde(default)]
    pub(super) card: Option<WrittenCard>,
    #[serde(default)]
    pub(super) reasons: Vec<WrittenReason>,
    #[serde(default)]
    pub(super) changes: Vec<WrittenChange>,
    /// The other networks that this clock leads, and what it asks about them.
    #[serde(default)]
    pub(super) networks: Vec<WrittenNetwork>,
    #[serde(default)]
    pub(super) questions: Vec<WrittenQuestion>,
}

pub(super) fn purpose_code(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Audio => "audio",
        Purpose::TimeOfDay => "time_of_day",
    }
}

fn level_code(level: Level) -> &'static str {
    match level {
        Level::Stops => "stops",
        Level::Note => "note",
        Level::Silent => "silent",
    }
}

fn field(name: &str, field: Field) -> WrittenField {
    let mut written = WrittenField {
        name: name.into(),
        ..WrittenField::default()
    };
    match field {
        Field::Text(text) => written.text = Some(text),
        Field::List(list) => written.list = Some(list),
        Field::Number(number) => written.number = number,
    }
    written
}

fn change(event: &Event) -> (&'static str, String) {
    match event {
        Event::State(state) => ("state", state.code().into()),
        Event::Ready(purpose) => ("ready", purpose_code(*purpose).into()),
        Event::NotReady(purpose) => ("not_ready", purpose_code(*purpose).into()),
        Event::Reason(code) => ("reason", (*code).into()),
        Event::ReasonGone(code) => ("reason_gone", (*code).into()),
        Event::Leader(leader) => (
            "leader",
            leader.map_or("none".into(), |leader| leader.to_string()),
        ),
        Event::TimeJumped => ("time_jumped", String::new()),
        // One that a newer library added.
        _ => ("other", String::new()),
    }
}

impl Written {
    /// `condition` as `program`, which is there for `purpose`, writes it.
    pub(super) fn of(condition: &Condition, program: &str, purpose: Purpose) -> Written {
        use anyway_stream::phc_tools::ptp_sys::KernelSync;
        use anyway_stream::ptp_condition::EthernetLook;
        let status = &condition.status;
        let following = condition.following();
        let follower = &status.follower;
        // Of a clock that runs on alone this would say nothing: it is measured
        // against the leader that is not followed.
        let gives_time =
            [State::Locked, State::Unsure, State::Adjusting].contains(&condition.state);
        let quality = status.grandmaster_quality;
        let id = std::process::id();
        Written {
            pid: id,
            process_began: process_began(id),
            process_space: process_space(),
            boot: boot(),
            written_ns: condition.at_ns,
            program: program.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            interface: condition.interface.clone(),
            address: condition.address.to_string(),
            domain: condition.domain,
            state: condition.state.code().into(),
            state_since_ns: condition.state_since_ns,
            purpose: purpose_code(purpose).into(),
            audio: condition.audio.code().into(),
            audio_since_ns: condition.audio_since_ns,
            time_of_day: condition.time_of_day.code().into(),
            time_of_day_since_ns: condition.time_of_day_since_ns,
            offset_ns: status.offset_ns.filter(|_| gives_time && following),
            scatter_ns: (gives_time && following).then_some(follower.jitter_ns.round() as i64),
            time_error_ns: condition.time_error_ns,
            path_delay_ns: follower.path_delay_ns.filter(|_| following),
            path_delay_age_ns: condition.path_delay_age_ns,
            delay_mechanism: status.peer_delay.mechanism.name().to_lowercase(),
            stamps: match condition.stamps {
                Timestamping::Hardware => "card",
                Timestamping::Kernel => "system",
                _ => "program",
            }
            .into(),
            leader_minus_computer_ns: condition.leader_minus_computer_ns,
            compared: condition.compared.code().into(),
            ethernet_look: match condition.ethernet_look {
                EthernetLook::Looked => "looked",
                EthernetLook::NotPermitted => "not_permitted",
                _ => "not_looked",
            }
            .into(),
            leader: follower
                .grandmaster
                .filter(|_| following)
                .map(|id| WrittenLeader {
                    grandmaster: id.to_string(),
                    port: follower.leader.map(|p| format!("{}/{}", p.clock, p.port)),
                    class: quality.map(|q| q.clock_class),
                    accuracy: quality.map(|q| q.clock_accuracy),
                    time_traceable: quality.map(|q| q.time_traceable),
                    ptp_timescale: quality.map(|q| q.ptp_timescale),
                    utc_offset: quality.map(|q| q.utc_offset),
                    utc_offset_valid: quality.map(|q| q.utc_offset_valid),
                }),
            system_clock: condition.sys.as_ref().map(|sys| WrittenSystemClock {
                steers: sys.steers,
                state: sys.state.name().into(),
                offset_ns: sys.offset_ns,
                kernel_synchronised: sys
                    .kernel
                    .map(|told| matches!(told, KernelSync::Synchronised { .. })),
                max_error_ns: match sys.kernel {
                    Some(KernelSync::Synchronised { max_error_us, .. }) => {
                        Some(max_error_us.saturating_mul(1_000))
                    }
                    _ => None,
                },
                utc_offset: sys.utc_offset.seconds,
                utc_offset_source: sys.utc_offset.source.name(),
            }),
            card: condition.card.map(|card| WrittenCard {
                device: format!("/dev/ptp{}", card.phc_index),
                held: card.held,
                offset_ns: card.offset_ns.filter(|_| card.held),
                steps: card.steps,
                last_step_ns: card.last_step_ns,
            }),
            reasons: condition
                .reasons
                .iter()
                .map(|standing| WrittenReason {
                    code: standing.reason.code().into(),
                    audio: level_code(standing.audio).into(),
                    time_of_day: level_code(standing.time_of_day).into(),
                    since_ns: standing.since_ns,
                    on_request: standing.reason.only_on_request(),
                    text: standing.reason.sentence(),
                    next: standing.reason.next_step(),
                    fields: standing
                        .reason
                        .fields()
                        .into_iter()
                        .map(|(name, value)| field(name, value))
                        .collect(),
                })
                .collect(),
            changes: condition
                .changes
                .iter()
                .map(|c| {
                    let (event, code) = change(&c.event);
                    WrittenChange {
                        number: c.number,
                        at_ns: c.at_ns,
                        event: event.into(),
                        code,
                    }
                })
                .collect(),
            networks: Vec::new(),
            questions: Vec::new(),
        }
    }

    /// The level of `reason` for `purpose`.
    pub(super) fn answer(&self, purpose: Purpose) -> (&str, Option<i64>) {
        match purpose {
            Purpose::Audio => (&self.audio, self.audio_since_ns),
            Purpose::TimeOfDay => (&self.time_of_day, self.time_of_day_since_ns),
        }
    }

    /// What the clock is there for.
    pub(super) fn own_purpose(&self) -> Purpose {
        if self.purpose == purpose_code(Purpose::TimeOfDay) {
            Purpose::TimeOfDay
        } else {
            Purpose::Audio
        }
    }

    /// The reasons that matter for `purpose`: those that stop first.
    pub(super) fn reasons_for(&self, purpose: Purpose) -> Vec<(&WrittenReason, bool)> {
        let of = |stops: bool| {
            let level = level_code(if stops { Level::Stops } else { Level::Note });
            let all = self.reasons.iter();
            all.filter(move |r| r.level(purpose) == level && !r.on_request)
                .map(move |r| (r, stops))
        };
        of(true).chain(of(false)).collect()
    }
}

impl WrittenReason {
    pub(super) fn level(&self, purpose: Purpose) -> &str {
        match purpose {
            Purpose::Audio => &self.audio,
            Purpose::TimeOfDay => &self.time_of_day,
        }
    }
}

/// Whether `ready` is the word for "yes".
pub(super) fn is_yes(ready: &str) -> bool {
    ready == Ready::Yes.code()
}

/// This boot of the computer, where the system names it.
pub(super) fn boot() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(id.trim().to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// When process `pid` began (Linux): two processes with one number, one
/// after the other, are told apart by it.
pub(super) fn process_began(pid: u32) -> Option<u64> {
    process(pid).map(|(_, began)| began)
}

/// The numbering of processes this one is in (Linux).
pub(super) fn process_space() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let link = std::fs::read_link("/proc/self/ns/pid").ok()?;
    Some(link.to_string_lossy().into_owned())
}

/// The state of process `pid`, as one letter, and when it began (Linux).
fn process(pid: u32) -> Option<(char, u64)> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name in parentheses may hold anything; the rest is numbers.
    let (_, rest) = stat.rsplit_once(')')?;
    let state = rest.trim_start().chars().next()?;
    let began = rest.split_whitespace().nth(19)?.parse().ok()?;
    Some((state, began))
}

/// Whether the process that wrote `written` is there; `None` where that is not
/// to be told: the system does not say, or its number counts elsewhere.
fn runs(written: &Written) -> Option<bool> {
    if written.process_space != process_space() {
        return None;
    }
    #[cfg(unix)]
    {
        let pid = libc::pid_t::try_from(written.pid).ok().filter(|p| *p > 0);
        let Some(pid) = pid else {
            return Some(false);
        };
        // SAFETY: signal 0 asks only whether the process is there.
        let there = unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
        let same = match (written.process_began, process(written.pid)) {
            // Dead, and nobody has asked after it yet.
            (_, Some(('Z' | 'X', _))) => false,
            (Some(then), Some((_, now))) => then == now,
            _ => true,
        };
        Some(there && same)
    }
    #[cfg(not(unix))]
    {
        let _ = written;
        None
    }
}

fn absolute(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;
    // systemd gives several, one after the other: the first is ours.
    let text = value.to_string_lossy();
    let first = if cfg!(unix) && name == "RUNTIME_DIRECTORY" {
        text.split(':').next()?.to_string()
    } else {
        text.into_owned()
    };
    Some(PathBuf::from(first)).filter(|path| path.is_absolute())
}

#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Root's folder: everybody may read there.
#[cfg(unix)]
fn roots_folder() -> PathBuf {
    if cfg!(target_os = "macos") {
        "/var/run/anyway".into()
    } else {
        "/run/anyway".into()
    }
}

/// A person's own folder.
fn own_folder() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        absolute("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        absolute("HOME").map(|home| home.join("Library/Caches"))
    } else {
        // Nowhere else: a file on a disk or a card would be written there
        // every second.
        absolute("XDG_RUNTIME_DIR")
    };
    base.map(|base| base.join("anyway"))
}

/// Where a clock that runs now writes, and whether everybody may read it.
fn writes_to() -> Option<(PathBuf, bool)> {
    if let Some(folder) = absolute("RUNTIME_DIRECTORY") {
        return Some((folder, true));
    }
    #[cfg(unix)]
    if is_root() {
        return Some((roots_folder(), true));
    }
    own_folder().map(|folder| (folder, false))
}

/// Where the clocks a person may see write.
pub(super) fn read_from() -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = Vec::new();
    #[cfg(unix)]
    all.push(roots_folder());
    #[cfg(unix)]
    let own = own_folder().filter(|_| !is_root());
    #[cfg(not(unix))]
    let own = own_folder();
    for folder in own.into_iter().chain(absolute("RUNTIME_DIRECTORY")) {
        if !all.contains(&folder) {
            all.push(folder);
        }
    }
    all
}

/// Whether nobody but its owner, `owner` or this user, may write in `folder`.
#[cfg(unix)]
fn trusted(folder: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let found = std::fs::symlink_metadata(folder)?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let why = if !found.is_dir() {
        "it is a link or no folder"
    } else if found.uid() != me {
        "it belongs to another user"
    } else if found.mode() & 0o022 != 0 {
        "others may write in it"
    } else {
        return Ok(());
    };
    Err(io::Error::other(format!("{}: {why}", folder.display())))
}

#[cfg(not(unix))]
fn trusted(_folder: &Path) -> io::Result<()> {
    Ok(())
}

/// A clock's side: writes its file, and removes it at the end.
#[derive(Debug)]
pub(super) struct Writer {
    folder: PathBuf,
    path: PathBuf,
    /// Whether everybody may read it: Unix only, by the file's mode.
    #[cfg_attr(not(unix), allow(dead_code))]
    everybody: bool,
}

impl Writer {
    /// Where this clock writes. Whether it can, each [`Writer::write`] says.
    pub(super) fn new() -> io::Result<Writer> {
        let (folder, everybody) = writes_to()
            .ok_or_else(|| io::Error::other("no folder of this user's own in memory"))?;
        let writer = Writer::in_folder(&folder, everybody);
        if writer.make_folder().is_ok() {
            sweep(&folder);
        }
        Ok(writer)
    }

    pub(super) fn in_folder(folder: &Path, everybody: bool) -> Writer {
        Writer {
            folder: folder.to_path_buf(),
            // Two clocks in one process have a file each.
            path: folder.join(format!("ptp-{}-{}.toml", std::process::id(), number())),
            everybody,
        }
    }

    /// Makes the folder if it is not there, or says why it is not one to use.
    pub(super) fn make_folder(&self) -> io::Result<()> {
        let folder = &self.folder;
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(if self.everybody { 0o755 } else { 0o700 });
        }
        // Not its parents: those are the system's.
        match builder.recursive(false).create(folder) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                let why = format!("{}: {error}", folder.display());
                Err(io::Error::new(error.kind(), why))
            }
            _ => trusted(folder),
        }
    }

    /// The folder is looked at each time: somebody may have removed it, as
    /// systemd does with the one of a service that stops.
    pub(super) fn write(&self, written: &Written) -> io::Result<()> {
        self.make_folder()?;
        let text = toml::to_string(written).map_err(io::Error::other)?;
        let beside = self.path.with_extension("new");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if self.everybody { 0o644 } else { 0o600 });
        }
        // One left from before, or a link in its place, goes.
        let _ = std::fs::remove_file(&beside);
        let mut file = options.open(&beside)?;
        file.write_all(text.as_bytes())?;
        drop(file);
        std::fs::rename(&beside, &self.path)
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

fn number() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.path.with_extension("new"));
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A clock found.
#[derive(Debug, Clone)]
pub(super) struct Found {
    pub(super) written: Written,
    /// How old its state is, ns.
    pub(super) age_ns: i64,
}

impl Found {
    /// Whether it no longer answers.
    pub(super) fn silent(&self) -> bool {
        self.age_ns > SILENT_NS
    }
}

/// Reads one file, if it is one to believe: a plain file of root's, of this
/// user's or of the folder's owner, and not too long.
fn read(path: &Path, folder_owner: Option<u32>) -> Option<Written> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let about = file.metadata().ok()?;
    if !about.is_file() || about.len() > LARGEST {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        if ![Some(0), Some(me), folder_owner].contains(&Some(about.uid())) {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = folder_owner;
    let mut text = String::new();
    file.take(LARGEST).read_to_string(&mut text).ok()?;
    toml::from_str(&text).ok()
}

/// The owner of `folder`, if others may not write in it and it is one to
/// look in: this user's, root's, or, in root's own place, the user a service
/// of the system runs as. `Err` when it is not.
#[cfg(unix)]
fn owner(folder: &Path) -> Result<u32, ()> {
    use std::os::unix::fs::MetadataExt;
    let found = std::fs::symlink_metadata(folder).map_err(|_| ())?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let roots = roots_folder();
    let in_roots = folder == roots || folder.parent() == Some(&roots);
    let ours = [0, me].contains(&found.uid()) || in_roots;
    let closed = found.is_dir() && found.mode() & 0o022 == 0;
    (ours && closed).then_some(found.uid()).ok_or(())
}

/// Whether `written`, `age_ns` old, is of another boot, or of a process that
/// has gone.
fn gone(written: &Written, age_ns: i64, boot: Option<&str>) -> bool {
    /// Where the system does not say whether it runs.
    const FORGOTTEN_NS: i64 = 60_000_000_000;
    written.boot.as_deref() != boot || age_ns < 0 || !runs(written).unwrap_or(age_ns < FORGOTTEN_NS)
}

/// The clocks' files in `folder`. Listed three times: a file that is put in
/// place anew while the folder is read may be missing in that list, and no
/// clock does that twice within the time three lists take.
fn files(folder: &Path) -> std::collections::BTreeSet<PathBuf> {
    let lists = (0..3).flat_map(|_| std::fs::read_dir(folder).into_iter().flatten());
    lists
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("ptp-") && name.ends_with(".toml")
        })
        .map(|entry| entry.path())
        .collect()
}

/// Removes what this user's clocks left that were killed.
pub(super) fn sweep(folder: &Path) {
    let boot = boot();
    for path in files(folder) {
        let Some(written) = read(&path, None) else {
            continue;
        };
        let age_ns = local_now_ns().saturating_sub(written.written_ns);
        if gone(&written, age_ns, boot.as_deref()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `folders` and the folders in them: a service of systemd has one of its own
/// in there.
fn with_inner(folders: &[PathBuf]) -> std::collections::BTreeSet<PathBuf> {
    /// Looked into in one folder, at most.
    const INNER: usize = 64;
    let inner = |folder: &PathBuf| {
        let all = std::fs::read_dir(folder).into_iter().flatten().flatten();
        let folders = all.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
        folders
            .map(|entry| entry.path())
            .take(INNER)
            .collect::<Vec<_>>()
    };
    folders
        .iter()
        .flat_map(inner)
        .chain(folders.iter().cloned())
        .collect()
}

/// The clocks that write in `folders` and run, or hang, by process number.
pub(super) fn clocks(folders: &[PathBuf]) -> Vec<Found> {
    let mut found = Vec::new();
    let boot = boot();
    for folder in &with_inner(folders) {
        #[cfg(unix)]
        let owner = match owner(folder) {
            Ok(owner) => Some(owner),
            Err(()) => continue,
        };
        #[cfg(not(unix))]
        let owner = None;
        for path in files(folder) {
            let Some(written) = read(&path, owner) else {
                continue;
            };
            let age_ns = local_now_ns().saturating_sub(written.written_ns);
            if !gone(&written, age_ns, boot.as_deref()) {
                found.push(Found { written, age_ns });
            }
        }
    }
    found.sort_by_key(|clock| (clock.written.pid, clock.written.address.clone()));
    found
}
