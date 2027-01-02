// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The file, the answers and the texts by themselves. With clocks on a
//! network: `scripts/ptp-status-lab.py`.

use super::file::*;
use super::*;
use anyway_stream::net::local_now_ns;
use anyway_stream::ptp_condition::{Field, OurPart, Reason, State};
use clap::Parser;
use std::path::PathBuf;

const S: i64 = 1_000_000_000;

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    status: StatusArgs,
}

fn args(given: &[&str]) -> StatusArgs {
    let all = std::iter::once("x").chain(given.iter().copied());
    Cli::try_parse_from(all).unwrap().status
}

fn refused(given: &[&str]) -> bool {
    let all = std::iter::once("x").chain(given.iter().copied());
    Cli::try_parse_from(all).is_err_and(|e| e.exit_code() == 2)
}

const LEADER: &str = "00-1D-C1-FF-FE-00-00-01";

/// A clock of this process that is locked, and ready for 100 s.
fn good() -> Written {
    let now = local_now_ns();
    Written {
        written_ns: now,
        program: "ptp".into(),
        interface: "eth0 (192.0.2.10)".into(),
        address: "192.0.2.10".into(),
        state: "locked".into(),
        state_since_ns: now - 102 * S,
        purpose: "audio".into(),
        audio: "yes".into(),
        audio_since_ns: Some(now - 100 * S),
        time_of_day: "not_set_here".into(),
        offset_ns: Some(3_012),
        scatter_ns: Some(900),
        path_delay_ns: Some(48_000),
        path_delay_age_ns: Some(S),
        delay_mechanism: "e2e".into(),
        stamps: "card".into(),
        compared: "not_checked".into(),
        ethernet_look: "not_looked".into(),
        leader: Some(WrittenLeader {
            grandmaster: LEADER.into(),
            class: Some(248),
            accuracy: Some(0xfe),
            ..WrittenLeader::default()
        }),
        ..here()
    }
}

/// The fields that tell of this process and boot, as a clock writes them.
fn here() -> Written {
    let pid = std::process::id();
    Written {
        pid,
        process_began: process_began(pid),
        process_space: process_space(),
        boot: boot(),
        domain: 110,
        version: "1.2.3".into(),
        ..Written::default()
    }
}

fn found(written: Written) -> Found {
    Found { written, age_ns: 0 }
}

fn reason(reason: Reason, audio: &str, time_of_day: &str) -> WrittenReason {
    WrittenReason {
        code: reason.code().into(),
        audio: audio.into(),
        time_of_day: time_of_day.into(),
        text: reason.sentence(),
        next: reason.next_step(),
        fields: reason
            .fields()
            .into_iter()
            .map(|(name, value)| WrittenField {
                name: name.into(),
                number: match value {
                    Field::Number(number) => number,
                    _ => None,
                },
                ..WrittenField::default()
            })
            .collect(),
        ..WrittenReason::default()
    }
}

#[test]
fn a_locked_clock_reads_as_the_design_has_it() {
    let clock = found(good());
    let text = args(&[]).text(std::slice::from_ref(&clock));
    let wanted = format!(
        "Locked. It follows the clock {LEADER}, its leader, in PTP domain 110.\n\
         The leader's last time message was 3 µs off this clock. That is agreement with the \
         leader, not accuracy: whether the leader is right does not show here.\n\
         A message takes 48 µs from the leader to here.\n\
         The network card notes when messages come and go: the most exact way.\n\
         Ready for audio: yes. Time of day: this command does not set the computer's clock."
    );
    assert_eq!(text, wanted);
    assert_eq!(args(&[]).exit(&[clock]), 0);
}

/// `anyway ptp audio status` is asked for the card's clock: that stands first,
/// and once.
#[test]
fn who_asks_for_the_card_reads_of_it_first() {
    let of = |held, leader: bool, steps| {
        let mut clock = good();
        if !leader {
            clock.leader = None;
        }
        clock.card = Some(file::WrittenCard {
            device: "/dev/ptp0".into(),
            held,
            offset_ns: held.then_some(400),
            steps,
            last_step_ns: None,
        });
        let text = show::text_of_the_card(&found(clock), (Purpose::Audio, held), None);
        assert_eq!(text.matches("/dev/ptp0").count(), 1, "{text}");
        text.lines().next().unwrap().to_string()
    };
    assert!(of(true, true, 1).contains("(/dev/ptp0) follows the leader."));
    assert!(of(false, true, 1).contains("is not on its leader's time now"));
    assert!(of(false, false, 1).contains("follows no leader now"));
    assert!(of(false, false, 0).contains("follows no leader yet"));
}

