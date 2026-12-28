// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

use std::collections::BTreeMap;

use super::*;

const CLOCK: &str = "/dev/ptp0";
const PLACE: &str = "0000:01:00.0";
const OFF: Stamps = Stamps {
    tx_type: 0,
    rx_filter: 0,
};
const BY_SERVICE: Stamps = Stamps {
    tx_type: 1,
    rx_filter: 12,
};

/// A pretended computer: its files are in a folder, and it does what the
/// system's commands would do to them.
struct Pretended {
    root: PathBuf,
    user: bool,
    runs: bool,
    stamps: Stamps,
    card_there: bool,
    rule_works: bool,
    another_program: bool,
    /// The change that fails, by its number, and whether a command that
    /// fails has done its work all the same.
    fails_at: Option<usize>,
    after_its_work: bool,
    changes: usize,
}

type Seen = BTreeMap<String, (u32, Vec<u8>)>;

impl Pretended {
    fn new(name: &str) -> Pretended {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("anyway-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for folder in [
            "etc/systemd/system",
            "etc/udev/rules.d",
            "usr/local/lib",
            "dev",
        ] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let host = Pretended {
            root,
            user: false,
            runs: false,
            stamps: OFF,
            card_there: true,
            rule_works: true,
            another_program: false,
            fails_at: None,
            after_its_work: false,
            changes: 0,
        };
        let clock = host.at(CLOCK);
        std::fs::write(&clock, "").unwrap();
        std::fs::set_permissions(&clock, std::fs::Permissions::from_mode(0o600)).unwrap();
        host
    }

    /// Every file with its mode and contents, and all else that `on` changes.
    fn seen(&self) -> (Seen, bool, bool, Stamps) {
        fn walk(folder: &Path, root: &Path, seen: &mut Seen) {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                let path = entry.path();
                let about = std::fs::symlink_metadata(&path).unwrap();
                let bytes = if about.is_file() {
                    std::fs::read(&path).unwrap()
                } else if about.is_symlink() {
                    std::fs::read_link(&path)
                        .unwrap()
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec()
                } else {
                    walk(&path, root, seen);
                    Vec::new()
                };
                let name = path.strip_prefix(root).unwrap().display().to_string();
                seen.insert(name, (about.mode(), bytes));
            }
        }
        let mut seen = Seen::new();
        walk(&self.root, &self.root, &mut seen);
        (seen, self.user, self.runs, self.stamps)
    }

    fn works(&mut self, program: &str, args: &[&str]) {
        let link = self.at(UNIT_LINK);
        match (program, args[0]) {
            ("systemd-sysusers", file) => self.user = self.at(file).exists(),
            ("userdel", USER) => self.user = false,
            ("udevadm", "trigger") if self.rule_works && self.at(RULE_FILE).exists() => {
                let open = std::fs::Permissions::from_mode(0o664);
                std::fs::set_permissions(self.at(CLOCK), open).unwrap();
            }
            ("systemctl", "enable") => {
                std::fs::create_dir_all(link.parent().unwrap()).unwrap();
                let _ = std::fs::remove_file(&link);
                std::os::unix::fs::symlink(UNIT_FILE, &link).unwrap();
            }
            ("systemctl", "disable") => {
                let _ = std::fs::remove_file(&link);
            }
            ("systemctl", "restart") => {
                assert!(self.user && self.at(PROGRAM).exists() && self.at(UNIT_FILE).exists());
                (self.runs, self.stamps) = (true, BY_SERVICE);
            }
            ("systemctl", "stop") => self.runs = false,
            _ => {}
        }
    }
}

impl Drop for Pretended {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Host for Pretended {
    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    fn run(&mut self, program: &str, args: &[&str]) -> std::result::Result<String, String> {
        match args[0] {
            "show" => {
                return Ok(if self.runs { "active" } else { "inactive" }.into());
            }
            "is-active" => {
                return if self.runs {
                    Ok(String::new())
                } else {
                    Err("no".into())
                }
            }
            _ => self.works(program, args),
        }
        if self.fails_at.is_some_and(|at| self.changes > at) {
            return Err("it broke afterwards".into());
        }
        Ok(String::new())
    }

