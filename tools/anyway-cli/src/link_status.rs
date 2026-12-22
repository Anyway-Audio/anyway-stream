// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway link status`: what this user's running links are doing, and why
//! one is bad.
//!
//! A running link writes its state once a second to a file of its own, in a
//! folder only this user can read; this reads those files. Nothing listens
//! for it, on the network or on this machine.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyway_stream::link_session::{Health, LinkStatus, Situation};
use anyway_stream::proto::text::shown;
use serde::{Deserialize, Serialize};

use crate::Result;

/// A state older than this is of a link that no longer runs.
const STALE_S: u64 = 5;
/// One that old is deleted.
const FORGOTTEN_S: u64 = 24 * 3600;
/// Minutes looked back over.
const HOUR: usize = 60;
/// More loss than this is said to be the line's trouble.
const HEAVY_LOSS_PERCENT: f64 = 3.0;

/// The counts that matter for judging a stretch of time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    arrived: u64,
    lost: u64,
    repaired: u64,
    dropouts: u64,
    far_dropouts: u64,
    refused: u64,
    restarts: u64,
}

impl Counts {
    fn of(status: &LinkStatus) -> Counts {
        Counts {
            arrived: status.arrived,
            lost: status.lost,
            repaired: status.repaired,
            dropouts: status.dropouts,
            far_dropouts: status.far_dropouts,
            refused: status.copies_refused,
            restarts: status.restarts.into(),
        }
    }

    fn since(&self, before: &Counts) -> Counts {
        // The other end's counts begin again when it does.
        let less = u64::saturating_sub;
        Counts {
            arrived: less(self.arrived, before.arrived),
            lost: less(self.lost, before.lost),
            repaired: less(self.repaired, before.repaired),
            dropouts: less(self.dropouts, before.dropouts),
            far_dropouts: less(self.far_dropouts, before.far_dropouts),
            refused: less(self.refused, before.refused),
            restarts: less(self.restarts, before.restarts),
        }
    }

    fn loss_percent(&self) -> f64 {
        let sent = self.arrived + self.lost - self.repaired.min(self.lost);
        100.0 * self.lost as f64 / sent.max(1) as f64
    }
}

/// What one link writes: words, so that any version can show them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Written {
    pid: u32,
    /// Seconds since 1970.
    written: u64,
    /// `Listening on ...` or `Calling ...`.
    link: String,
    /// The line the link itself prints.
    line: String,
    #[serde(default)]
    facts: Vec<String>,
    /// What is wrong, each with what to do.
    #[serde(default)]
    trouble: Vec<String>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The folder for the files: this user's alone.
fn folder() -> Option<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library/Caches"))
    } else {
        var("XDG_RUNTIME_DIR").or_else(|| var("HOME").map(|home| home.join(".cache")))
    };
    base.map(|base| base.join("anyway"))
}

fn make_folder(folder: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(folder)
}

/// A running link's side: writes its state, and removes it at the end.
pub struct Reporter {
    path: Option<PathBuf>,
    link: String,
    /// The counts at the start of each of the last minutes, oldest first.
    minutes: Vec<Counts>,
    seconds: u64,
}

impl Reporter {
    pub fn new(link: String) -> Reporter {
        Reporter::in_folder(folder(), link)
    }

    fn in_folder(folder: Option<PathBuf>, link: String) -> Reporter {
        let made = folder
            .ok_or_else(|| io::Error::other("no folder of this user's own"))
            .and_then(|folder| make_folder(&folder).map(|()| folder));
        let path = match made {
            Ok(folder) => Some(folder.join(format!("link-{}.toml", std::process::id()))),
            Err(error) => {
                eprintln!("`anyway link status` will not show this link: {error}");
                None
            }
        };
        Reporter {
            path,
            link,
            minutes: vec![Counts::default()],
            seconds: 0,
        }
    }