#[test]
fn a_wrong_domain_while_leading_reads_as_the_design_has_it() {
    let mut clock = good();
    (clock.state, clock.audio) = ("leading".into(), "no".into());
    (clock.audio_since_ns, clock.leader, clock.offset_ns) = (None, None, None);
    let other = Reason::OtherDomain {
        clock: ClockIdentity::parse(LEADER).unwrap(),
        heard: 1,
        domain: 110,
        part: OurPart::LeadsUnasked,
    };
    clock.reasons = vec![reason(other, "stops", "stops")];
    let clock = [found(clock)];
    assert_eq!(
        args(&[]).text(&clock),
        "This computer gives the time itself in PTP domain 110.\n\
         Ready for audio: no. Time of day: this command does not set the computer's clock.\n\
         ! The clock 00-1D-C1-FF-FE-00-00-01 gives the time in domain 1, and this computer \
         gives it in domain 110. Devices in the two domains do not run in step.\n  \
         Start this clock again with --domain 1, and leave the devices as they are. Only if \
         this computer is meant to give the time to others in its own domain, start it with \
         --grandmaster instead."
    );
    assert_eq!(args(&[]).exit(&clock), 3);
}

/// Ready, and nobody could check the date: no plain "yes".
#[test]
fn a_date_that_was_not_checked_stands_beside_the_yes() {
    let mut clock = good();
    clock.purpose = "time_of_day".into();
    clock.time_of_day = "yes".into();
    clock.time_of_day_since_ns = clock.audio_since_ns;
    let yes = "Ready for audio: yes. Ready for the time of day: yes";
    let text = args(&[]).text(&[found(clock.clone())]);
    assert!(text.contains(&format!("{yes}.")), "{text}");
    let not_checked = Reason::DateNotChecked { by_ns: 5 * S };
    clock.reasons = vec![reason(not_checked, "silent", "note")];
    let clock = [found(clock)];
    let text = args(&[]).text(&clock);
    assert!(
        text.contains(&format!("{yes}, on the leader's word alone.")),
        "{text}"
    );
    assert!(
        text.contains("- The leader's date was not checked"),
        "{text}"
    );
    assert_eq!(args(&[]).exit(&clock), 0);
}

/// "Locked" is said of no other state, whatever else stands.
#[test]
fn only_a_locked_clock_is_called_locked() {
    for state in State::ALL {
        let mut clock = good();
        clock.state = state.code().into();
        let says = show::headline(&clock).to_lowercase().contains("lock");
        // "the clock" holds "lock": looked for as a word.
        let word = show::headline(&clock).starts_with("Locked");
        assert_eq!(word, state == State::Locked, "{state:?}");
        assert!(says || state != State::Locked);
    }
}

#[test]
fn what_is_asked_for_decides_the_answer() {
    let clock = || vec![found(good())];
    let exit = |given: &[&str]| args(given).exit(&clock());
    assert_eq!(exit(&["--for", "audio"]), 0);
    assert_eq!(exit(&["--for", "time-of-day"]), 3);
    assert_eq!(exit(&["--steady", "99"]), 0);
    assert_eq!(exit(&["--steady", "101"]), 3);
    assert_eq!(exit(&["--leader", "any"]), 0);
    assert_eq!(exit(&["--leader", LEADER]), 0);
    assert_eq!(exit(&["--leader", "00-1D-C1-FF-FE-00-00-02"]), 3);
    let mut leading = good();
    (leading.state, leading.leader) = ("leading".into(), None);
    let leading = [found(leading)];
    assert_eq!(args(&[]).exit(&leading), 0);
    assert_eq!(args(&["--leader", "any"]).exit(&leading), 3);
    assert!(args(&["--leader", "any"])
        .text(&leading)
        .contains("Ready for audio: no."));
    // Several: the worst. One that hangs: 1, and it is said.
    let mut silent = found(good());
    silent.age_ns = 9 * S;
    let pid = silent.written.pid;
    let both = [found(good()), silent];
    assert_eq!(args(&[]).exit(&both), 1);
    let text = args(&[]).text(&both);
    assert!(
        text.contains(&format!("process number {pid} has not answered for 9 s")),
        "{text}"
    );
    assert_eq!(args(&[]).exit(&[]), 1);
}

