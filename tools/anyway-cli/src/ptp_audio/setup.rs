// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `on` and `off`: the files of the service, the list of what was done, and
//! the way back.
//!
//! The list ([`LIST`]) is written before anything else and removed last. It
//! holds each file with the checksums it may have, and how things were
//! before; so `off` can take back a set-up that was broken off anywhere, by a
//! fault, a kill or a power cut, whichever version of this program wrote it.
//!
//! An `on` over a set-up that works never takes that away: all that is new is
//! written beside it first, the old files stay under another name ([`OLD`])
//! until the new service runs, and come back if it does not ([`go_back`]).

use std::collections::BTreeSet;
use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyway_stream::proto::text::shown;
use anyway_stream::timestamping::check::{self, Restored};
use anyway_stream::timestamping::CardSetting;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::careful::{self, Alone, Kept};
use super::look::{self, Card};
use super::service;
use super::words;
use crate::{ptp_status, Result};

/// The list of what `on` did.
const LIST: &str = "/etc/anyway-ptp-audio/installed";
/// A copy of this program that only root can change: the service has rights,
/// and must not run a file from somebody's home folder. In `/opt`,
/// where SELinux's policy (Fedora) knows a program by the folder `bin`: one in
/// `/usr/local/lib` runs as a part of systemd there, which may not open a
/// card's clock.
const PROGRAM: &str = "/opt/anyway/bin/anyway";
/// There while SELinux is on.
const SELINUX: &str = "/sys/fs/selinux/enforce";
const PROGRAM_FOLDER: &str = "/opt/anyway";
const UNIT: &str = "anyway-ptp-audio.service";
const UNIT_FILE: &str = "/etc/systemd/system/anyway-ptp-audio.service";
const UNIT_LINK: &str = "/etc/systemd/system/multi-user.target.wants/anyway-ptp-audio.service";
const USER_FILE: &str = "/etc/sysusers.d/anyway-ptp-audio.conf";
const RULE_FILE: &str = "/etc/udev/rules.d/90-anyway-ptp-audio.rules";
const USER: &str = "anyway-ptp";
/// What a file is called until it is whole.
const NEW: &str = ".anyway-new";
/// What the file it replaces is called until the new service runs. The list's
/// own ([`LIST`]) is the first to be there and the last to go: while it is,
/// there is a set-up to go back to.
const OLD: &str = ".anyway-old";
/// How long a command of the system may take: longer than systemd waits for a
/// service to start or to stop (90 s).
const COMMAND: Duration = Duration::from_secs(120);
/// The form of the list that this program writes.
const FORM: u32 = 1;
/// How long `on` waits for the card's clock to follow.
const WAIT: Duration = Duration::from_secs(60);

/// One file that `on` writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Listed {
    path: String,
    /// The checksums it may have and still be ours: two while it is replaced.
    sha256: Vec<String>,
}

/// Who may do what with the clock's file, as it was before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Rights {
    user: u32,
    group: u32,
    mode: u32,
}

/// The card's stamp setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stamps {
    tx_type: u32,
    rx_filter: u32,
}

impl From<CardSetting> for Stamps {
    fn from(setting: CardSetting) -> Stamps {
        Stamps {
            tx_type: setting.tx_type,
            rx_filter: setting.rx_filter,
        }
    }
}

impl From<Stamps> for CardSetting {
    fn from(stamps: Stamps) -> CardSetting {
        CardSetting {
            tx_type: stamps.tx_type,
            rx_filter: stamps.rx_filter,
        }
    }
}

/// The list: what was set up, and how it was before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Installed {
    form: u32,
    version: String,
    /// Whether `on` came to its end.
    finished: bool,
    pub(super) interface: String,
    pub(super) domain: u8,
    /// Where the card sits ([`Card::place`]).
    place: String,
    /// Whether the user was made here.
    user_made: bool,
    /// Folders made here, the outermost first.
    folders: Vec<String>,
    stamps_before: Stamps,
    /// As the service set them; not known before it ran.
    #[serde(default)]
    stamps_set: Option<Stamps>,
    #[serde(default)]
    rights_before: Option<Rights>,
    /// The rate the card's clock was set to run at ([`check::clock_rate`]).
    #[serde(default)]
    rate_before: Option<i64>,
    #[serde(default)]
    files: Vec<Listed>,
}

/// The computer the set-up is written to; tests use a pretended one.
trait Host {
    /// Where `path` is.
    fn at(&self, path: &str) -> PathBuf;
    /// Runs a command of the system; its last words when it fails.
    fn run(&mut self, program: &str, args: &[&str]) -> std::result::Result<String, String>;
    /// Asked before each change; an error stands for one that fails.
    fn may(&mut self, what: &str) -> io::Result<()>;
    /// From here on nothing is broken off on request: it is the way back.
    fn goes_back(&mut self);
    /// Who may change `path`.
    fn kept(&self, path: &Path) -> Option<Kept>;
    fn user_there(&self) -> bool;
    /// The file of the clock at `place`, if the card is there.
    fn clock_file(&self, place: &str) -> Option<PathBuf>;
    /// The interface of the card at `place`: `known`, or what it is called now
    /// if its clock is another's by that name; `set`: how its stamps are.
    fn interface(&self, place: &str, known: &str, set: Option<Stamps>) -> Option<String>;
    fn stamps(&self, interface: &str) -> Option<Stamps>;
    fn put_stamps_back(&mut self, interface: &str, before: Stamps, set: Option<Stamps>)
        -> Restored;
    /// The rate that the clock at `place` is set to.
    fn rate(&self, place: &str) -> Option<i64>;
    fn set_rate(&mut self, place: &str, rate: i64) -> io::Result<()>;
    /// Gives a file its owner, group and mode.
    fn give(&mut self, path: &Path, rights: Rights) -> io::Result<()>;
}