    /// Call once a second, with the line the link prints.
    pub fn report(&mut self, status: &LinkStatus, line: String) {
        let now = Counts::of(status);
        self.seconds += 1;
        if self.seconds.is_multiple_of(60) {
            if self.minutes.len() > HOUR {
                self.minutes.remove(0);
            }
            self.minutes.push(now);
        }
        let Some(path) = &self.path else {
            return;
        };
        let hour = now.since(&self.minutes[0]);
        // The last whole minute and what came after it.
        let lately = now.since(&self.minutes[self.minutes.len().saturating_sub(2)]);
        let written = Written {
            pid: std::process::id(),
            written: unix_now(),
            link: self.link.clone(),
            line,
            facts: facts(status, &hour, self.seconds),
            trouble: trouble(status, &lately),
        };
        // Missed once is no matter: the next second writes again.
        let _ = write(path, &written);
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn write(path: &Path, written: &Written) -> io::Result<()> {
    let text = toml::to_string(written).map_err(io::Error::other)?;
    let beside = path.with_extension("new");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&beside)?;
    #[cfg(unix)]
    {
        // The folder may be one that others can enter, and a file left from
        // before keeps the mode it had.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(text.as_bytes())?;
    drop(file);
    std::fs::rename(&beside, path)
}

fn duration(seconds: u64) -> String {
    match seconds {
        0..=119 => format!("{seconds} s"),
        120..=7199 => format!("{} min", seconds / 60),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

fn facts(status: &LinkStatus, hour: &Counts, seconds: u64) -> Vec<String> {
    let mut facts = vec![format!("Running for {}", duration(seconds))];
    if let Some(path) = status.path {
        facts.push(format!("The other end is at {path}"));
    }
    let over = duration(seconds.min(3600));
    if status.health.is_some() {
        facts.push(format!(
            "In the last {over}, to here: {} lost ({:.2} %), {} repaired, {} dropouts",
            hour.lost,
            hour.loss_percent(),
            hour.repaired,
            hour.dropouts
        ));
    }
    if status.sent > 0 {
        facts.push(format!(
            "In the last {over}, to there: {} dropouts; it plays {} ms behind",
            hour.far_dropouts, status.far_delay_ms
        ));
    }
    if status.raises > 0 {
        facts.push(format!("The delay was raised {} times", status.raises));
    }
    if status.realtime == Some(false) {
        facts.push("The system refused real-time priority: a busy machine may add dropouts".into());
    }
    facts
}

/// What is wrong with a link, each with what to do about it. Empty when it is
/// fine.
fn trouble(status: &LinkStatus, lately: &Counts) -> Vec<String> {
    let mut all = Vec::new();
    match &status.situation {
        Some(Situation::Waiting) if status.strangers > 0 => all.push(format!(
            "Nobody allowed has called, but {} packets came from addresses not given with \
             --from: check the address the other end calls from",
            status.strangers
        )),
        Some(Situation::Silent { .. }) => all.push(
            "The line is down, or the other end stopped. It comes back by itself; if not, look \
             at the VPN at both ends"
                .into(),
        ),
        Some(Situation::LineTooSlow { .. }) => all.push(
            "The line from here to there carries less than the stream needs. Send fewer \
             channels, --encoding L16, or --packet-time 4000; or stop what else uses the line"
                .into(),
        ),
        Some(Situation::FarLineTooSlow { .. }) => all.push(
            "The line from there to here carries less than the stream needs. At the other end, \
             send fewer channels, --encoding L16, or --packet-time 4000"
                .into(),
        ),
        Some(Situation::Refused(_) | Situation::NoAnswer { .. } | Situation::FarHasNoTime) => all
            .push(
                status
                    .situation
                    .as_ref()
                    .map_or(String::new(), Situation::to_string),
            ),
        _ => {}
    }
    if status.waits_for_ptp {
        all.push(
            "Nothing is sent from here until PTP gives a time: check the PTP leader on this \
             network, or start without --ptp"
                .into(),
        );
    }
    if status.beyond_delay {
        all.push("Audio comes later than the delay covers: give a longer --delay".into());
    }
    let unrepaired = lately.lost.saturating_sub(lately.repaired);
    if lately.refused > 0 && lately.dropouts > 0 {
        all.push(
            "So much was lost that sending it again reached its limit, a quarter of the stream: \
             this line is too poor for this stream"
                .into(),
        );
    } else if lately.loss_percent() >= HEAVY_LOSS_PERCENT {
        all.push(format!(
            "The line loses much: {:.1} % in the last minute or two. Use a cable rather than \
             Wi-Fi at both ends, and see whether the VPN goes there directly or through a relay \
             (`tailscale status` says which)",
            lately.loss_percent()
        ));
    } else if lately.dropouts > 0 && unrepaired > 0 {
        all.push(format!(
            "{unrepaired} packets did not come back in time: breaks in the line longer than the \
             delay covers. Start the link with --delay safe, or a longer one"
        ));
    } else if lately.dropouts > 0 && !status.beyond_delay {
        all.push(
            "Nothing was lost, but some audio came too late to be played: start the link with a \
             longer --delay"
                .into(),
        );
    }
    if status.crowded {
        all.push(
            "More comes to this link's port than it can read: something floods it, from an \
             address that is allowed or pretends to be. Find it on your network; audio may be \
             missing until it stops"
                .into(),
        );
    }
    if lately.far_dropouts > 0 {
        all.push(format!(
            "The other end had {} dropouts in the last minute or two: `anyway link status` \
             there says why",
            lately.far_dropouts
        ));
    }
    if lately.restarts > 0 {
        all.push(
            "The other end's stream began again: it was restarted, or its clock jumped".into(),
        );
    }
    if status.failed > 0 && status.health != Some(Health::Good) {
        all.push(format!(
            "The system here refused to send {} packets: look at this machine's network",
            status.failed
        ));
    }
    if status.far_clock_distrusted {
        all.push(
            "The other end says its clock is traceable, and it is not: check the PTP leader there"
                .into(),
        );
    }
    all
}

/// What to print for the links in `folder`, and whether any is in trouble.
fn describe(folder: &Path, now: u64) -> io::Result<(String, bool)> {
    let mut found = Vec::new();
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((String::new(), false)),
        Err(error) => return Err(error),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("link-") || !name.ends_with(".toml") {
            continue;
        }
        let Some(written) = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|text| toml::from_str::<Written>(&text).ok())
        else {
            continue;
        };
        if now.saturating_sub(written.written) > FORGOTTEN_S {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        found.push(written);
    }
    found.sort_by_key(|written| written.pid);
    let mut text = String::new();
    let mut bad = false;
    for written in &found {
        let old = now.saturating_sub(written.written);
        text.push_str(&format!("{} (process {})\n", written.link, written.pid));
        if old > STALE_S {
            bad = true;
            text.push_str(&format!(
                "  It stopped without saying so, {} ago. Its last state:\n",
                duration(old)
            ));
        }
        text.push_str(&format!("  {}\n", written.line));
        for fact in &written.facts {
            text.push_str(&format!("  {fact}\n"));
        }
        for trouble in &written.trouble {
            bad = true;
            text.push_str(&format!("  ! {trouble}\n"));
        }
    }
    Ok((text, bad))
}

/// `anyway link status`. The exit status is 0 when every link is well, 3
/// when one is not, and 1 when none runs.
pub fn run() -> Result<()> {
    let folder = folder().ok_or("no folder of this user's own to look in")?;
    let (text, bad) = describe(&folder, unix_now())?;
    if text.is_empty() {
        return Err("no link of this user's runs on this machine".into());
    }
    print!("{}", shown_lines(&text));
    if bad {
        std::process::exit(3);
    }
    Ok(())
}

/// Each line with anything that could drive a terminal escaped.
fn shown_lines(text: &str) -> String {
    text.lines()
        .map(|line| format!("{}\n", shown(line)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up() -> LinkStatus {
        let mut status = LinkStatus::default();
        status.situation = Some(Situation::Up);
        status.health = Some(Health::Good);
        status.realtime = Some(true);
        status.arrived = 60_000;
        status
    }

    fn judge(status: &LinkStatus) -> Vec<String> {
        trouble(status, &Counts::of(status))
    }

    #[test]
    fn a_good_link_has_no_trouble_and_repaired_loss_is_none() {
        assert!(judge(&up()).is_empty());
        let mut status = up();
        (status.lost, status.repaired) = (300, 300);
        status.health = Some(Health::Repairing);
        assert!(judge(&status).is_empty());
    }

    #[test]
    fn each_trouble_is_named_with_what_to_do() {
        let one = |change: fn(&mut LinkStatus), words: &str| {
            let mut status = up();
            change(&mut status);
            let all = judge(&status);
            assert_eq!(all.len(), 1, "{all:?}");
            assert!(all[0].contains(words), "{}", all[0]);
        };
        one(
            |s| (s.lost, s.repaired, s.dropouts) = (100, 60, 2),
            "40 packets did not come back in time",
        );
        one(|s| (s.lost, s.repaired) = (3000, 3000), "loses much: 5.0 %");
        one(
            |s| (s.lost, s.dropouts, s.copies_refused) = (9000, 9, 50),
            "too poor for this stream",
        );
        one(|s| s.dropouts = 1, "came too late to be played");
        one(|s| s.far_dropouts = 3, "The other end had 3 dropouts");
        one(|s| s.crowded = true, "something floods it");
        one(|s| s.beyond_delay = true, "a longer --delay");
        one(|s| s.waits_for_ptp = true, "check the PTP leader");
        one(
            |s| s.situation = Some(Situation::Silent { seconds: 9 }),
            "look at the VPN",
        );
        one(
            |s| {
                s.situation = Some(Situation::Waiting);
                s.strangers = 7;
            },
            "check the address the other end calls from",
        );
    }

    #[test]
    fn old_trouble_is_counted_and_no_longer_complained_of() {
        let folder = std::env::temp_dir().join(format!("anyway-status-{}", std::process::id()));
        let mut reporter = Reporter::in_folder(Some(folder.clone()), "Calling B".into());
        let mut status = up();
        status.path = Some("127.0.0.1:5010".parse().unwrap());
        (status.lost, status.repaired, status.dropouts) = (50, 10, 1);
        reporter.report(&status, "B | 240 ms | Dropouts".into());
        let (text, bad) = describe(&folder, unix_now()).unwrap();
        assert!(bad, "{text}");
        assert!(text.starts_with("Calling B (process "), "{text}");
        assert!(text.contains("The other end is at 127.0.0.1:5010"));
        assert!(text.contains("! 40 packets did not come back"));

        for _ in 0..200 {
            reporter.report(&status, "B | 240 ms | Good".into());
        }
        let (text, bad) = describe(&folder, unix_now()).unwrap();
        assert!(!bad, "{text}");
        assert!(
            text.contains("50 lost (0.08 %), 10 repaired, 1 dropouts"),
            "{text}"
        );

        // A link that was killed leaves its file: said, then forgotten.
        let (text, bad) = describe(&folder, unix_now() + 600).unwrap();
        assert!(
            bad && text.contains("stopped without saying so, 10 min ago"),
            "{text}"
        );
        drop(reporter);
        assert_eq!(describe(&folder, unix_now()).unwrap().0, "");
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(describe(&folder, unix_now()).unwrap().0, "");
    }

    #[test]
    fn the_hour_is_the_last_one() {
        let mut reporter = Reporter::in_folder(None, String::new());
        let mut status = up();
        for minute in 0..150 {
            status.dropouts = minute;
            for _ in 0..60 {
                reporter.report(&status, String::new());
            }
        }
        assert_eq!(reporter.minutes.len(), HOUR + 1);
        let hour = Counts::of(&status).since(&reporter.minutes[0]);
        assert_eq!(hour.dropouts, 60);
    }

    #[cfg(unix)]
    #[test]
    fn only_this_user_can_read_the_folder() {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::env::temp_dir().join(format!("anyway-mode-{}", std::process::id()));
        make_folder(&folder).unwrap();
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
        std::fs::remove_dir(&folder).unwrap();
        assert_eq!(mode & 0o777, 0o700);
    }
    #[cfg(unix)]
    #[test]
    fn only_this_user_can_read_the_file_in_a_folder_anyone_can_enter() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let set = |path: &Path, to| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(to)).unwrap()
        };
        let folder = std::env::temp_dir().join(format!("anyway-open-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        set(&folder, 0o755);
        let left = folder.join(format!("link-{}.new", std::process::id()));
        std::fs::write(&left, "").unwrap();
        set(&left, 0o644);
        let mut reporter = Reporter::in_folder(Some(folder.clone()), String::new());
        reporter.report(&up(), String::new());
        let file = reporter.path.clone().unwrap();
        assert_eq!(mode(&file), 0o600);
        drop(reporter);
        std::fs::remove_dir(&folder).unwrap();
    }
}