/// With `--domain 5` beside a clock in domain 110 it said that none runs.
#[test]
fn a_clock_that_was_not_asked_for_is_named() {
    assert_eq!(none_of_these(&[]), NO_CLOCK);
    let said = none_of_these(&[found(Written {
        program: "ptp".into(),
        address: "192.0.2.10".into(),
        domain: 110,
        ..good()
    })]);
    assert_eq!(
        said,
        "No PTP clock of Anyway runs on that interface and in that domain.\n  \
         Running: ptp, interface 192.0.2.10, PTP domain 110."
    );
}

#[test]
fn options_that_do_not_go_together_are_refused() {
    for given in [
        &["--json", "--metrics"][..],
        &["--watch", "--wait", "3"],
        &["--watch", "--metrics"],
        &["--wait"],
        &["--wait", "-1"],
        &["--steady", "soon"],
        &["--leader", "somebody"],
        &["--for", "tea"],
    ] {
        assert!(refused(given), "{given:?}");
    }
}

/// A folder of this test's own.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let name = format!("anyway-ptp-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        Folder(folder)
    }

    fn clocks(&self) -> Vec<Found> {
        clocks(std::slice::from_ref(&self.0))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn what_is_written_is_read_and_goes_with_the_clock() {
    let folder = Folder::new("round");
    let writer = Writer::in_folder(&folder.0, false);
    let mut clock = good();
    clock.reasons = Reason::one_of_each()
        .into_iter()
        .map(|r| reason(r, "note", "stops"))
        .collect();
    writer.write(&clock).unwrap();
    let read = folder.clocks();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].written, clock);
    assert!(!read[0].silent());
    assert!(std::fs::metadata(writer.path()).unwrap().len() < 64 * 1024);
    drop(writer);
    assert!(folder.clocks().is_empty());
}

#[test]
fn a_file_of_another_boot_or_of_a_process_that_has_gone_is_passed_over() {
    let folder = Folder::new("old");
    let writer = Writer::in_folder(&folder.0, false);
    let mut clock = good();
    clock.boot = Some("another".into());
    writer.write(&clock).unwrap();
    assert!(folder.clocks().is_empty());
    // Old, and its process there: it hangs.
    let mut clock = good();
    clock.written_ns -= 10 * S;
    writer.write(&clock).unwrap();
    let read = folder.clocks();
    assert!(read.len() == 1 && read[0].silent());
    // One whose process has gone is passed over at once, not when it is old;
    // one whose number counts in a container is not known to have.
    if cfg!(target_os = "linux") {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let mut dead = good();
        (dead.pid, dead.process_began) = (child.id(), None);
        // Dead, and not waited for yet.
        std::thread::sleep(Duration::from_millis(300));
        writer.write(&dead).unwrap();
        assert!(folder.clocks().is_empty());
        child.wait().unwrap();
        writer.write(&dead).unwrap();
        assert!(folder.clocks().is_empty());
        dead.process_space = Some("pid:[1]".into());
        writer.write(&dead).unwrap();
        assert_eq!(folder.clocks().len(), 1);
    }
    // Its number went to another process.
    if cfg!(target_os = "linux") {
        clock.process_began = Some(1);
        writer.write(&clock).unwrap();
        assert!(folder.clocks().is_empty());
    }
    // The next clock that starts takes the file away.
    clock.boot = Some("another".into());
    writer.write(&clock).unwrap();
    let left = writer.path().to_path_buf();
    sweep(&folder.0);
    assert!(!left.exists());
}

#[cfg(unix)]
#[test]
fn files_are_written_and_read_only_where_nobody_else_can_write() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode() & 0o777;
    let folder = Folder::new("modes");
    let writer = Writer::in_folder(&folder.0, false);
    writer.write(&good()).unwrap();
    assert_eq!((mode(&folder.0), mode(writer.path())), (0o700, 0o600));
    let open = Folder::new("open");
    let for_all = Writer::in_folder(&open.0, true);
    for_all.write(&good()).unwrap();
    assert_eq!((mode(&open.0), mode(for_all.path())), (0o755, 0o644));
    // Others may write in it: neither written nor read.
    std::fs::set_permissions(&open.0, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(for_all.write(&good()).is_err());
    assert!(open.clocks().is_empty());
    // A link in the folder's place.
    let link = Folder::new("link");
    std::os::unix::fs::symlink(&folder.0, &link.0).unwrap();
    assert!(Writer::in_folder(&link.0, true).write(&good()).is_err());
    assert!(link.clocks().is_empty());
    std::fs::remove_file(&link.0).unwrap();
    // A link in the file's place is not followed, in reading or in writing.
    let elsewhere = folder.0.join("precious");
    std::fs::write(&elsewhere, "mine").unwrap();
    std::os::unix::fs::symlink(&elsewhere, writer.path().with_extension("new")).unwrap();
    writer.write(&good()).unwrap();
    assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "mine");
    let good_file = std::fs::read_to_string(writer.path()).unwrap();
    std::fs::write(&elsewhere, good_file).unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder.0.join("ptp-1-1.toml")).unwrap();
    assert_eq!(folder.clocks().len(), 1);
    // Too long, or no state at all.
    std::fs::write(folder.0.join("ptp-2-1.toml"), " ".repeat(70_000)).unwrap();
    std::fs::write(folder.0.join("ptp-3-1.toml"), "state = 3").unwrap();
    assert_eq!(folder.clocks().len(), 1);
}