    fn may(&mut self, _what: &str) -> io::Result<()> {
        self.changes += 1;
        // Broken once, everything after it is too: as with a kill.
        let limit = self
            .fails_at
            .map(|at| at + usize::from(self.after_its_work));
        match limit {
            Some(limit) if self.changes > limit => Err(io::Error::other("it broke")),
            _ => Ok(()),
        }
    }

    fn user_there(&self) -> bool {
        self.user
    }

    fn clock_file(&self, place: &str) -> Option<PathBuf> {
        (self.card_there && place == PLACE).then(|| self.at(CLOCK))
    }

    fn stamps(&self, _interface: &str) -> Option<Stamps> {
        Some(self.stamps)
    }

    fn put_stamps_back(
        &mut self,
        _interface: &str,
        before: Stamps,
        set: Option<Stamps>,
    ) -> Restored {
        if self.stamps == before {
            return Restored::PutBack;
        }
        if set.is_some_and(|set| set != self.stamps) {
            return Restored::LeftToAnother;
        }
        if self.another_program {
            return Restored::LeftOn;
        }
        self.stamps = before;
        Restored::PutBack
    }

    fn give(&mut self, path: &Path, rights: Rights) -> io::Result<()> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(rights.mode))
    }
}

fn card() -> Card {
    Card {
        interface: "eth0".into(),
        clock: 0,
        place: PLACE.into(),
        shared_with: Vec::new(),
        setting: OFF.into(),
    }
}

fn on(host: &mut Pretended, domain: u8, program: &[u8]) -> Step<Done> {
    install(host, &card(), domain, program.to_vec())
}

/// `off`, as often as it takes; what it said the last time.
fn off(host: &mut Pretended) -> TakenBack {
    let Some(list) = read_list(host).unwrap() else {
        tidy(host);
        return TakenBack::default();
    };
    remove(host, &list)
}

#[test]
fn off_leaves_everything_as_it_was() {
    let mut host = Pretended::new("whole");
    let before = host.seen();
    assert_eq!(on(&mut host, 0, b"program"), Ok(Done::SetUp));
    note_stamps(&mut host).unwrap();
    assert!(host.runs && host.user);
    assert_eq!(rights(&host.at(CLOCK)).unwrap().mode, 0o664);
    assert_eq!(rights(&host.at(PROGRAM)).unwrap().mode, 0o755);
    let list = read_list(&host).unwrap().unwrap();
    assert!(list.finished);
    assert_eq!(list.stamps_set, Some(BY_SERVICE));
    assert_eq!(list.files.len(), 4);
    let done = off(&mut host);
    assert!(done.left.is_empty() && done.failed.is_empty(), "{done:?}");
    assert_eq!(host.seen(), before);
    // And once more.
    off(&mut host);
    assert_eq!(host.seen(), before);
}

/// Broken off at each of its steps, before or after what the step does, and
/// taken back: at once as `on` does it itself, or later after a kill.
#[test]
fn a_set_up_broken_off_anywhere_is_taken_back_whole() {
    let mut reached = 0;
    for after_its_work in [false, true] {
        for step in 0.. {
            let mut host = Pretended::new("broken");
            let before = host.seen();
            (host.fails_at, host.after_its_work) = (Some(step), after_its_work);
            let result = on(&mut host, 0, b"program");
            if result.is_ok() {
                reached = step;
                break;
            }
            host.fails_at = None;
            let done = off(&mut host);
            assert!(done.failed.is_empty(), "{step}: {done:?}");
            assert!(done.left.is_empty(), "{step}: {done:?}");
            assert_eq!(host.seen(), before, "broken off at step {step}");
        }
        assert!(reached > 12, "{reached}");
    }
}

/// The way back broken off at each of its steps goes on where it was.
#[test]
fn a_way_back_broken_off_anywhere_goes_on() {
    for after_its_work in [false, true] {
        for step in 0.. {
            let mut host = Pretended::new("back");
            let before = host.seen();
            on(&mut host, 0, b"program").unwrap();
            host.changes = 0;
            (host.fails_at, host.after_its_work) = (Some(step), after_its_work);
            let broken = !off(&mut host).failed.is_empty();
            host.fails_at = None;
            if broken {
                assert!(
                    read_list(&host).unwrap().is_some(),
                    "{step}: the list has gone"
                );
                let done = off(&mut host);
                assert!(done.failed.is_empty(), "{step}: {done:?}");
            }
            assert_eq!(host.seen(), before, "broken off at step {step}");
            if !broken {
                assert!(step > 6, "{step}");
                break;
            }
        }
    }
}