/// This computer.
struct Here {
    /// Whether Ctrl-C stops the work between two steps: not on the way back.
    stops: bool,
}

/// On the way back, and to look.
fn here() -> Here {
    Here { stops: false }
}

impl Host for Here {
    fn at(&self, path: &str) -> PathBuf {
        path.into()
    }

    fn run(&mut self, program: &str, args: &[&str]) -> std::result::Result<String, String> {
        let mut command = careful::command(program);
        command.args(args);
        careful::run(command, COMMAND)
            .map_err(|said| format!("{program} {}: {said}", args.join(" ")))
    }

    fn may(&mut self, _what: &str) -> io::Result<()> {
        if self.stops && crate::stopped() {
            return Err(io::Error::other("stopped by you"));
        }
        Ok(())
    }

    fn goes_back(&mut self) {
        self.stops = false;
    }

    fn kept(&self, path: &Path) -> Option<Kept> {
        Kept::of(path)
    }

    fn user_there(&self) -> bool {
        let name = std::ffi::CString::new(USER).expect("no zero in it");
        // SAFETY: a string that ends; only whether an entry was found is used.
        unsafe { !libc::getpwnam(name.as_ptr()).is_null() }
    }

    fn clock_file(&self, place: &str) -> Option<PathBuf> {
        look::clock_at(place).map(|n| format!("/dev/ptp{n}").into())
    }

    fn interface(&self, place: &str, known: &str, set: Option<Stamps>) -> Option<String> {
        let named = look::interfaces_of(look::clock_at(place)?);
        look::which(named, known, &|name| {
            set.is_some() && self.stamps(name) == set
        })
    }

    fn rate(&self, place: &str) -> Option<i64> {
        check::clock_rate(look::clock_at(place)?).ok()
    }

    fn set_rate(&mut self, place: &str, rate: i64) -> io::Result<()> {
        let clock = look::clock_at(place).ok_or_else(|| io::Error::other("it has gone"))?;
        check::set_clock_rate(clock, rate)
    }

    fn stamps(&self, interface: &str) -> Option<Stamps> {
        let report = check::inspect_named(interface).ok()?;
        report.setting.ok().map(Stamps::from)
    }

    fn put_stamps_back(
        &mut self,
        interface: &str,
        before: Stamps,
        set: Option<Stamps>,
    ) -> Restored {
        check::put_setting_back(interface, before.into(), set.map(CardSetting::from))
    }

    fn give(&mut self, path: &Path, rights: Rights) -> io::Result<()> {
        std::os::unix::fs::chown(path, Some(rights.user), Some(rights.group))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(rights.mode))
    }
}

fn rights(path: &Path) -> Option<Rights> {
    let about = std::fs::metadata(path).ok()?;
    Some(Rights {
        user: about.uid(),
        group: about.gid(),
        mode: about.mode() & 0o7777,
    })
}

fn checksum(bytes: &[u8]) -> String {
    let sum = Sha256::digest(bytes);
    sum.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Why a step did not work.
type Failed = String;
type Step<T = ()> = std::result::Result<T, Failed>;

fn failed(path: &str) -> impl Fn(io::Error) -> Failed + '_ {
    move |error| format!("{path}: {error}")
}

/// One file with its contents.
struct Wanted {
    path: &'static str,
    mode: u32,
    bytes: Vec<u8>,
}

/// The unit. `clock_group`: the system's own group for clocks, where it has
/// one and the clock's file is given to it. `way`: every folder on the way to
/// the program, and the program.
fn unit(interface: &str, domain: u8, clock_group: Option<&str>, way: &[PathBuf]) -> String {
    let way: Vec<String> = way.iter().map(|at| at.display().to_string()).collect();
    let way = way.join(" ");
    let group = clock_group.map_or(String::new(), |g| format!("SupplementaryGroups={g}\n"));
    format!(
        "\
# Written by `anyway ptp audio on`; `sudo anyway ptp audio off` takes it back.
[Unit]
Description=Anyway: the network card's clock follows the audio leader
Documentation=https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/ptp-audio.md
After=network.target
# It never gives up: a card or a leader may come later.
StartLimitIntervalSec=0

[Service]
Type=notify
NotifyAccess=main
# Not a program that somebody else than root could have put there.
ExecStartPre=/bin/sh -c 'bad=$$(find {way} -maxdepth 0 ! -user 0 -print -o ! -type l -perm /022 -print) && test -z \"$$bad\" || {{ echo \"Not started: others than root may change $$bad\" >&2; exit 1; }}'
ExecStart={PROGRAM} ptp audio run --interface={interface} --domain={domain}
Restart=always
RestartSec=2
# PipeWire waits for an answer with no time limit: one that hangs is ended.
WatchdogSec=30
User={USER}
{group}\
# PTP's ports 319 and 320, and to switch the card's stamps on. Not
# CAP_SYS_TIME: the kernel keeps this service from the time of day.
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_NET_ADMIN
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_NET_ADMIN
NoNewPrivileges=yes
RuntimeDirectory={} {}
RuntimeDirectoryMode=0755
UMask=0022
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectHostname=yes
RestrictNamespaces=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
# Not ProtectClock=: it takes away the call that sets the card's clock too.

[Install]
WantedBy=multi-user.target
",
        service::STATE_FOLDER,
        service::SOCKET_FOLDER,
    )
}

/// The rule for this one card's clock: every program may read it, and the
/// service set it.
fn rule(place: &str, clock_group: Option<&str>) -> String {
    let group = match clock_group {
        Some(_) => String::new(),
        None => format!(", GROUP=\"{USER}\""),
    };
    format!(
        "# Written by `anyway ptp audio on`; `sudo anyway ptp audio off` takes it back.\n\
         SUBSYSTEM==\"ptp\", KERNELS==\"{place}\"{group}, MODE=\"0664\"\n"
    )
}