/// systemd removes a service's folder when it stops; and a service has one of
/// its own within.
#[test]
fn a_folder_that_goes_is_made_again_and_one_within_is_looked_into() {
    let folder = Folder::new("gone");
    let writer = Writer::in_folder(&folder.0, false);
    writer.write(&good()).unwrap();
    std::fs::remove_dir_all(&folder.0).unwrap();
    assert!(folder.clocks().is_empty());
    writer.write(&good()).unwrap();
    assert_eq!(folder.clocks().len(), 1);
    let within = Writer::in_folder(&folder.0.join("unit"), false);
    within.write(&good()).unwrap();
    assert_eq!(folder.clocks().len(), 2);
}

#[test]
fn a_file_is_whole_whoever_reads_it_while_it_is_written() {
    let folder = Folder::new("whole");
    let writer = Writer::in_folder(&folder.0, false);
    let clock = good();
    writer.write(&clock).unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    assert_eq!(folder.clocks().len(), 1);
                }
            });
        }
        for _ in 0..300 {
            writer.write(&clock).unwrap();
            // A clock writes four times a second at most.
            std::thread::sleep(Duration::from_millis(5));
        }
        done.store(true, Ordering::Relaxed);
    });
}

/// Who comes later reads what is led, what is asked and since when.
#[test]
fn the_networks_led_and_a_question_are_shown() {
    let mut clock = good();
    let network = |address: &str, gets_time, text: &str| WrittenNetwork {
        address: address.into(),
        state: "holding".into(),
        gets_time,
        text: text.into(),
        ..WrittenNetwork::default()
    };
    clock.networks = vec![
        network("192.0.2.5", true, "A"),
        network("192.0.2.77", false, "B"),
    ];
    clock.questions = vec![WrittenQuestion {
        code: "jump".into(),
        since_ns: clock.written_ns - 3 * 3600 * S,
        jump_ns: Some(5 * S),
        doubt: Some("worse".into()),
        networks: vec!["192.0.2.5".into()],
        without_time: vec!["192.0.2.77".into()],
        text: "Go on?".into(),
        next: "So.".into(),
    }];
    let back: Written = toml::from_str(&toml::to_string(&clock).unwrap()).unwrap();
    assert_eq!(back, clock);
    let all = [found(clock)];
    let text = args(&[]).text(&all);
    let wanted = "It leads other networks too:\n  192.0.2.5       A\n  192.0.2.77      B\n! Go \
                  on?\n  Asked for 3 h. So.";
    assert!(text.ends_with(wanted), "{text}");
    assert_eq!(args(&[]).exit(&all), 0);
    let json = show::json(&all);
    let question = "\"questions\":[{\"code\":\"jump\",\"since_s\":10800,\"jump_ns\":5000000000,\
                    \"doubt\":\"worse\",\"networks\":[\"192.0.2.5\"],\
                    \"without_time\":[\"192.0.2.77\"]";
    assert!(json.contains(question), "{json}");
    let metrics = show::metrics(&all);
    for line in [
        "anyway_ptp_lead_gets_time{domain=\"110\",interface=\"192.0.2.10\",network=\"192.0.2.77\"} 0",
        "code=\"jump\",network=\"192.0.2.5\"} 10800",
    ] {
        assert!(metrics.contains(line), "{line}\n{metrics}");
    }
    // Of a clock that leads no other there is nothing to say.
    let text = args(&[]).text(&[found(good())]);
    assert!(!text.contains("other networks"), "{text}");
}

