// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway ptp status`: what the PTP clocks of Anyway on this computer are
//! doing, whether they are ready, and why not.
//!
//! Every program here that runs a clock has a thread of its own for this
//! ([`Reporter`]): it looks at the clock four times a second, at ordinary
//! priority, and writes what [`anyway_stream::ptp_condition`] says of it to a
//! small file. The command reads those files. Nothing listens for it, on the
//! network or on this machine, and the clock and the audio have no part in
//! it.

mod file;
pub(crate) mod led;
mod show;

use std::io::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::text::shown;
use anyway_stream::ptp_condition::{Condition, Event, Purpose, SysFacts, Watch, STEADY_NS};
use anyway_stream::ptp_service::PtpService;
use clap::{Args, ValueEnum};

use crate::lines::say;
use crate::Result;
use file::{Found, Writer, Written, WrittenReason};

const LOOK: Duration = Duration::from_millis(250);
/// The file is written on every change, and at least this often.
const WRITE_NS: i64 = 1_000_000_000;
/// Lines kept for a program that does not take them.
const LINES_KEPT: usize = 64;

/// What the thread and its program share.
#[derive(Default)]
struct Shared {
    sys: Mutex<Option<SysFacts>>,
    leading: Mutex<led::Leading>,
    lines: Mutex<Vec<String>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Watches one clock for as long as it lives, and writes its state.
pub struct Reporter {
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Reporter {
    /// For the clock of `anyway PROGRAM`, which is there for `purpose`. It
    /// keeps no hold on the clock.
    pub fn start(program: &'static str, purpose: Purpose, service: &Arc<PtpService>) -> Reporter {
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared::default());
        let watch = Watch::new(service);
        let writer = match Writer::new() {
            Ok(writer) => Some(writer),
            Err(error) => {
                say!("`anyway ptp status` does not show this clock: {error}");
                None
            }
        };
        let thread = {
            let (stop, shared, service) = (stop.clone(), shared.clone(), Arc::downgrade(service));
            std::thread::Builder::new()
                .name("ptp-status".into())
                .spawn(move || report(program, purpose, &service, watch, writer, &shared, &stop))
        };
        if let Err(error) = &thread {
            say!("`anyway ptp status` does not show this clock: {error}");
        }
        Reporter {
            stop,
            shared,
            thread: thread.ok(),
        }
    }

    /// What `ptp sys` knows of the computer's own clock.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn tell(&self, sys: &SysFacts) {
        *lock(&self.shared.sys) = Some(sys.clone());
    }

    /// What the program knows of the networks it leads beside its own.
    pub(crate) fn leading(&self, leading: led::Leading) {
        *lock(&self.shared.leading) = leading;
    }

    /// What there is to say since the last call: what the clock does when
    /// that changes, and each trouble with what to do.
    pub fn lines(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.shared.lines))
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

fn report(
    program: &str,
    purpose: Purpose,
    service: &Weak<PtpService>,
    mut watch: Watch,
    writer: Option<Writer>,
    shared: &Shared,
    stop: &AtomicBool,
) {
    let mut narration = Narration::default();
    let mut last: Option<(Vec<String>, i64)> = None;
    let mut is_shown = true;
    let mut since = led::Since::default();
    while !stop.load(Ordering::Relaxed) {
        let (condition, leads) = {
            let Some(service) = service.upgrade() else {
                return;
            };
            let sys = lock(&shared.sys).clone();
            (watch.look(&service, sys.as_ref()), service.leads())
        };
        let mut written = Written::of(&condition, program, purpose);
        let leading = lock(&shared.leading).clone();
        led::write(&mut written, &leads, &leading, &mut since);
        let said = narration.lines(&condition, &written, purpose);
        if !said.is_empty() {
            let mut lines = lock(&shared.lines);
            lines.extend(said);
            let over = lines.len().saturating_sub(LINES_KEPT);
            lines.drain(..over);
        }
        if let Some(writer) = &writer {
            let is = [&written.state, &written.audio, &written.time_of_day];
            let codes = written.reasons.iter().map(|reason| &reason.code);
            let networks = written.networks.iter().map(|network| &network.state);
            let questions = written.questions.iter().map(|question| &question.code);
            let is = is.into_iter().chain(codes).chain(networks);
            let is: Vec<String> = is.chain(questions).cloned().collect();
            let due = last.as_ref().is_none_or(|(was, at)| {
                // A little early rather than a look late.
                *was != is || condition.at_ns - at >= WRITE_NS - WRITE_NS / 8
            });
            if due {
                // Said once, and tried again at the next look.
                let done = writer.write(&written);
                match &done {
                    Ok(()) if !is_shown => say!("`anyway ptp status` shows this clock again"),
                    Err(error) if is_shown => {
                        say!("`anyway ptp status` does not show this clock: {error}");
                    }
                    _ => {}
                }
                is_shown = done.is_ok();
                if is_shown {
                    last = Some((is, condition.at_ns));
                }
            }
        }
        std::thread::park_timeout(LOOK);
    }
}