fn user() -> String {
    format!(
        "# Written by `anyway ptp audio on`; `sudo anyway ptp audio off` takes it back.\n\
         u {USER} - \"Anyway PTP audio\"\n"
    )
}

/// The name of group `id`, where it is one of the system's and not root's.
fn group_name(id: u32) -> Option<String> {
    if id == 0 {
        return None;
    }
    // SAFETY: getgrgid gives null or a group whose name is a string that
    // ends; it is copied before anything else is asked.
    let name = unsafe {
        let group = libc::getgrgid(id);
        if group.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*group).gr_name)
            .to_str()
            .ok()?
            .to_string()
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    (name != USER && name.bytes().all(plain)).then_some(name)
}

/// The files for `card` in `domain`, with this program's own `bytes`.
fn wanted(
    card: &Card,
    domain: u8,
    clock_group: Option<&str>,
    way: &[PathBuf],
    bytes: Vec<u8>,
) -> Vec<Wanted> {
    let file = |path, text: String| Wanted {
        path,
        mode: 0o644,
        bytes: text.into_bytes(),
    };
    vec![
        Wanted {
            path: PROGRAM,
            mode: 0o755,
            bytes,
        },
        file(USER_FILE, user()),
        file(RULE_FILE, rule(&card.place, clock_group)),
        file(UNIT_FILE, unit(&card.interface, domain, clock_group, way)),
    ]
}

/// `path` under the name it has for a while.
fn beside(host: &dyn Host, path: &str, name: &str) -> PathBuf {
    host.at(&format!("{path}{name}"))
}

/// Puts `bytes` in place whole, or not at all.
fn put(host: &mut dyn Host, path: &str, mode: u32, bytes: &[u8]) -> Step {
    prepare(host, path, mode, bytes)?;
    place(host, path)
}

/// Writes `bytes` beside `path`, whole and on the disk, or not at all.
fn prepare(host: &mut dyn Host, path: &str, mode: u32, bytes: &[u8]) -> Step {
    use std::os::unix::fs::OpenOptionsExt;
    host.may(path).map_err(failed(path))?;
    let new = beside(host, path, NEW);
    let write = || -> io::Result<()> {
        let _ = std::fs::remove_file(&new);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&new)?;
        file.write_all(bytes)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.sync_all()
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&new);
        failed(path)(error)
    })
}

/// Puts what [`prepare`] wrote in the place of `path`.
fn place(host: &mut dyn Host, path: &str) -> Step {
    host.may(path).map_err(failed(path))?;
    rename(&beside(host, path, NEW), &host.at(path)).map_err(failed(path))
}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)?;
    // So that the name stands too, should the power go.
    std::fs::File::open(to.parent().unwrap_or(Path::new("/")))?.sync_all()
}

fn write_list(host: &mut dyn Host, list: &Installed) -> Step {
    put(host, LIST, 0o644, list_text(list)?.as_bytes())
}

fn list_text(list: &Installed) -> Step<String> {
    let text = toml::to_string(list).map_err(|error| error.to_string())?;
    Ok(format!(
        "# What `anyway ptp audio on` set up. `sudo anyway ptp audio off` goes by it, and\n\
         # takes all of it back (also: sudo {PROGRAM} ptp audio off).\n{text}"
    ))
}

fn read_list(host: &dyn Host) -> Step<Option<Installed>> {
    let text = match std::fs::read_to_string(host.at(LIST)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(LIST)(error)),
    };
    let list: Installed =
        toml::from_str(&text).map_err(|error| format!("{LIST} cannot be read: {error}"))?;
    if list.form > FORM {
        return Err(format!(
            "{LIST} was written by a newer Anyway ({}): use that one",
            list.version
        ));
    }
    Ok(Some(list))
}

/// What is set up on this computer, if anything is.
pub(super) fn installed() -> Result<Option<Installed>> {
    Ok(read_list(&here())?)
}

/// The folders that are not there yet for `paths`, the outermost first.
fn missing_folders(host: &dyn Host, paths: &[&str]) -> Vec<String> {
    let mut missing = BTreeSet::new();
    for path in paths {
        let mut folder = Path::new(path).parent();
        while let Some(at) = folder.filter(|at| *at != Path::new("/")) {
            let text = at.to_str().unwrap_or_default();
            if host.at(text).exists() {
                break;
            }
            missing.insert(text.to_string());
            folder = at.parent();
        }
    }
    missing.into_iter().collect()
}

fn make_folder(host: &mut dyn Host, folder: &str) -> Step {
    use std::os::unix::fs::DirBuilderExt;
    host.may(folder).map_err(failed(folder))?;
    let real = host.at(folder);
    match std::fs::DirBuilder::new().mode(0o755).create(&real) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(failed(folder)(error)),
        Err(_) => Ok(()),
        Ok(()) => std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755))
            .map_err(failed(folder)),
    }
}

fn do_run(host: &mut dyn Host, program: &str, args: &[&str]) -> Step<String> {
    host.may(program).map_err(failed(program))?;
    host.run(program, args)
}

/// Whether the file at `path` is one that the list knows, or none is there.
fn is_ours(host: &dyn Host, path: &str, list: Option<&Installed>) -> Step<bool> {
    let bytes = match careful::plain(&host.at(path)) {
        Ok(Some(bytes)) => bytes,
        // A pipe or a device: nothing of ours, and nothing to read.
        Ok(None) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(failed(path)(error)),
    };
    let sum = checksum(&bytes);
    let known = list.into_iter().flat_map(|list| &list.files);
    Ok(known
        .filter(|file| file.path == path)
        .any(|file| file.sha256.contains(&sum)))
}

