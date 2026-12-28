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
    /// It fails that one time only, and the way back works.
    once: bool,
    changes: usize,
    /// What the card is called, and the rate of its clock.
    name: &'static str,
    rate: i64,
    /// Virtual clocks run on its clock, whose rate then stays.
    virtual_clocks: bool,
    /// The program and the unit that were started last.
    started: (Vec<u8>, Vec<u8>),
    /// A folder that belongs to another user than root.
    bobs: Option<&'static str>,
}

/// Its rate before, and as the service sets it.
const RATE: i64 = 77;
const RATE_BY_SERVICE: i64 = -5_000;

type Seen = BTreeMap<String, (u32, Vec<u8>)>;

impl Pretended {
    fn new(name: &str) -> Pretended {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("anyway-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for folder in ["etc/systemd/system", "etc/udev/rules.d", "opt", "dev"] {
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
            once: false,
            changes: 0,
            name: "eth0",
            rate: RATE,
            virtual_clocks: false,
            started: Default::default(),
            bobs: None,
        };
        let clock = host.at(CLOCK);
        std::fs::write(&clock, "").unwrap();
        std::fs::set_permissions(&clock, std::fs::Permissions::from_mode(0o600)).unwrap();
        host
    }

    /// Every file with its mode and contents, and all else that `on` changes.
    fn seen(&self) -> (Seen, bool, bool, Stamps, i64) {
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
        (seen, self.user, self.runs, self.stamps, self.rate)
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
                self.rate = RATE_BY_SERVICE;
                let read = |path| std::fs::read(self.at(path)).unwrap();
                self.started = (read(PROGRAM), read(UNIT_FILE));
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

    fn goes_back(&mut self) {
        if self.once {
            self.fails_at = None;
        }
    }

    fn kept(&self, path: &Path) -> Option<Kept> {
        let there = std::fs::symlink_metadata(self.at(path.to_str().unwrap())).ok()?;
        let bobs = self.bobs.is_some_and(|bobs| path == Path::new(bobs));
        Some(Kept {
            user: if bobs { 1000 } else { 0 },
            mode: 0o755,
            is_link: there.is_symlink(),
        })
    }

    fn interface(&self, place: &str, _known: &str, _set: Option<Stamps>) -> Option<String> {
        (self.card_there && place == PLACE).then(|| self.name.into())
    }

    fn rate(&self, _place: &str) -> Option<i64> {
        Some(self.rate)
    }

    fn set_rate(&mut self, _place: &str, rate: i64) -> io::Result<()> {
        if self.virtual_clocks {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        self.rate = rate;
        Ok(())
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
        interface: &str,
        before: Stamps,
        set: Option<Stamps>,
    ) -> Restored {
        assert_eq!(interface, self.name);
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

fn on(host: &mut Pretended, domain: u8, program: &[u8]) -> std::result::Result<Done, Broken> {
    install(host, &card(), domain, program.to_vec())
}

/// Why nothing was changed.
fn refused(result: std::result::Result<Done, Broken>) -> Failed {
    match result {
        Err(Broken::Nothing(why)) => why,
        other => panic!("{other:?}"),
    }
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
            // It never says of itself that it is whole.
            let list = read_list(&host).unwrap();
            assert!(list.is_none_or(|list| !list.finished), "{step}");
            assert!(!matches!(result, Err(Broken::AsBefore(..))), "{step}");
            if let Err(Broken::Nothing(_)) = result {
                assert_eq!(host.seen(), before, "broken off at step {step}");
            }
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
    assert!(unit.contains("--domain=127"), "{unit}");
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

/// The reviewer's: an update on a full disk, or with Ctrl-C, took away a set-up
/// that worked. Whatever step fails, the old one is there again and runs.
#[test]
fn an_update_that_fails_anywhere_leaves_the_old_version_running() {
    for after_its_work in [false, true] {
        for step in 0.. {
            let mut host = Pretended::new("keeps");
            on(&mut host, 0, b"program").unwrap();
            note_stamps(&mut host).unwrap();
            let (stands, started) = (host.seen(), host.started.clone());
            host.changes = 0;
            (host.once, host.after_its_work) = (true, after_its_work);
            host.fails_at = Some(step);
            let result = on(&mut host, 1, b"newer program");
            match result {
                Ok(_) => {
                    assert!(step > 15, "{step}");
                    let list = read_list(&host).unwrap().unwrap();
                    assert!(list.finished && host.runs);
                    let left = host.seen().0;
                    assert!(!left.keys().any(|name| name.contains(".anyway-")));
                    break;
                }
                Err(Broken::Nothing(_)) => {}
                Err(Broken::AsBefore(_, troubles)) => assert_eq!(troubles, Vec::<Failed>::new()),
                Err(Broken::Halfway(why)) => panic!("{step}: {why}"),
            }
            assert_eq!(host.seen(), stands, "broken off at step {step}");
            // Not the new one, whose start had failed.
            assert!(host.runs && host.started == started, "{step}");
            assert_eq!(on(&mut host, 0, b"program"), Ok(Done::AsItWas));
        }
    }
}

/// Killed in an update, and the way back killed too: the next `on` that fails
/// still has the old version to go back to.
#[test]
fn an_update_killed_anywhere_is_gone_back_from_later() {
    for step in 0.. {
        let mut host = Pretended::new("killed");
        on(&mut host, 0, b"program").unwrap();
        note_stamps(&mut host).unwrap();
        let stands = host.seen();
        host.changes = 0;
        host.fails_at = Some(step);
        if on(&mut host, 1, b"newer program").is_ok() {
            assert!(step > 15, "{step}");
            break;
        }
        // What stands is whole files all the same: it runs after a restart.
        for path in [PROGRAM, UNIT_FILE, RULE_FILE, USER_FILE] {
            assert!(!std::fs::read(host.at(path)).unwrap().is_empty());
        }
        host.fails_at = None;
        let half_way = beside(&host, LIST, OLD).exists();
        host.rule_works = false;
        std::fs::set_permissions(host.at(CLOCK), std::fs::Permissions::from_mode(0o600)).unwrap();
        let again = on(&mut host, 2, b"newest program");
        assert!(matches!(again, Err(Broken::AsBefore(..))), "{again:?}");
        std::fs::set_permissions(host.at(CLOCK), std::fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(host.seen(), stands, "killed at step {step}, {half_way}");
    }
}

/// Whoever may write on the way to the program decides what the service runs.
#[test]
fn a_folder_that_is_not_roots_alone_is_refused() {
    for bobs in ["/opt/anyway/bin", "/opt/anyway", "/opt", "/etc"] {
        let mut host = Pretended::new("bobs");
        std::fs::create_dir_all(host.at("/opt/anyway/bin")).unwrap();
        host.bobs = Some(bobs);
        let before = host.seen();
        let why = refused(on(&mut host, 0, b"program"));
        assert!(
            why.starts_with(&format!("{bobs} does not belong to root alone")),
            "{why}"
        );
        assert_eq!(host.seen(), before);
        host.bobs = None;
        on(&mut host, 0, b"program").unwrap();
        assert_eq!(program_in_danger(&host), None);
        host.bobs = Some(bobs);
        assert_eq!(program_in_danger(&host).is_some(), bobs != "/etc");
        // An update is refused too, and changes nothing.
        let stands = host.seen();
        refused(on(&mut host, 1, b"newer program"));
        assert_eq!(host.seen(), stands);
    }
}

/// The unit asks the same at each start, before the program runs.
#[test]
fn the_unit_starts_no_program_that_others_could_have_changed() {
    let asks = |way: &[&str]| {
        let way: Vec<PathBuf> = way.iter().map(PathBuf::from).collect();
        let text = unit("eth0", 0, None, &way);
        let line = text.lines().find_map(|l| l.strip_prefix("ExecStartPre="));
        // As systemd.service(5) reads it: quotes, and $$ for $.
        let line = line.unwrap().replace("$$", "$");
        let script = line.strip_prefix("/bin/sh -c '").unwrap();
        let done = std::process::Command::new("/bin/sh")
            .args(["-c", script.strip_suffix('\'').unwrap()])
            .output()
            .unwrap();
        (
            done.status.success(),
            String::from_utf8(done.stderr).unwrap(),
        )
    };
    // (In a namespace of its own a test may see root's folders as nobody's.)
    if std::fs::metadata("/usr").unwrap().uid() == 0 {
        assert_eq!(asks(&["/", "/usr", "/usr/bin"]), (true, String::new()));
    }
    let (runs, why) = asks(&["/", "/tmp"]);
    assert!(!runs && why.contains("/tmp"), "{why}");
    let mine = std::env::current_exe().unwrap();
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        assert!(!asks(&["/", mine.to_str().unwrap()]).0);
    }
    assert!(!asks(&["/", "/nowhere"]).0);
}

/// Back is the rate too, and all of it on a card that is called otherwise now.
#[test]
fn a_card_that_was_renamed_is_put_back_too() {
    let mut host = Pretended::new("renamed");
    let before = host.seen();
    on(&mut host, 0, b"program").unwrap();
    note_stamps(&mut host).unwrap();
    // A second one does not take the service's rate for the one before.
    on(&mut host, 1, b"program").unwrap();
    assert_eq!(host.rate, RATE_BY_SERVICE);
    host.name = "lan0";
    let done = off(&mut host);
    assert!(done.left.is_empty() && done.failed.is_empty(), "{done:?}");
    assert_eq!(host.seen(), before);
    assert_eq!((host.rate, host.stamps), (RATE, OFF));
}

#[test]
fn a_file_changed_by_hand_stays_and_is_named() {
    let mut host = Pretended::new("by-hand");
    on(&mut host, 0, b"program").unwrap();
    std::fs::write(host.at(UNIT_FILE), "mine").unwrap();
    let why = refused(on(&mut host, 1, b"program"));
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
    let why = refused(on(&mut host, 0, b"program"));
    assert!(why.contains(RULE_FILE), "{why}");
    assert_eq!(host.seen(), before);
    assert_eq!(read_list(&host), Ok(None));
}

#[test]
fn a_user_and_folders_that_were_there_stay() {
    let mut host = Pretended::new("user");
    host.user = true;
    std::fs::create_dir_all(host.at("/opt/anyway")).unwrap();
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
        // The clock is that one's now, and its rate too.
        assert_eq!((host.stamps, host.rate), (stamps, RATE_BY_SERVICE));
        assert_eq!(done.left.len(), 1, "{done:?}");
        assert!(done.failed.is_empty() && !host.at(LIST).exists());
    }
}

/// Started on the card's clock while the service ran: `off` comes to its end.
#[test]
fn virtual_clocks_on_the_card_do_not_keep_off_from_its_end() {
    let mut host = Pretended::new("virtual");
    on(&mut host, 0, b"program").unwrap();
    host.virtual_clocks = true;
    let done = off(&mut host);
    assert!(done.failed.is_empty(), "{done:?}");
    assert_eq!(done.left.len(), 1, "{done:?}");
    assert!(done.left[0].contains("virtual clocks"), "{done:?}");
    assert_eq!((host.stamps, host.rate), (OFF, RATE_BY_SERVICE));
    assert!(!host.at(LIST).exists() && !host.at(PROGRAM).exists());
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
    assert!(
        matches!(&why, Broken::Halfway(why) if why.contains("rule")),
        "{why:?}"
    );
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
    let why = refused(install(&mut host, &other, 0, b"program".to_vec()));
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
    let text = unit("eth0", 3, Some("clock"), &[]);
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
    // Root's own copy, and never what is in somebody's home folder.
    let runs = "/opt/anyway/bin/anyway ptp audio run --interface=eth0 --domain=3";
    assert_eq!(of("ExecStart="), runs);
    // One that hangs is ended, and started again.
    assert_eq!(
        (of("Type=").as_str(), of("Restart=").as_str()),
        ("notify", "always")
    );
    assert_eq!(of("WatchdogSec="), "30");
    assert!(service::ALIVE * 3 < Duration::from_secs(30));
    assert!(!text.lines().any(|l| l.starts_with("ProtectClock")));
    assert!(service::SOCKET.starts_with(&format!("/run/{}/", service::SOCKET_FOLDER)));
    assert!(!unit("eth0", 0, None, &[]).contains("SupplementaryGroups"));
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
    assert_eq!(wanted(&card(), 0, None, &[], Vec::new()).len(), 4);
}