/// What a running clock says of itself as it goes.
#[derive(Default)]
struct Narration {
    number: u64,
    headline: String,
    /// The reasons told, by code, with their sentence.
    told: Vec<(&'static str, String)>,
}

impl Narration {
    fn lines(&mut self, now: &Condition, written: &Written, purpose: Purpose) -> Vec<String> {
        let mut lines = Vec::new();
        for change in now.changes.iter().filter(|c| c.number > self.number) {
            match &change.event {
                Event::Ready(of) if *of == purpose => lines.push(ready_line(purpose, true)),
                Event::NotReady(of) if *of == purpose => lines.push(ready_line(purpose, false)),
                Event::State(_) | Event::Leader(_) => {
                    let headline = show::headline(written);
                    if headline != self.headline {
                        lines.push(headline.clone());
                        self.headline = headline;
                    }
                }
                Event::Reason(code) => {
                    let all = written.reasons_for(purpose);
                    if let Some((reason, stops)) = all.iter().find(|(r, _)| r.code == *code) {
                        self.told.push((code, reason.text.clone()));
                        lines.push(show::trouble(reason, *stops));
                    }
                }
                Event::ReasonGone(code) => {
                    if let Some(at) = self.told.iter().position(|(told, _)| told == code) {
                        let (_, text) = self.told.remove(at);
                        lines.push(format!("No longer so: {text}"));
                    }
                }
                _ => {}
            }
        }
        self.number = now.changes.last().map_or(self.number, |c| c.number);
        let shown_lines = |text: String| -> Vec<String> { text.lines().map(shown_line).collect() };
        lines.into_iter().flat_map(shown_lines).collect()
    }
}

/// A line with anything that could drive a terminal escaped.
fn shown_line(line: &str) -> String {
    // A backslash stays one: the line may hold a Windows path to be copied.
    shown(line).to_string().replace("\\\\", "\\")
}

fn ready_line(purpose: Purpose, ready: bool) -> String {
    match (purpose, ready) {
        (Purpose::Audio, true) => "Ready for audio.",
        (Purpose::Audio, false) => "Not ready for audio any more.",
        (Purpose::TimeOfDay, true) => "Ready for the time of day.",
        (Purpose::TimeOfDay, false) => "Not ready for the time of day any more.",
    }
    .into()
}

// ----------------------------------------------------------------- the command

/// What the clock's time is wanted for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum For {
    /// Audio streams: every device follows the same clock, whatever its date
    Audio,
    /// The time of day of this computer (`ptp sys`)
    TimeOfDay,
}

/// Which leader is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskedLeader {
    Any,
    This(ClockIdentity),
}

fn asked_leader(text: &str) -> std::result::Result<AskedLeader, String> {
    if text.eq_ignore_ascii_case("any") {
        return Ok(AskedLeader::Any);
    }
    ClockIdentity::parse(text)
        .map(AskedLeader::This)
        .ok_or_else(|| {
            format!(
                "{text:?} is neither `any` nor a clock's identity, like 00-1D-C1-FF-FE-00-00-01"
            )
        })
}

fn seconds(text: &str) -> std::result::Result<f64, String> {
    match text.parse::<f64>() {
        Ok(seconds) if (0.0..=86_400.0).contains(&seconds) => Ok(seconds),
        _ => Err(format!(
            "{text:?} is not a number of seconds from 0 to 86400"
        )),
    }
}

/// `anyway ptp status`.
#[derive(Args, Debug)]
pub struct StatusArgs {
    /// One JSON object on standard output
    #[arg(long, conflicts_with = "metrics")]
    json: bool,
    /// Prometheus text on standard output, for node_exporter's text folder
    #[arg(long, conflicts_with_all = ["watch", "wait"])]
    metrics: bool,
    /// Print each change until stopped, with --json an object each
    #[arg(long, conflicts_with = "wait")]
    watch: bool,
    /// Ready for what [default: what the clock is there for: the time of day
    /// for `ptp sys`, audio for all others]
    #[arg(long = "for", value_enum, value_name = "WHAT")]
    purpose: Option<For>,
    /// Wait until ready, for this many seconds at most, then say how it is.
    /// A clock that is not started yet is waited for too
    #[arg(long, value_name = "SECONDS", value_parser = seconds)]
    wait: Option<f64>,
    /// How long ready must have held without a break. With 16 a lock that
    /// turns out to be a false one is ruled out too
    #[arg(long, value_name = "SECONDS", value_parser = seconds, default_value_t = STEADY_NS as f64 / 1e9)]
    steady: f64,
    /// Ready only while following this grandmaster, or `any`: not while this
    /// computer gives the time itself
    #[arg(long, value_name = "ID|any", value_parser = asked_leader)]
    leader: Option<AskedLeader>,
}