/// What came of [`install`].
#[derive(Debug, PartialEq, Eq)]
enum Done {
    /// It stood just so already.
    AsItWas,
    SetUp,
}

/// Refuses a `path` that another user than root could change, or a folder on
/// the way to it.
fn roots_alone(host: &dyn Host, path: &str) -> Step<Vec<PathBuf>> {
    let real = |at: &Path| host.at(&at.to_string_lossy());
    let way = careful::way_to(&real, path);
    match careful::not_roots_alone(&way, &|at| host.kept(at)) {
        Some(open) => Err(format!(
            "{} does not belong to root alone: another user could put a program of his own \
             where the service looks for its own. Give it back to root (chown root, chmod \
             go-w), or take it away",
            open.display()
        )),
        None => Ok(way),
    }
}

/// Whether another user could change the service's program: said by `status`.
fn program_in_danger(host: &dyn Host) -> Option<Failed> {
    roots_alone(host, PROGRAM).err()
}

/// What [`install`] did when it failed.
#[derive(Debug, PartialEq, Eq)]
enum Broken {
    /// Nothing was changed.
    Nothing(Failed),
    /// What was set up before is there again. Its own troubles, if any.
    AsBefore(Failed, Vec<Failed>),
    /// Some of a first set-up stands: to be taken back.
    Halfway(Failed),
}

/// Sets it up, or says what failed. One that was finished before stays, or
/// comes back.
fn install(
    host: &mut dyn Host,
    card: &Card,
    domain: u8,
    program: Vec<u8>,
) -> std::result::Result<Done, Broken> {
    // One before was broken off half-way over a set-up that worked.
    if beside(host, LIST, OLD).exists() {
        let troubles = go_back(host);
        if !troubles.is_empty() {
            return Err(Broken::Nothing(troubles.join("; ")));
        }
    }
    let before = read_list(host).map_err(Broken::Nothing)?;
    let works = before.as_ref().is_some_and(|before| before.finished);
    let mut changed = false;
    let result = change(host, card, domain, program, before, &mut changed);
    result.map_err(|why| {
        host.goes_back();
        if works && beside(host, LIST, OLD).exists() {
            let troubles = go_back(host);
            Broken::AsBefore(why, troubles)
        } else if changed {
            Broken::Halfway(why)
        } else {
            Broken::Nothing(why)
        }
    })
}

/// Every path that the list and the one before it name, and those of this
/// version.
fn all_paths(lists: &[Option<&Installed>]) -> BTreeSet<String> {
    let files = lists.iter().flatten().flat_map(|list| &list.files);
    let mut all: BTreeSet<String> = files.map(|file| file.path.clone()).collect();
    all.extend([PROGRAM, USER_FILE, RULE_FILE, UNIT_FILE].map(String::from));
    all
}

/// Puts back the set-up that an `on` found and did not get to the end of
/// changing, and starts it again. Needs no room on the disk. What did not work.
fn go_back(host: &mut dyn Host) -> Vec<Failed> {
    let mut troubles = Vec::new();
    let now = read_list(host).ok().flatten();
    let old: Option<Installed> = std::fs::read_to_string(beside(host, LIST, OLD))
        .ok()
        .and_then(|text| toml::from_str(&text).ok());
    for path in all_paths(&[now.as_ref(), old.as_ref()]) {
        let _ = std::fs::remove_file(beside(host, &path, NEW));
        let kept = beside(host, &path, OLD);
        let in_old = old.iter().flat_map(|old| &old.files);
        let done = if std::fs::symlink_metadata(&kept).is_ok() {
            let done = host
                .may(&path)
                .and_then(|()| rename(&kept, &host.at(&path)))
                .map_err(failed(&path));
            if done.is_ok() {
                // Two names of one file, when it was not changed yet, both stay.
                let _ = std::fs::remove_file(&kept);
            }
            done
        } else if in_old.into_iter().any(|file| file.path == path) {
            Ok(())
        } else if is_ours(host, &path, now.as_ref()) == Ok(true) {
            take(host, &path)
        } else {
            Ok(())
        };
        troubles.extend(done.err());
    }
    let _ = std::fs::remove_file(beside(host, LIST, NEW));
    for (program, args) in [
        ("systemd-sysusers", &[USER_FILE][..]),
        ("udevadm", &["control", "--reload"]),
        ("systemctl", &["daemon-reload"]),
        ("systemctl", &["enable", UNIT]),
        ("systemctl", &["restart", UNIT]),
    ] {
        troubles.extend(do_run(host, program, args).err());
    }
    // Last: until then the next `on` or `off` finds what there is to do.
    if troubles.is_empty() {
        let list = beside(host, LIST, OLD);
        let done = host
            .may(LIST)
            .and_then(|()| rename(&list, &host.at(LIST)))
            .map_err(failed(LIST));
        if done.is_ok() {
            let _ = std::fs::remove_file(&list);
        }
        troubles.extend(done.err());
    }
    troubles
}

/// Keeps every file of a set-up that works under another name.
fn keep_old(host: &mut dyn Host, files: &[Wanted]) -> Step {
    for path in std::iter::once(LIST).chain(files.iter().map(|file| file.path)) {
        host.may(path).map_err(failed(path))?;
        let kept = beside(host, path, OLD);
        // One of an earlier `on` that came to its end.
        let _ = std::fs::remove_file(&kept);
        match std::fs::hard_link(host.at(path), &kept) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(failed(path)(error))
            }
            _ => {}
        }
    }
    Ok(())
}

/// The old files go, the list first.
fn forget_old(host: &dyn Host, paths: impl IntoIterator<Item = String>) {
    let _ = std::fs::remove_file(beside(host, LIST, OLD));
    for path in paths {
        let _ = std::fs::remove_file(beside(host, &path, OLD));
    }
}

