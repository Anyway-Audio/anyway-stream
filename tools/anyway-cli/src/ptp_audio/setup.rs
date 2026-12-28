// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `on` and `off`: the files of the service, the list of what was done, and
//! the way back.
//!
//! The list ([`LIST`]) is written before anything else and removed last. It
//! holds each file with the checksums it may have, and how things were
//! before; so `off` can take back a set-up that was broken off anywhere, by a
//! fault, a kill or a power cut, whichever version of this program wrote it.

use std::collections::BTreeSet;
use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyway_stream::proto::text::shown;
use anyway_stream::timestamping::check::{self, Restored};
use anyway_stream::timestamping::CardSetting;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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
    fn user_there(&self) -> bool;
    /// The file of the clock at `place`, if the card is there.
    fn clock_file(&self, place: &str) -> Option<PathBuf>;
    fn stamps(&self, interface: &str) -> Option<Stamps>;
    fn put_stamps_back(&mut self, interface: &str, before: Stamps, set: Option<Stamps>)
        -> Restored;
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
        let done = Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("{program}: {error}"))?;
        if done.status.success() {
            return Ok(String::from_utf8_lossy(&done.stdout).trim().to_string());
        }
        let said = String::from_utf8_lossy(&done.stderr).trim().to_string();
        Err(format!("{program} {}: {said}", args.join(" ")))
    }

    fn may(&mut self, _what: &str) -> io::Result<()> {
        if self.stops && crate::stopped() {
            return Err(io::Error::other("stopped by you"));
        }
        Ok(())
    }

    fn user_there(&self) -> bool {
        let name = std::ffi::CString::new(USER).expect("no zero in it");
        // SAFETY: a string that ends; only whether an entry was found is used.
        unsafe { !libc::getpwnam(name.as_ptr()).is_null() }
    }

    fn clock_file(&self, place: &str) -> Option<PathBuf> {
        look::clock_at(place).map(|n| format!("/dev/ptp{n}").into())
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
/// one and the clock's file is given to it.
fn unit(interface: &str, domain: u8, clock_group: Option<&str>) -> String {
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
ExecStart={PROGRAM} ptp audio run --interface {interface} --domain {domain}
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
fn wanted(card: &Card, domain: u8, clock_group: Option<&str>, bytes: Vec<u8>) -> Vec<Wanted> {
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
        file(UNIT_FILE, unit(&card.interface, domain, clock_group)),
    ]
}

/// Puts `bytes` in place whole, or not at all.
fn put(host: &mut dyn Host, path: &str, mode: u32, bytes: &[u8]) -> Step {
    use std::os::unix::fs::OpenOptionsExt;
    host.may(path).map_err(failed(path))?;
    let real = host.at(path);
    let new = host.at(&format!("{path}{NEW}"));
    let write = || -> io::Result<()> {
        let _ = std::fs::remove_file(&new);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&new)?;
        file.write_all(bytes)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        std::fs::rename(&new, &real)?;
        // So that the name stands too, should the power go.
        std::fs::File::open(real.parent().unwrap_or(Path::new("/")))?.sync_all()
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&new);
        failed(path)(error)
    })
}