#[test]
fn a_second_on_changes_nothing_and_a_newer_program_is_put_in_place() {
    let mut host = Pretended::new("second");
    let before = host.seen();
    on(&mut host, 0, b"program").unwrap();
    note_stamps(&mut host).unwrap();
    let stands = host.seen();
    assert_eq!(on(&mut host, 0, b"program"), Ok(Done::AsItWas));
    assert_eq!(host.seen(), stands);
    // An update of the program, and another domain, broken off at each step.
    for step in 0.. {
        host.changes = 0;
        host.fails_at = Some(step);
        let done = on(&mut host, 127, b"newer program");
        host.fails_at = None;
        if done.is_ok() {
            break;
        }
    }
    assert_eq!(std::fs::read(host.at(PROGRAM)).unwrap(), b"newer program");
    let unit = std::fs::read_to_string(host.at(UNIT_FILE)).unwrap();
    assert!(unit.contains("--domain 127"), "{unit}");
    let list = read_list(&host).unwrap().unwrap();
    assert!(list.finished && list.files.iter().all(|f| f.sha256.len() == 1));
    let done = off(&mut host);
    assert!(done.left.is_empty() && done.failed.is_empty(), "{done:?}");
    assert_eq!(host.seen(), before);
}

/// An update broken off anywhere, and then not finished but taken back.
#[test]
fn an_update_broken_off_anywhere_is_taken_back_whole() {
    for step in 0.. {
        let mut host = Pretended::new("update");
        let before = host.seen();
        on(&mut host, 0, b"program").unwrap();
        host.changes = 0;
        host.fails_at = Some(step);
        let whole = on(&mut host, 1, b"newer program").is_ok();
        host.fails_at = None;
        let done = off(&mut host);
        assert!(done.left.is_empty() && done.failed.is_empty(), "{done:?}");
        assert_eq!(host.seen(), before, "broken off at step {step}");
        if whole {
            break;
        }
    }
}

#[test]
fn a_file_changed_by_hand_stays_and_is_named() {
    let mut host = Pretended::new("by-hand");
    on(&mut host, 0, b"program").unwrap();
    std::fs::write(host.at(UNIT_FILE), "mine").unwrap();
    let why = on(&mut host, 1, b"program").unwrap_err();
    assert!(why.contains("by hand"), "{why}");
    let done = off(&mut host);
    assert!(done.failed.is_empty(), "{done:?}");
    assert!(done.left[0].contains(UNIT_FILE), "{done:?}");
    assert_eq!(std::fs::read(host.at(UNIT_FILE)).unwrap(), b"mine");
    assert!(!host.runs && !host.at(PROGRAM).exists() && !host.at(LIST).exists());
    // It names the user, which therefore stays; and it starts no more.
    assert!(host.user);
    assert!(std::fs::symlink_metadata(host.at(UNIT_LINK)).is_err());
}

#[test]
fn nothing_that_was_there_before_is_written_over() {
    let mut host = Pretended::new("strange");
    std::fs::write(host.at(RULE_FILE), "somebody's").unwrap();
    let before = host.seen();
    let why = on(&mut host, 0, b"program").unwrap_err();
    assert!(why.contains(RULE_FILE), "{why}");
    assert_eq!(host.seen(), before);
    assert_eq!(read_list(&host), Ok(None));
}

#[test]
fn a_user_and_folders_that_were_there_stay() {
    let mut host = Pretended::new("user");
    host.user = true;
    std::fs::create_dir_all(host.at("/usr/local/lib/anyway")).unwrap();
    std::fs::create_dir_all(host.at("/etc/sysusers.d")).unwrap();
    std::fs::write(host.at("/etc/sysusers.d/other.conf"), "other").unwrap();
    let before = host.seen();
    on(&mut host, 0, b"program").unwrap();
    off(&mut host);
    assert_eq!(host.seen(), before);
}

#[test]
fn a_card_that_was_taken_out_stops_nothing() {
    let mut host = Pretended::new("no-card");
    on(&mut host, 0, b"program").unwrap();
    host.card_there = false;
    let done = off(&mut host);
    assert!(done.failed.is_empty(), "{done:?}");
    assert!(done.left[0].contains("not there"), "{done:?}");
    assert!(!host.user && !host.at(LIST).exists() && !host.at(PROGRAM).exists());
}