#[test]
fn json_says_null_for_what_is_not_known() {
    let mut clock = good();
    clock.reasons = vec![
        reason(Reason::LeaderMoves { off_ns: None }, "stops", "stops"),
        reason(Reason::Leader37 { seconds: 37 }, "note", "stops"),
    ];
    let json = show::json(&[found(clock)]);
    for part in [
        "{\"schema\":1,\"clocks\":[{\"program\":\"ptp\",",
        "\"age_ms\":0,\"answers\":true,\"interface\":\"192.0.2.10\",\"domain\":110,\
         \"state\":\"locked\",\"state_since_s\":102,\"for\":\"audio\",\
         \"ready\":{\"audio\":\"yes\",\"time_of_day\":\"not_set_here\",\"since_s\":100}",
        "\"code\":\"leader_moves\",\"level\":\"stops\"",
        "\"fields\":{\"us\":null}",
        "\"fields\":{\"seconds\":37}",
        "\"accuracy\":\"0xfe\",\"time_traceable\":null",
        "\"time_error_ns\":null",
        "\"leader_minus_computer_s\":null,\"compared\":\"not_checked\"",
        "\"system_clock\":null",
    ] {
        assert!(json.contains(part), "{part}\n{json}");
    }
    assert_eq!(show::json(&[]), "{\"schema\":1,\"clocks\":[]}");
}

/// A path delay that changed for good: a note beside "yes", with its numbers
/// for people and for programs, and exit status 0.
#[test]
fn a_path_delay_that_changed_is_shown_beside_the_yes() {
    let mut clock = good();
    let changed = Reason::PathDelayChanged {
        leader: ClockIdentity::parse(LEADER).unwrap(),
        before_ns: 21_000,
        now_ns: 9_521_000,
        seconds: 133,
        error_ns: 9_500_000,
    };
    clock.reasons = vec![reason(changed, "note", "note")];
    let all = [found(clock)];
    let text = args(&[]).text(&all);
    let wanted = format!(
        "Ready for audio: yes. Time of day: this command does not set the computer's clock.\n\
         - Path delay to the leader {LEADER}: 21 µs before, 9.5 ms now, changed 133 s ago. \
         Possible time error: up to 9.5 ms, if only one direction changed.\n  Source: PTP mean \
         path delay, which does not show the direction."
    );
    assert!(text.contains(&wanted), "{text}");
    assert!(text.starts_with("Locked. "), "{text}");
    assert_eq!(args(&[]).exit(&all), 0);
    assert_eq!(args(&["--wait", "1", "--leader", "any"]).exit(&all), 0);
    let json = show::json(&all);
    for part in [
        "\"state\":\"locked\"",
        "\"ready\":{\"audio\":\"yes\"",
        "\"code\":\"path_delay_changed\",\"level\":\"note\"",
        "\"before_us\":21,\"now_us\":9521,\"seconds\":133,\"error_us\":9500}",
    ] {
        assert!(json.contains(part), "{part}\n{json}");
    }
    let which = "domain=\"110\",interface=\"192.0.2.10\"";
    let metrics = show::metrics(&all);
    for line in [
        format!("anyway_ptp_ready{{{which},for=\"audio\"}} 1"),
        format!("anyway_ptp_reason{{{which},code=\"path_delay_changed\"}} 1"),
        format!("anyway_ptp_path_delay_change_error_seconds{{{which}}} 0.0095"),
    ] {
        assert!(metrics.lines().any(|l| l == line), "{line}\n{metrics}");
    }
    let without = show::metrics(&[found(good())]);
    assert!(!without.contains("path_delay_change"), "{without}");
}

#[test]
fn metrics_name_no_clock_and_leave_out_what_is_not_known() {
    let mut clock = good();
    clock.scatter_ns = None;
    clock.reasons = vec![reason(Reason::AnotherProgram, "note", "note")];
    let text = show::metrics(&[found(clock)]);
    let which = "domain=\"110\",interface=\"192.0.2.10\"";
    for line in [
        format!("anyway_ptp_up{{{which}}} 1"),
        format!("anyway_ptp_state{{{which},state=\"locked\"}} 1"),
        format!("anyway_ptp_state{{{which},state=\"leading\"}} 0"),
        format!("anyway_ptp_ready{{{which},for=\"audio\"}} 1"),
        format!("anyway_ptp_reason{{{which},code=\"another_program\"}} 1"),
        format!("anyway_ptp_path_delay_seconds{{{which}}} 0.000048"),
    ] {
        assert!(text.lines().any(|l| l == line), "{line}\n{text}");
    }
    assert!(!text.contains(LEADER) && !text.contains("scatter"));
    assert!(!text.contains("time_of_day"));
    let mut silent = found(good());
    silent.age_ns = 9 * S;
    let text = show::metrics(&[silent]);
    assert!(text.contains(" 0\n") && !text.contains("offset_seconds"));
    assert!(text.contains(&format!("anyway_ptp_ready{{{which},for=\"audio\"}} 0")));
}