/// [`install`]'s work. `changed`: whether anything of it stands.
fn change(
    host: &mut dyn Host,
    card: &Card,
    domain: u8,
    program: Vec<u8>,
    before: Option<Installed>,
    changed: &mut bool,
) -> Step<Done> {
    if let Some(other) = before.as_ref().filter(|b| b.interface != card.interface) {
        return Err(other_card(other));
    }
    let clock = host.clock_file(&card.place);
    let clock = clock.ok_or("the card's clock has gone")?;
    let rights_now = rights(&clock).ok_or("the card's clock has gone")?;
    // As it was before the first `on`; but another card in this place, or a
    // place that changed, is looked at afresh.
    let known = before.as_ref().filter(|b| b.place == card.place);
    let rights_before = known.and_then(|b| b.rights_before).unwrap_or(rights_now);
    let clock_group = group_name(rights_before.group);
    let way = roots_alone(host, PROGRAM)?;
    let files = wanted(card, domain, clock_group.as_deref(), &way, program);
    for path in files.iter().map(|file| file.path).chain([LIST]) {
        roots_alone(host, path)?;
    }
    for file in &files {
        if !is_ours(host, file.path, before.as_ref())? {
            return Err(match before {
                Some(_) => format!(
                    "{} was changed by hand. Put your change aside, take the set-up back \
                     (sudo anyway ptp audio off), and set it up again",
                    file.path
                ),
                None => format!("{} is there already, and is not from here", file.path),
            });
        }
    }
    let new: Vec<Listed> = files
        .iter()
        .map(|file| Listed {
            path: file.path.into(),
            sha256: vec![checksum(&file.bytes)],
        })
        .collect();
    let mut list = Installed {
        form: FORM,
        version: env!("CARGO_PKG_VERSION").into(),
        finished: true,
        interface: card.interface.clone(),
        domain,
        place: card.place.clone(),
        user_made: before.as_ref().map_or(!host.user_there(), |b| b.user_made),
        folders: missing_folders(
            host,
            &[LIST, PROGRAM, USER_FILE, RULE_FILE, UNIT_FILE, UNIT_LINK],
        ),
        stamps_before: known.map_or(card.setting.into(), |b| b.stamps_before),
        stamps_set: known.and_then(|b| b.stamps_set),
        rights_before: Some(rights_before),
        rate_before: known.map_or_else(|| host.rate(&card.place), |b| b.rate_before),
        files: new.clone(),
    };
    if let Some(before) = &before {
        let more = before.folders.iter().filter(|f| !list.folders.contains(f));
        let more: Vec<String> = more.cloned().collect();
        list.folders.extend(more);
        list.folders.sort();
        let all_there = new.iter().all(|file| host.at(&file.path).exists());
        if *before == list && all_there && is_active(host) {
            return Ok(Done::AsItWas);
        }
    }

    let works = before.as_ref().is_some_and(|before| before.finished);
    if works {
        // All that needs room on the disk, while nothing has been touched.
        let mut write = || -> Step {
            for file in &files {
                if host.at(file.path).parent().is_some_and(Path::exists) {
                    prepare(host, file.path, file.mode, &file.bytes)?;
                }
            }
            keep_old(host, &files)
        };
        if let Err(why) = write() {
            for file in &files {
                let _ = std::fs::remove_file(beside(host, file.path, NEW));
            }
            forget_old(host, files.iter().map(|file| file.path.to_string()));
            return Err(why);
        }
    }

    // First the list, with every checksum that a file may have from here on.
    let list_folder = Path::new(LIST).parent().and_then(Path::to_str);
    if let Some(folder) = list_folder.filter(|f| list.folders.iter().any(|l| l == f)) {
        make_folder(host, folder)?;
        *changed = true;
    }
    list.finished = false;
    for file in &mut list.files {
        let old = before.iter().flat_map(|b| &b.files);
        for old in old.filter(|old| old.path == file.path) {
            file.sha256.extend(old.sha256.iter().cloned());
        }
        file.sha256.sort();
        file.sha256.dedup();
    }
    if let Err(why) = write_list(host, &list) {
        tidy(host);
        *changed = host.at(LIST).exists() && !works;
        return Err(why);
    }
    *changed = true;
    for folder in list.folders.clone() {
        make_folder(host, &folder)?;
    }
    for file in &files {
        if !beside(host, file.path, NEW).exists() {
            prepare(host, file.path, file.mode, &file.bytes)?;
        }
        place(host, file.path)?;
    }
    // A system with SELinux in its kernel and no tools for it has no policy.
    let labels = [
        "/usr/sbin/restorecon",
        "/usr/bin/restorecon",
        "/sbin/restorecon",
    ];
    if host.at(SELINUX).exists() && labels.iter().any(|tool| host.at(tool).exists()) {
        // By the policy, and not as the folder around it: so it stays when the
        // system is labelled anew.
        do_run(host, "restorecon", &["-R", PROGRAM_FOLDER])?;
    }
    // The user before the rule, which names its group.
    do_run(host, "systemd-sysusers", &[USER_FILE])?;
    do_run(host, "udevadm", &["control", "--reload"])?;
    let name = clock.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let device = format!("/sys/class/ptp/{name}");
    do_run(
        host,
        "udevadm",
        &["trigger", "--action=change", "--settle", &device],
    )?;
    if rights(&clock).is_none_or(|now| now.mode & 0o777 != 0o664) {
        return Err(format!(
            "the rule for {} did not work: its rights are not as they should be",
            clock.display()
        ));
    }
    do_run(host, "systemctl", &["daemon-reload"])?;
    do_run(host, "systemctl", &["enable", UNIT])?;
    // It comes back once the service runs and answers.
    do_run(host, "systemctl", &["restart", UNIT])?;
    list.files = new;
    list.finished = true;
    write_list(host, &list)?;
    forget_old(host, all_paths(&[before.as_ref()]));
    Ok(Done::SetUp)
}