/// One clock, judged by what was asked.
struct Judged {
    purpose: Purpose,
    ready: bool,
    /// What was asked for beyond the clock's own answer, and is not so.
    asked: Option<String>,
}

impl StatusArgs {
    fn judge(&self, clock: &Found) -> Judged {
        let written = &clock.written;
        let purpose = match self.purpose {
            Some(For::Audio) => Purpose::Audio,
            Some(For::TimeOfDay) => Purpose::TimeOfDay,
            None => written.own_purpose(),
        };
        let steady_ns = (self.steady * 1e9) as i64;
        let (answer, since_ns) = written.answer(purpose);
        let held_ns = since_ns.map(|since| written.written_ns - since);
        let holds = held_ns.is_some_and(|held| held >= steady_ns);
        let follows = written.leader.as_ref();
        let asked = match self.leader {
            Some(AskedLeader::Any) if follows.is_none() => {
                Some("A leader to follow is asked for, and this clock follows none.".to_string())
            }
            Some(AskedLeader::This(id))
                if follows.is_none_or(|leader| leader.grandmaster != id.to_string()) =>
            {
                Some(format!(
                    "The clock {id} is asked for, and this clock does not follow it."
                ))
            }
            _ if !holds && file::is_yes(answer) => Some(format!(
                "It has held for {} s, and {} s are asked for.",
                held_ns.unwrap_or(0) / 1_000_000_000,
                self.steady
            )),
            _ => None,
        };
        Judged {
            purpose,
            ready: holds && asked.is_none() && !clock.silent(),
            asked,
        }
    }

    /// 0 ready, 1 no clock runs or one does not answer, 3 not ready.
    fn exit(&self, clocks: &[Found]) -> i32 {
        if clocks.is_empty() || clocks.iter().any(Found::silent) {
            1
        } else if clocks.iter().all(|clock| self.judge(clock).ready) {
            0
        } else {
            3
        }
    }

    fn text(&self, clocks: &[Found]) -> String {
        if clocks.is_empty() {
            return NO_CLOCK.into();
        }
        let blocks: Vec<String> = clocks
            .iter()
            .map(|clock| {
                let judged = self.judge(clock);
                let ready = (judged.purpose, judged.ready);
                let text = show::text(clock, ready, judged.asked.as_deref());
                match clocks.len() {
                    1 => text,
                    _ => format!("{}\n{text}", show::title(&clock.written)),
                }
            })
            .collect();
        shown_text(&blocks.join("\n\n"))
    }
}

const NO_CLOCK: &str = "No PTP clock of Anyway runs here that you may see.\n  Start one, for \
     example with anyway ptp. A clock in a container or of another user is not seen.";

/// What is said when none of the clocks that run is the one asked for with
/// `--interface` and `--domain`: which ones there are, if any.
fn none_of_these(running: &[Found]) -> String {
    if running.is_empty() {
        return NO_CLOCK.into();
    }
    let mut lines =
        vec!["No PTP clock of Anyway runs on that interface and in that domain.".into()];
    lines.extend(running.iter().map(|clock| {
        let written = &clock.written;
        format!(
            "  Running: {}, interface {}, PTP domain {}.",
            written.program, written.address, written.domain
        )
    }));
    shown_text(&lines.join("\n"))
}

fn shown_text(text: &str) -> String {
    let lines: Vec<String> = text.lines().map(shown_line).collect();
    lines.join("\n")
}

/// Writes to standard output; an error (nobody reads any more) ends the
/// command.
fn print(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        out.write_all(b"\n")?;
    }
    out.flush()
}