#[test]
fn stamps_that_somebody_else_uses_or_set_stay() {
    for (another_program, stamps) in [
        (true, BY_SERVICE),
        (
            false,
            Stamps {
                tx_type: 1,
                rx_filter: 1,
            },
        ),
    ] {
        let mut host = Pretended::new("stamps");
        on(&mut host, 0, b"program").unwrap();
        note_stamps(&mut host).unwrap();
        (host.another_program, host.stamps) = (another_program, stamps);
        let done = off(&mut host);
        assert_eq!(host.stamps, stamps);
        assert_eq!(done.left.len(), 1, "{done:?}");
        assert!(done.failed.is_empty() && !host.at(LIST).exists());
    }
}

#[test]
fn a_service_that_does_not_stop_keeps_its_files() {
    let mut host = Pretended::new("stop");
    on(&mut host, 0, b"program").unwrap();
    host.changes = 0;
    host.fails_at = Some(0);
    let done = off(&mut host);
    assert_eq!(done.failed.len(), 1);
    assert!(host.at(PROGRAM).exists() && host.at(LIST).exists());
}

#[test]
fn a_rule_that_does_not_work_is_noticed() {
    let mut host = Pretended::new("rule");
    let before = host.seen();
    host.rule_works = false;
    let why = on(&mut host, 0, b"program").unwrap_err();
    assert!(why.contains("rule"), "{why}");
    off(&mut host);
    assert_eq!(host.seen(), before);
}

#[test]
fn another_card_is_refused_while_one_is_set_up() {
    let mut host = Pretended::new("other");
    on(&mut host, 0, b"program").unwrap();
    let stands = host.seen();
    let other = Card {
        interface: "eth1".into(),
        ..card()
    };
    let why = install(&mut host, &other, 0, b"program".to_vec()).unwrap_err();
    assert!(why.contains("eth0") && why.contains("off"), "{why}");
    assert_eq!(host.seen(), stands);
}

#[test]
fn a_list_of_a_newer_program_is_left_to_it() {
    let mut host = Pretended::new("newer");
    on(&mut host, 0, b"program").unwrap();
    let mut list = read_list(&host).unwrap().unwrap();
    list.form = FORM + 1;
    write_list(&mut host, &list).unwrap();
    assert!(read_list(&host).unwrap_err().contains("newer"));
}

/// The unit's rights: PTP's ports and the card's setting, and never the time
/// of day.
#[test]
fn the_service_may_not_set_the_time_of_day() {
    let text = unit("eth0", 3, Some("clock"));
    let of = |key: &str| {
        let line = text.lines().find_map(|l| l.strip_prefix(key));
        line.unwrap_or_else(|| panic!("{key}")).to_string()
    };
    let two = "CAP_NET_BIND_SERVICE CAP_NET_ADMIN";
    assert_eq!(of("AmbientCapabilities="), two);
    assert_eq!(of("CapabilityBoundingSet="), two);
    assert_eq!(of("NoNewPrivileges="), "yes");
    assert_eq!(of("SupplementaryGroups="), "clock");
    assert_eq!(of("User="), USER);
    assert!(of("ExecStart=").ends_with("run --interface eth0 --domain 3"));
    assert!(!text.lines().any(|l| l.starts_with("ProtectClock")));
    assert!(service::SOCKET.starts_with(&format!("/run/{}/", service::SOCKET_FOLDER)));
    assert!(!unit("eth0", 0, None).contains("SupplementaryGroups"));
}

#[test]
fn the_rule_names_one_card_and_leaves_the_systems_group() {
    let by_group = rule(PLACE, None);
    assert!(by_group.contains("KERNELS==\"0000:01:00.0\", GROUP=\"anyway-ptp\", MODE=\"0664\""));
    assert!(!rule(PLACE, Some("clock")).contains("GROUP"));
}

#[test]
fn what_it_would_do_names_all_it_writes() {
    let text = would_do(&card());
    for named in [
        USER,
        "anyway-ptp-audio",
        CLOCK,
        PROGRAM,
        LIST,
        "4 files",
        "off",
    ] {
        assert!(text.contains(named), "{named}");
    }
    assert_eq!(wanted(&card(), 0, None, Vec::new()).len(), 4);
}