fn other_card(installed: &Installed) -> Failed {
    format!(
        "it is set up already, on {}: one card at a time. Take that back first: sudo anyway ptp \
         audio off",
        installed.interface
    )
}

/// Once the service runs: how the card's stamps are set by it, for the way
/// back.
fn note_stamps(host: &mut dyn Host) -> Step {
    let Some(mut list) = read_list(host)? else {
        return Ok(());
    };
    let now = host.stamps(&list.interface);
    if now.is_none_or(|now| now == list.stamps_before || Some(now) == list.stamps_set) {
        return Ok(());
    }
    list.stamps_set = now;
    write_list(host, &list)
}

fn is_active(host: &mut dyn Host) -> bool {
    host.run("systemctl", &["is-active", UNIT]).is_ok()
}

/// What `off` did and what it left.
#[derive(Debug, Default)]
struct TakenBack {
    /// What stays, and why: to be said.
    left: Vec<String>,
    /// What did not work: `off` can be run again.
    failed: Vec<Failed>,
}

/// Takes back what the list holds. Goes on past what does not work, but for
/// a service that does not stop; the list goes only when all is done.
fn remove(host: &mut dyn Host, list: &Installed) -> TakenBack {
    let mut done = TakenBack::default();
    // What systemd shows of a unit it does not know is "inactive" too.
    let state = host.run("systemctl", &["show", "-P", "ActiveState", UNIT]);
    let runs = !matches!(state.as_deref(), Ok("inactive" | "failed"));
    if runs {
        if let Err(why) = do_run(host, "systemctl", &["stop", UNIT]) {
            done.failed.push(why);
            return done;
        }
    }
    if host.at(UNIT_FILE).exists() && std::fs::symlink_metadata(host.at(UNIT_LINK)).is_ok() {
        if let Err(why) = do_run(host, "systemctl", &["disable", UNIT]) {
            done.failed.push(why);
        }
    }
    // Before anything that needs the card, and while its name is known.
    let clock = host.clock_file(&list.place);
    let called = host.interface(&list.place, &list.interface, list.stamps_set);
    // With another program on the card, the clock is that one's too.
    let mut ours = true;
    match called.as_ref().filter(|_| clock.is_some()) {
        Some(name) => match host.put_stamps_back(name, list.stamps_before, list.stamps_set) {
            Restored::Untouched | Restored::PutBack => {}
            Restored::LeftOn => {
                ours = false;
                done.left.push(format!(
                    "The stamps of {name} stay switched on, and its clock at its rate: another \
                     PTP program runs here and may use them."
                ));
            }
            Restored::LeftToAnother => {
                ours = false;
                done.left.push(format!(
                    "The stamps of {name} stay as they are, and its clock at its rate: something \
                     else has set them since."
                ));
            }
            Restored::Failed(_) => done.left.push(format!(
                "The stamps of {name} could not be switched back. They do no harm, and are off \
                 after the next start of the computer."
            )),
        },
        None if clock.is_some() => done.left.push(format!(
            "The network card is not called {} any more, and which name is its own could not be \
             told: its stamps stay switched on. They do no harm, and are off after the next start \
             of the computer.",
            list.interface
        )),
        None => done.left.push(format!(
            "The network card {} is not there: nothing was left to put back on it.",
            list.interface
        )),
    }
    if let Some(rate) = list.rate_before.filter(|_| ours && clock.is_some()) {
        let put = host
            .may("the clock's rate")
            .and_then(|()| host.set_rate(&list.place, rate));
        match put {
            Ok(()) => {}
            // The kernel lets nobody set it then, and trying again would not
            // help.
            Err(error) if error.kind() == io::ErrorKind::ResourceBusy => done.left.push(
                "The clock of the network card keeps the rate it has: virtual clocks run on it, \
                 and while they do the system lets nobody set it. It does no harm."
                    .into(),
            ),
            Err(error) => done
                .failed
                .push(failed("the rate of the card's clock")(error)),
        }
    }

    let mut paths: Vec<&str> = list.files.iter().map(|file| file.path.as_str()).collect();
    // The program last: the others say how to call it.
    paths.sort_by_key(|path| *path == PROGRAM);
    let mut kept_user = false;
    for path in paths {
        for name in [NEW, OLD] {
            let _ = std::fs::remove_file(beside(host, path, name));
        }
        match is_ours(host, path, Some(list)) {
            Ok(true) => {
                if let Err(why) = take(host, path) {
                    done.failed.push(why);
                }
            }
            Ok(false) => {
                kept_user |= path == UNIT_FILE || path == RULE_FILE;
                done.left
                    .push(format!("{path} was changed by hand, and stays."));
            }
            Err(why) => done.failed.push(why),
        }
    }
    // Left when the unit went without systemctl.
    let link = host.at(UNIT_LINK);
    if !host.at(UNIT_FILE).exists() && std::fs::symlink_metadata(&link).is_ok() {
        if let Err(why) = take(host, UNIT_LINK) {
            done.failed.push(why);
        }
    }
    for (program, args) in [
        ("systemctl", ["daemon-reload", ""]),
        ("udevadm", ["control", "--reload"]),
    ] {
        let args: Vec<&str> = args.into_iter().filter(|arg| !arg.is_empty()).collect();
        if let Err(why) = do_run(host, program, &args) {
            done.failed.push(why);
        }
    }
    // Only one that failed is remembered; none is no fault.
    let _ = host.run("systemctl", &["reset-failed", UNIT]);
    if let (Some(clock), Some(before)) = (&clock, list.rights_before) {
        let now = rights(clock);
        // As the rule set it, or half so.
        let ours = now.is_some_and(|now| now.user == before.user && now.mode & 0o777 == 0o664);
        if ours && now != Some(before) && !host.at(RULE_FILE).exists() {
            let put = host
                .may("the clock's file")
                .and_then(|()| host.give(clock, before));
            if let Err(error) = put {
                done.failed
                    .push(failed(&clock.display().to_string())(error));
            }
        }
    }
    if list.user_made && host.user_there() {
        if kept_user {
            done.left.push(format!(
                "The user {USER} stays: a file that you changed names it."
            ));
        } else if let Err(why) = do_run(host, "userdel", &[USER]) {
            done.failed.push(why);
        }
    }
    for name in [NEW, OLD] {
        let _ = std::fs::remove_file(beside(host, LIST, name));
    }
    if !done.failed.is_empty() {
        return done;
    }
    if let Err(why) = take(host, LIST) {
        done.failed.push(why);
        return done;
    }
    // systemd made it for the service's folder in it, and leaves it.
    let _ = std::fs::remove_dir(host.at("/run/anyway"));
    // The innermost first; one that somebody else uses is not empty.
    for folder in list.folders.iter().rev() {
        let _ = std::fs::remove_dir(host.at(folder));
    }
    done
}