/// Runs the command. Gives the exit status: 0 ready, 1 no clock runs or none
/// answers, 3 a clock runs and is not ready.
pub fn run(
    args: &StatusArgs,
    interface: Option<std::net::Ipv4Addr>,
    domain: Option<u8>,
    stopped: fn() -> bool,
) -> Result<i32> {
    let folders = file::read_from();
    let look = || -> Vec<Found> {
        let mut clocks = file::clocks(&folders);
        clocks.retain(|clock| {
            let written = &clock.written;
            interface.is_none_or(|address| written.address == address.to_string())
                && domain.is_none_or(|domain| written.domain == domain)
        });
        clocks
    };
    if args.watch {
        let write = |text: &str| print(text).is_ok();
        return watch(args, &look, &stopped, &write);
    }
    let mut clocks = look();
    if let Some(limit) = args.wait {
        let end = Instant::now() + Duration::from_secs_f64(limit);
        let mut said = None;
        while args.exit(&clocks) != 0 && Instant::now() < end && !stopped() {
            if !args.json {
                let main = waits_for(args, &clocks);
                if said.as_ref() != Some(&main) {
                    print(&shown_text(&main))?;
                    said = Some(main);
                }
            }
            std::thread::sleep(Duration::from_millis(100));
            clocks = look();
        }
    }
    let code = args.exit(&clocks);
    if args.metrics {
        print(&show::metrics(&clocks))?;
    } else if args.json {
        print(&show::json(&clocks))?;
    } else if clocks.is_empty() {
        // As every other error: not where the answer of a clock would stand.
        crate::lines::last_words(none_of_these(&file::clocks(&folders)));
    } else {
        print(&args.text(&clocks))?;
    }
    Ok(code)
}

/// The clock of one program here, as [`of_program`] finds it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Shown {
    /// Ready for what it is there for.
    pub ready: bool,
    /// Everything about it, in lines; how the network card's clock stands
    /// first.
    pub text: String,
    /// The file of the card's clock, `/dev/ptpN`, if it sets one.
    pub card: Option<String>,
    /// Whether the text says already that the leader's date is wrong.
    pub names_the_date: bool,
    /// What is waited for, without the numbers that change all the time.
    pub waits: String,
}

/// The clock that `program` runs on this computer, if it is seen.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn of_program(program: &str) -> Option<Shown> {
    let args = StatusArgs {
        json: false,
        metrics: false,
        watch: false,
        purpose: None,
        wait: None,
        steady: STEADY_NS as f64 / 1e9,
        leader: None,
    };
    let mut clocks = file::clocks(&file::read_from());
    clocks.retain(|clock| clock.written.program == program);
    clocks.truncate(1);
    let clock = clocks.first()?;
    let judged = args.judge(clock);
    let ready = judged.ready;
    let text = show::text_of_the_card(clock, (judged.purpose, ready), judged.asked.as_deref());
    Some(Shown {
        ready,
        text: shown_text(&text),
        card: clock.written.card.as_ref().map(|card| card.device.clone()),
        names_the_date: {
            let mut codes = clock.written.reasons.iter().map(|reason| &reason.code);
            codes.any(|code| ["leader_1970", "leader_off"].contains(&code.as_str()))
        },
        waits: shown_text(&waits_for(&args, &clocks)),
    })
}

/// What is waited for, in a line for each clock: its state, and the reason
/// that stops it, without the numbers that change all the time.
fn waits_for(args: &StatusArgs, clocks: &[Found]) -> String {
    if clocks.is_empty() {
        return "Waiting: no PTP clock runs here yet.".into();
    }
    let lines: Vec<String> = clocks
        .iter()
        .map(|clock| {
            if clock.silent() {
                return "Waiting: the PTP clock does not answer.".to_string();
            }
            let judged = args.judge(clock);
            let headline = show::headline(&clock.written);
            let reasons = clock.written.reasons_for(judged.purpose);
            let routine = [
                "gathering",
                "still_listening",
                "time_settling",
                "adjusting",
                "card_settling",
            ];
            let main = |r: &&(&WrittenReason, bool)| r.1 && !routine.contains(&r.0.code.as_str());
            match reasons.iter().find(main) {
                // The numbers in it go on counting: said once for its code.
                Some((reason, _)) => format!("Waiting: {headline} ({})", reason.code),
                None => format!("Waiting: {headline}"),
            }
        })
        .collect();
    lines.join("\n")
}