/// Every option a sentence names is one of ours.
#[test]
fn each_option_named_in_a_reason_exists() {
    use clap::CommandFactory;
    fn known(command: &clap::Command, option: &str) -> bool {
        let here = command
            .get_arguments()
            .any(|a| a.get_long() == Some(option));
        here || command.get_subcommands().any(|c| known(c, option))
    }
    let command = crate::Cli::command();
    let mut named = 0;
    for reason in Reason::one_of_each() {
        for text in [reason.sentence(), reason.next_step()] {
            for word in text.split_whitespace().filter(|w| w.starts_with("--")) {
                let option = word
                    .trim_start_matches('-')
                    .trim_end_matches(['.', ',', ')', ':']);
                assert!(known(&command, option), "{option}: {text}");
                named += 1;
            }
        }
    }
    assert!(named >= 8, "{named}");
}

/// What `--watch` writes, with the question about a jump asked for each of
/// `asked` in turn, a look each: none where that is empty.
fn watched(given: &[&str], asked: &[&[&str]]) -> Vec<String> {
    let mut clock = good();
    clock.networks = vec![WrittenNetwork::default()];
    let looks = std::cell::Cell::new(0);
    let look = || {
        let networks = asked[looks.get().min(asked.len() - 1)];
        looks.set(looks.get() + 1);
        let mut clock = clock.clone();
        clock.questions = (!networks.is_empty())
            .then(|| WrittenQuestion {
                code: "jump".into(),
                since_ns: clock.written_ns - 60 * S,
                networks: networks.iter().map(|n| n.to_string()).collect(),
                text: "Go on?".into(),
                next: "So.".into(),
                ..WrittenQuestion::default()
            })
            .into_iter()
            .collect();
        vec![found(clock)]
    };
    let lines = std::cell::RefCell::new(Vec::new());
    let print = |line: &str| {
        lines.borrow_mut().push(line.to_string());
        true
    };
    super::watch(&args(given), &look, &|| looks.get() > asked.len(), &print).unwrap();
    lines.into_inner()
}

#[test]
fn watch_tells_a_question_when_it_is_asked_and_when_it_is_over() {
    const A: &str = "192.0.2.5";
    const B: &str = "192.0.2.77";
    let count = |lines: &[String], text: &str| lines.iter().filter(|l| l.contains(text)).count();
    let begun = "\"event\":\"question\"";
    let over = "\"event\":\"question_gone\"";
    // Open when it starts: told once, by the text of the clock without --json.
    let lines = watched(&["--watch", "--json"], &[&[A], &[A], &[A]]);
    assert_eq!(
        (count(&lines, begun), count(&lines, over)),
        (1, 0),
        "{lines:?}"
    );
    let lines = watched(&["--watch"], &[&[A], &[A], &[A]]);
    assert_eq!(count(&lines, "Go on?"), 1, "{lines:?}");
    // Asked later, then over.
    let asked: [&[&str]; 5] = [&[], &[], &[A], &[A], &[]];
    let lines = watched(&["--watch", "--json"], &asked);
    assert_eq!(
        (count(&lines, begun), count(&lines, over)),
        (1, 1),
        "{lines:?}"
    );
    let lines = watched(&["--watch"], &asked);
    assert_eq!(count(&lines, "Go on?"), 1, "{lines:?}");
    assert_eq!(count(&lines, "not asked any more"), 1, "{lines:?}");
    // One network fewer or more is the same question; another one is not.
    let lines = watched(&["--watch"], &[&[A, B], &[A], &[A, B], &[B]]);
    assert_eq!(count(&lines, "Go on?"), 1, "{lines:?}");
    assert_eq!(count(&lines, "not asked any more"), 0, "{lines:?}");
    let lines = watched(&["--watch"], &[&[A], &[B]]);
    assert_eq!(count(&lines, "Go on?"), 2, "{lines:?}");
    assert_eq!(count(&lines, "not asked any more"), 1, "{lines:?}");
}