/// Removes what stands without a list: `on` was broken off before it wrote
/// one, so nothing else was changed.
fn tidy(host: &dyn Host) {
    if host.at(LIST).exists() {
        return;
    }
    let _ = std::fs::remove_file(beside(host, LIST, NEW));
    if let Some(folder) = Path::new(LIST).parent().and_then(Path::to_str) {
        // Only if nothing is in it.
        let _ = std::fs::remove_dir(host.at(folder));
    }
}

fn take(host: &mut dyn Host, path: &str) -> Step {
    host.may(path).map_err(failed(path))?;
    match std::fs::remove_file(host.at(path)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(failed(path)(error)),
        _ => Ok(()),
    }
}

// ----------------------------------------------------------------- the commands

/// What `on` would do for `card`, as it is said before it asks.
pub(super) fn would_do(card: &Card) -> String {
    format!(
        "This would:\n  \
           let the clock of {} follow the leader, from every start of this computer\n  \
           add a user \"{USER}\" and a service \"{}\"\n  \
           let every program on this computer read {}\n  \
           copy this program to {PROGRAM}, where only root can change it\n  \
           write 4 files in all, listed in {LIST}\n\
         It never sets this computer's time of day: the service has no right to.\n\
         Undo:  sudo anyway ptp audio off",
        card.interface,
        UNIT.trim_end_matches(".service"),
        card.device(),
    )
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Held while things are changed ([`Alone`]).
const ALONE: &str = "/run/anyway-ptp-audio.lock";

fn alone() -> Result<Alone> {
    Alone::take(Path::new(ALONE))?
        .ok_or_else(|| "another anyway ptp audio on or off works right now".into())
}

fn asked_yes() -> io::Result<bool> {
    write!(io::stdout(), "Go on? [y/N] ")?;
    io::stdout().flush()?;
    let mut input = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd, as said. Ctrl-C is looked for ten times a second.
    while unsafe { libc::poll(&mut input, 1, 100) } <= 0 {
        if crate::stopped() {
            tell!();
            return Ok(false);
        }
    }
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    let answer = answer.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// `anyway ptp audio on`.
pub(super) fn on_command(name: Option<String>, domain: Option<u8>, yes: bool) -> Result<i32> {
    if !is_root() {
        return Err("setting it up needs root: sudo anyway ptp audio on".into());
    }
    if !Path::new("/run/systemd/system").is_dir() {
        return Err("setting it up needs systemd, which does not run here".into());
    }
    if !yes && !io::stdin().is_terminal() {
        return Err("nobody can be asked here: give --yes once you know what it does".into());
    }
    let before = installed()?;
    if let (Some(before), Some(name)) = (&before, &name) {
        if *name != before.interface {
            return Err(other_card(before).into());
        }
    }
    let name = name.or(before.as_ref().map(|b| b.interface.clone()));
    let domain = domain.or(before.as_ref().map(|b| b.domain)).unwrap_or(0);
    let looked = look::look(name, domain, before.is_some());
    tell!("{}", looked.text.trim_end_matches('\n'));
    tell!();
    let Some(card) = looked.card else {
        tell!("Nothing was changed.");
        return Ok(3);
    };
    tell!("{}", would_do(&card));
    if crate::stopped() || !yes && !asked_yes()? {
        tell!("Nothing was changed.");
        return Ok(1);
    }
    let program = std::fs::read("/proc/self/exe")?;
    // Only from here on: neither the look nor the wait below may keep an `off`
    // from its work.
    let working = alone()?;
    let mut host = Here { stops: true };
    match install(&mut host, &card, domain, program) {
        Ok(Done::AsItWas) => tell!("It was set up like this already."),
        Ok(Done::SetUp) => tell!("Set up."),
        Err(broken) => return say_broken(broken),
    }
    drop(working);
    let ready = wait_until_it_follows();
    // While an `off` works, there is nothing to note any more.
    if let Ok(_working) = alone() {
        note_stamps(&mut here())?;
    }
    tell!(
        "\n{}",
        words::to_copy(&card.interface, &card.device(), service::SOCKET)
    );
    Ok(if ready { 0 } else { 3 })
}

/// Says why `on` did not work and what stands now, and takes back what stands
/// half-way.
fn say_broken(broken: Broken) -> Result<i32> {
    let (Broken::Nothing(why) | Broken::AsBefore(why, _) | Broken::Halfway(why)) = &broken;
    tell!("It did not work: {}", shown(why));
    match broken {
        Broken::Nothing(_) if installed()?.is_some() => {
            tell!(
                "What was set up before is not touched. To take it back: sudo anyway ptp audio off"
            );
        }
        Broken::Nothing(_) => tell!("Nothing was changed."),
        Broken::AsBefore(_, troubles) if troubles.is_empty() => {
            tell!("What was set up before is back in its place, and runs.");
        }
        Broken::AsBefore(_, troubles) => {
            for why in &troubles {
                tell!("! This did not work either: {}", shown(why));
            }
            tell!(
                "What was set up before is not wholly back. Try again: sudo anyway ptp audio on. \
                 Or take all of it back: sudo anyway ptp audio off"
            );
        }
        Broken::Halfway(_) => {
            tell!("The service's own words: journalctl -u {UNIT}");
            if let Some(list) = installed()? {
                take_back(&list)?;
            }
        }
    }
    Ok(1)
}

/// Waits until the card's clock follows, saying what it waits for.
fn wait_until_it_follows() -> bool {
    let end = Instant::now() + WAIT;
    let mut said = String::new();
    while !crate::stopped() {
        let (ready, waits) = match standing() {
            Standing::Clock(clock) if clock.ready => {
                tell!("\n{}", clock.text);
                return true;
            }
            Standing::Clock(clock) if Instant::now() >= end => {
                tell!("\n{}", clock.text);
                break;
            }
            Standing::Clock(clock) => (clock.ready, clock.waits),
            Standing::Waits(lines) => (false, lines),
            Standing::Nothing => (false, "Waiting: the service starts.".into()),
        };
        if !ready && said != waits {
            tell!("{waits}");
            said = waits;
        }
        if Instant::now() >= end {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    tell!(
        "The card's clock does not follow yet. The service goes on by itself: anyway ptp audio \
         status."
    );
    false
}

/// How the service stands.
enum Standing {
    /// A clock runs in it, and says so itself.
    Clock(ptp_status::Shown),
    /// It waits for something before it can start one.
    Waits(String),
    Nothing,
}

fn standing() -> Standing {
    if let Some(clock) = ptp_status::of_program(service::PROGRAM) {
        return Standing::Clock(clock);
    }
    match service::waits_for() {
        Some(stop) => Standing::Waits(shown_lines(&stop.lines())),
        None => Standing::Nothing,
    }
}

fn shown_lines(text: &str) -> String {
    let lines: Vec<String> = text.lines().map(|line| shown(line).to_string()).collect();
    lines.join("\n")
}

/// The first line of `status` while no clock runs in the service.
const NOT_FOLLOWING: &str = "The network card's clock follows no leader now.";

/// `anyway ptp audio status`: first how the card's clock stands.
pub(super) fn status_command() -> Result<i32> {
    let Some(list) = installed()? else {
        tell!("Nothing is set up here. To look at what it would do: anyway ptp audio");
        return Ok(1);
    };
    let code = if is_active(&mut here()) {
        match standing() {
            Standing::Clock(clock) => {
                tell!("{}", clock.text);
                let here = words::utc_here();
                let card = look::clock_at(&list.place)
                    .filter(|_| clock.card.is_some() && !clock.names_the_date);
                let time = card.and_then(|card| check::clock_time(card).ok());
                if let Some(line) = time.and_then(|time| words::odd_date(time, here)) {
                    tell!("{line}");
                }
                if clock.ready {
                    0
                } else {
                    3
                }
            }
            Standing::Waits(lines) => {
                tell!("{NOT_FOLLOWING}\n{lines}");
                3
            }
            Standing::Nothing => {
                tell!("{NOT_FOLLOWING}\n  The service has just started. Ask again in a moment.");
                3
            }
        }
    } else {
        tell!(
            "{NOT_FOLLOWING}\n! The service does not run.\n  Its own words: journalctl -u {UNIT}"
        );
        1
    };
    if !list.finished {
        tell!(
            "! Setting it up was broken off.\n  Set it up again (sudo anyway ptp audio on), or \
             take it back (sudo anyway ptp audio off)."
        );
    }
    if let Some(why) = program_in_danger(&here()) {
        tell!("! The service is not safe, and does not start again as it is.\n  {why}.");
    }
    let copy = careful::plain(Path::new(PROGRAM))
        .ok()
        .flatten()
        .map(|bytes| checksum(&bytes));
    let own = std::fs::read("/proc/self/exe").ok().map(|b| checksum(&b));
    if copy != own {
        tell!(
            "- The service runs a copy of Anyway {}, and this command is another one ({}).\n  To \
             give the service this one: sudo anyway ptp audio on",
            shown(&list.version),
            env!("CARGO_PKG_VERSION")
        );
    }
    Ok(code)
}

fn take_back(list: &Installed) -> Result<bool> {
    let done = remove(&mut here(), list);
    for line in &done.left {
        tell!("- {}", shown(line));
    }
    if done.failed.is_empty() {
        tell!(
            "{} that anyway ptp audio on set up is taken back. The card's clock keeps the time it \
             has until something sets it. What you wrote into PipeWire's settings is still there.",
            if done.left.is_empty() {
                "Everything"
            } else {
                "All else"
            }
        );
        return Ok(true);
    }
    for why in &done.failed {
        tell!("! This did not work: {}", shown(why));
    }
    tell!("The rest is taken back. Try again: sudo anyway ptp audio off");
    Ok(false)
}

/// `anyway ptp audio off`.
pub(super) fn off_command() -> Result<i32> {
    if !is_root() {
        return Err("taking it back needs root: sudo anyway ptp audio off".into());
    }
    // Never waits for one that hangs.
    let _alone = Alone::take_over(Path::new(ALONE))?;
    let Some(list) = installed()? else {
        tidy(&here());
        tell!("Nothing is set up here.");
        return Ok(0);
    };
    Ok(if take_back(&list)? { 0 } else { 1 })
}

#[cfg(test)]
mod tests;