/// `--watch`: how it is, then a line for each change, until `print` says that
/// nobody reads it.
fn watch(
    args: &StatusArgs,
    look: &dyn Fn() -> Vec<Found>,
    stopped: &dyn Fn() -> bool,
    print: &dyn Fn(&str) -> bool,
) -> Result<i32> {
    /// The clocks known, by process and interface, with the number of the
    /// last change told and whether it was silent.
    type Known = Vec<((u32, String), Written, u64, bool)>;
    let mut known: Known = Vec::new();
    let mut clocks = look();
    if !args.json && !print(&args.text(&clocks)) {
        return Ok(args.exit(&clocks));
    }
    let newest = |clock: &Written| clock.changes.last().map_or(0, |change| change.number);
    let mut first = true;
    while !stopped() {
        for clock in &clocks {
            let written = &clock.written;
            let key = (written.pid, written.address.clone());
            let several = clocks.len() > 1;
            let tell = |event: &str, code: &str, n: u64, line: String| {
                if args.json {
                    return print(&show::change_json(written, n, event, code));
                }
                let line = match several {
                    true => format!("{} {line}", show::title(written)),
                    false => line,
                };
                print(&shown_text(&line))
            };
            let Some(at) = known.iter().position(|(k, ..)| *k == key) else {
                let told = if first && !args.json {
                    newest(written)
                } else {
                    0
                };
                let mut was = written.clone();
                if args.json {
                    // Nothing has told of a question that is open already.
                    was.questions.clear();
                }
                known.push((key, was, told, clock.silent()));
                if !first && !args.json && !print(&args.text(std::slice::from_ref(clock))) {
                    return Ok(args.exit(&clocks));
                }
                continue;
            };
            let (_, was, told, silent) = &mut known[at];
            let mut open = true;
            if clock.silent() != *silent {
                *silent = clock.silent();
                open &= match *silent {
                    true => tell("silent", "clock_silent", *told, show::silent(clock)),
                    false => tell("answers", "", *told, "The clock answers again.".into()),
                };
            }
            let news = written.changes.iter().filter(|c| c.number > *told);
            let missed = written
                .changes
                .first()
                .map_or(0, |c| (c.number - 1).saturating_sub(*told));
            if missed > 0 && *told > 0 {
                open &= tell(
                    "missed",
                    &missed.to_string(),
                    *told,
                    format!("Changes not seen here: {missed}."),
                );
            }
            for change in news {
                let line = change_line(written, was, &change.event, &change.code);
                if let Some(line) = line.filter(|_| open) {
                    open &= tell(&change.event, &change.code, change.number, line);
                }
            }
            // They are no changes of the clock itself, and have no number. One
            // of the same kind that shares a network is the same: the others may
            // come and go.
            let asks = |of: &Written, question: &file::WrittenQuestion| {
                let same = |q: &file::WrittenQuestion| {
                    let shared = |network| question.networks.contains(network);
                    q.code == question.code
                        && (q.networks == question.networks || q.networks.iter().any(shared))
                };
                of.questions.iter().any(same)
            };
            for question in was.questions.iter().filter(|q| !asks(written, q)) {
                let line = "A question about the other networks is not asked any more.".into();
                open = open && tell("question_gone", &question.code, *told, line);
            }
            for question in written.questions.iter().filter(|q| !asks(was, q)) {
                let line = show::question(question, written);
                open = open && tell("question", &question.code, *told, line);
            }
            if !open {
                return Ok(args.exit(&clocks));
            }
            *told = newest(written).max(*told);
            *was = written.clone();
        }
        known.retain(|((pid, address), was, told, _)| {
            let there = clocks
                .iter()
                .any(|c| c.written.pid == *pid && c.written.address == *address);
            if !there {
                print(&if args.json {
                    show::change_json(was, *told, "ended", "")
                } else {
                    format!("The PTP clock with process number {pid} has ended.")
                });
            }
            there
        });
        first = false;
        std::thread::sleep(LOOK);
        clocks = look();
    }
    Ok(args.exit(&clocks))
}

/// The line for one change of the clock that was `was` and is `now`.
fn change_line(now: &Written, was: &Written, event: &str, code: &str) -> Option<String> {
    let reason = |of: &Written| of.reasons.iter().find(|r| r.code == code).cloned();
    let purpose = now.own_purpose();
    Some(match event {
        "state" if code == now.state => show::headline(now),
        "leader" if code != "none" => format!("It follows the clock {code} now."),
        "ready" if code == "audio" => ready_line(Purpose::Audio, true),
        "ready" => ready_line(Purpose::TimeOfDay, true),
        "not_ready" if code == "audio" => ready_line(Purpose::Audio, false),
        "not_ready" => ready_line(Purpose::TimeOfDay, false),
        "time_jumped" => "The time given jumped.".into(),
        "reason" => match reason(now) {
            Some(r) if r.level(purpose) == "silent" => return None,
            Some(r) => show::trouble(&r, r.level(purpose) == "stops"),
            None => format!("For a moment: {code}."),
        },
        "reason_gone" => match reason(was) {
            Some(r) if r.level(purpose) == "silent" => return None,
            Some(r) => format!("No longer so: {}", r.text),
            None => format!("No longer so: {code}."),
        },
        // Something it was only for a moment.
        "state" => format!("For a moment: {code}."),
        _ => return None,
    })
}

#[cfg(test)]
mod tests;