fn write_list(host: &mut dyn Host, list: &Installed) -> Step {
    let text = toml::to_string(list).map_err(|error| error.to_string())?;
    let text = format!(
        "# What `anyway ptp audio on` set up. `sudo anyway ptp audio off` goes by it, and\n\
         # takes all of it back (also: sudo {PROGRAM} ptp audio off).\n{text}"
    );
    put(host, LIST, 0o644, text.as_bytes())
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
    host.may(folder).map_err(failed(folder))?;
    let real = host.at(folder);
    match std::fs::create_dir(&real) {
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
    let bytes = match std::fs::read(host.at(path)) {
        Ok(bytes) => bytes,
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

/// Sets it up, or says what failed; nothing is taken back here.
fn install(host: &mut dyn Host, card: &Card, domain: u8, program: Vec<u8>) -> Step<Done> {
    let before = read_list(host)?;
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
    let files = wanted(card, domain, clock_group.as_deref(), program);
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

    // First the list, with every checksum that a file may have from here on.
    let list_folder = Path::new(LIST).parent().and_then(Path::to_str);
    if let Some(folder) = list_folder.filter(|f| list.folders.iter().any(|l| l == f)) {
        make_folder(host, folder)?;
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
    write_list(host, &list).inspect_err(|_| tidy(host))?;
    for folder in list.folders.clone() {
        make_folder(host, &folder)?;
    }
    for file in &files {
        put(host, file.path, file.mode, &file.bytes)?;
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
    match &clock {
        Some(_) => match host.put_stamps_back(&list.interface, list.stamps_before, list.stamps_set)
        {
            Restored::Untouched | Restored::PutBack => {}
            Restored::LeftOn => done.left.push(format!(
                "The stamps of {} stay switched on: another PTP program runs here and may use \
                 them.",
                list.interface
            )),
            Restored::LeftToAnother => done.left.push(format!(
                "The stamps of {} stay as they are: something else has set them since.",
                list.interface
            )),
            Restored::Failed(_) => done.left.push(format!(
                "The stamps of {} could not be switched back. They do no harm, and are off after \
                 the next start of the computer.",
                list.interface
            )),
        },
        None => done.left.push(format!(
            "The network card {} is not there: nothing was left to put back on it.",
            list.interface
        )),
    }

    let mut paths: Vec<&str> = list.files.iter().map(|file| file.path.as_str()).collect();
    // The program last: the others say how to call it.
    paths.sort_by_key(|path| *path == PROGRAM);
    let mut kept_user = false;
    for path in paths {
        let _ = std::fs::remove_file(host.at(&format!("{path}{NEW}")));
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
    let _ = std::fs::remove_file(host.at(&format!("{LIST}{NEW}")));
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
    let _ = std::fs::remove_file(host.at(&format!("{LIST}{NEW}")));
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

/// Holds off a second `on` or `off` while this one works. In a file that only
/// root can open, so that nobody else can hold it.
struct Alone(std::fs::File);

const ALONE: &str = "/run/anyway-ptp-audio.lock";

fn alone() -> Result<Alone> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    let file = options
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(ALONE)?;
    match file.try_lock() {
        Ok(()) => Ok(Alone(file)),
        Err(_) => Err("another anyway ptp audio on or off works right now".into()),
    }
}

impl Drop for Alone {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(ALONE);
        let _ = self.0.unlock();
    }
}

fn asked_yes() -> io::Result<bool> {
    print!("Go on? [y/N] ");
    io::stdout().flush()?;
    let mut input = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd, as said. Ctrl-C is looked for ten times a second.
    while unsafe { libc::poll(&mut input, 1, 100) } <= 0 {
        if crate::stopped() {
            println!();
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
    let _alone = alone()?;
    let before = installed()?;
    if let (Some(before), Some(name)) = (&before, &name) {
        if *name != before.interface {
            return Err(other_card(before).into());
        }
    }
    let name = name.or(before.as_ref().map(|b| b.interface.clone()));
    let domain = domain.or(before.as_ref().map(|b| b.domain)).unwrap_or(0);
    let looked = look::look(name, domain, before.is_some());
    print!("{}", looked.text);
    println!();
    let Some(card) = looked.card else {
        println!("Nothing was changed.");
        return Ok(3);
    };
    println!("{}", would_do(&card));
    if crate::stopped() || !yes && !asked_yes()? {
        println!("Nothing was changed.");
        return Ok(1);
    }
    let program = std::fs::read("/proc/self/exe")?;
    let mut host = Here { stops: true };
    match install(&mut host, &card, domain, program) {
        Ok(Done::AsItWas) => println!("It was set up like this already."),
        Ok(Done::SetUp) => println!("Set up."),
        Err(why) => {
            println!("It did not work: {}", shown(&why));
            // What stood before this `on`, if anything did, is not touched
            // before the list is.
            match read_list(&host)? {
                Some(list) if !list.finished => {
                    println!("The service's own words: journalctl -u {UNIT}");
                    return take_back(&list).map(|_| 1);
                }
                _ => println!("Nothing was changed."),
            }
            return Ok(1);
        }
    }
    let ready = wait_until_it_follows();
    note_stamps(&mut here())?;
    println!(
        "\n{}",
        words::to_copy(&card.interface, &card.device(), service::SOCKET)
    );
    Ok(if ready { 0 } else { 3 })
}

/// Waits until the card's clock follows, saying what it waits for.
fn wait_until_it_follows() -> bool {
    let end = Instant::now() + WAIT;
    let mut said = String::new();
    while !crate::stopped() {
        let (ready, waits) = match standing() {
            Standing::Clock(clock) if clock.ready => {
                println!("\n{}", clock.text);
                return true;
            }
            Standing::Clock(clock) if Instant::now() >= end => {
                println!("\n{}", clock.text);
                break;
            }
            Standing::Clock(clock) => (clock.ready, clock.waits),
            Standing::Waits(lines) => (false, lines),
            Standing::Nothing => (false, "Waiting: the service starts.".into()),
        };
        if !ready && said != waits {
            println!("{waits}");
            said = waits;
        }
        if Instant::now() >= end {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!(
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

/// `anyway ptp audio status`.
pub(super) fn status_command() -> Result<i32> {
    let Some(list) = installed()? else {
        println!("Nothing is set up here. To look at what it would do: anyway ptp audio");
        return Ok(1);
    };
    if !list.finished {
        println!("! Setting it up was broken off.\n  Take it back: sudo anyway ptp audio off");
    }
    let code = if is_active(&mut here()) {
        match standing() {
            Standing::Clock(clock) => {
                println!("{}", clock.text);
                if clock.ready {
                    0
                } else {
                    3
                }
            }
            Standing::Waits(lines) => {
                println!("{lines}");
                3
            }
            Standing::Nothing => {
                println!("The service has just started. Ask again in a moment.");
                3
            }
        }
    } else {
        println!("! The service does not run.\n  Its own words: journalctl -u {UNIT}");
        1
    };
    let copy = std::fs::read(PROGRAM).ok().map(|bytes| checksum(&bytes));
    let own = std::fs::read("/proc/self/exe").ok().map(|b| checksum(&b));
    if copy != own {
        println!(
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
        println!("- {}", shown(line));
    }
    if done.failed.is_empty() {
        println!(
            "{} that anyway ptp audio on set up is taken back. The card's clock runs on as it is \
             until something sets it. What you wrote into PipeWire's settings is still there.",
            if done.left.is_empty() {
                "Everything"
            } else {
                "All else"
            }
        );
        return Ok(true);
    }
    for why in &done.failed {
        println!("! This did not work: {}", shown(why));
    }
    println!("The rest is taken back. Try again: sudo anyway ptp audio off");
    Ok(false)
}

/// `anyway ptp audio off`.
pub(super) fn off_command() -> Result<i32> {
    if !is_root() {
        return Err("taking it back needs root: sudo anyway ptp audio off".into());
    }
    let _alone = alone()?;
    let Some(list) = installed()? else {
        tidy(&here());
        println!("Nothing is set up here.");
        return Ok(0);
    };
    Ok(if take_back(&list)? { 0 } else { 1 })
}

#[cfg(test)]
mod tests;
