// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The report: one section per step, its result first, then its figures
//! with their units; as text to read, and as `key=value` lines for a
//! program.

use std::fmt::Write as _;

/// How a step went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    /// It could not finish: interrupted, the peer went away, or something
    /// it needs was not there (no PTP master). What was measured is kept.
    Stopped,
    /// An earlier step's result meant this one was not run.
    NotRun,
    /// A machine slept during it (the library's `PtpEvent::Resumed`, or a
    /// sending session's own count of sleeps): its figures measure the
    /// sleep, not the network, so it neither passes nor fails. Run it
    /// again with sleep prevented.
    Invalid,
}

impl Outcome {
    pub fn word(self) -> &'static str {
        match self {
            Outcome::Pass => "PASS",
            Outcome::Fail => "FAIL",
            Outcome::Stopped => "STOPPED",
            Outcome::NotRun => "NOT RUN",
            Outcome::Invalid => "INVALID",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail => "fail",
            Outcome::Stopped => "stopped",
            Outcome::NotRun => "not-run",
            Outcome::Invalid => "invalid",
        }
    }
}

/// One figure: a name for programs, words for people, a value and its
/// unit.
#[derive(Debug, Clone, PartialEq)]
pub struct Figure {
    pub key: String,
    pub label: String,
    pub value: String,
    pub unit: &'static str,
}

impl Figure {
    pub fn new(key: &str, label: &str, value: impl ToString, unit: &'static str) -> Figure {
        Figure {
            key: key.to_string(),
            label: label.to_string(),
            value: value.to_string(),
            unit,
        }
    }
}

/// One step's section.
#[derive(Debug, Clone, PartialEq)]
pub struct StepReport {
    /// For people: "stream A->B, 2 channels, 30 s".
    pub name: String,
    /// For programs: "stream_a_to_b".
    pub key: String,
    pub outcome: Outcome,
    /// Why it did not pass: each failed check, or why it stopped.
    pub reasons: Vec<String>,
    /// Worth knowing, but not a failure.
    pub warnings: Vec<String>,
    pub figures: Vec<Figure>,
    /// For a stream that was sent: whether its sending thread was given
    /// real-time scheduling (the warning in `warnings` is its words).
    /// `None` for other steps, for a stream nothing was sent of, and in
    /// a report read back from its text.
    pub sender_realtime: Option<bool>,
}

impl StepReport {
    pub fn new(name: impl Into<String>, key: impl Into<String>) -> StepReport {
        StepReport {
            name: name.into(),
            key: key.into(),
            outcome: Outcome::NotRun,
            reasons: Vec::new(),
            warnings: Vec::new(),
            figures: Vec::new(),
            sender_realtime: None,
        }
    }
}

/// The whole report.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub plan: String,
    /// This machine's address (A), and the peer's (B).
    pub this: String,
    pub peer: String,
    pub steps: Vec<StepReport>,
}

/// The format of the `key=value` file, raised when a key changes meaning.
pub const FORMAT: u32 = 1;
/// The file `--report` writes when given no name. `.gitignore` ignores it.
pub const DEFAULT_REPORT: &str = "paradiso-bench-report.txt";

impl Report {
    /// PASS only when every step passed; FAIL when any failed; otherwise
    /// STOPPED.
    pub fn outcome(&self) -> Outcome {
        if self.steps.is_empty() {
            return Outcome::Stopped;
        }
        if self.steps.iter().any(|s| s.outcome == Outcome::Fail) {
            Outcome::Fail
        } else if self.steps.iter().any(|s| s.outcome == Outcome::Invalid) {
            Outcome::Invalid
        } else if self.steps.iter().all(|s| s.outcome == Outcome::Pass) {
            Outcome::Pass
        } else {
            Outcome::Stopped
        }
    }

    /// The report to read.
    pub fn text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "paradiso-bench report: {} (plan {})",
            self.outcome().word(),
            self.plan
        );
        let _ = writeln!(
            out,
            "A is this machine, {}; B is the peer, {}.",
            self.this, self.peer
        );
        for step in &self.steps {
            let _ = writeln!(out);
            let _ = writeln!(out, "{}  {}", step.outcome.word(), step.name);
            for reason in &step.reasons {
                let _ = writeln!(out, "  why: {reason}");
            }
            for warning in &step.warnings {
                let _ = writeln!(out, "  warning: {warning}");
            }
            for figure in &step.figures {
                let unit = match figure.unit {
                    _ if figure.value == "n/a" || figure.value == "-" => String::new(),
                    "" => String::new(),
                    unit => format!(" {unit}"),
                };
                let _ = writeln!(out, "  {}: {}{unit}", figure.label, figure.value);
            }
        }
        out
    }

    /// The report for a program: `key=value` lines, one figure each,
    /// under `step.N.`.
    pub fn machine(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# paradiso-bench report. It holds addresses and clock identities: \
             do not commit or publish it."
        );
        let _ = writeln!(out, "format={FORMAT}");
        let _ = writeln!(out, "result={}", self.outcome().key());
        let _ = writeln!(out, "plan={}", self.plan);
        let _ = writeln!(out, "a={}", self.this);
        let _ = writeln!(out, "b={}", self.peer);
        for (n, step) in self.steps.iter().enumerate() {
            let at = format!("step.{}", n + 1);
            let _ = writeln!(out, "{at}.key={}", step.key);
            let _ = writeln!(out, "{at}.name={}", step.name);
            let _ = writeln!(out, "{at}.result={}", step.outcome.key());
            for (i, reason) in step.reasons.iter().enumerate() {
                let _ = writeln!(out, "{at}.why.{}={reason}", i + 1);
            }
            for (i, warning) in step.warnings.iter().enumerate() {
                let _ = writeln!(out, "{at}.warning.{}={warning}", i + 1);
            }
            for figure in &step.figures {
                let _ = writeln!(out, "{at}.{}={}", figure.key, figure.value);
            }
        }
        out
    }
}

/// Writes the report file so that only its owner can read it, and never
/// through a link: a new file is made with mode 0600 (`O_CREAT|O_EXCL`,
/// so not over one made meanwhile); an existing one is opened without
/// following a symbolic link (`O_NOFOLLOW`, and `O_NONBLOCK` so that a
/// FIFO cannot hold it up), and taken only if it is a regular file owned
/// by this user: then it is emptied and set to 0600 before anything is
/// written. Anything else is refused.
#[cfg(unix)]
pub fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(flags)
        .open(path);
    let mut file = match created {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(flags)
                .open(path)?;
            let meta = file.metadata()?;
            // SAFETY: geteuid only reads this process's user id.
            let me = unsafe { libc::geteuid() };
            if !meta.file_type().is_file() {
                return Err(std::io::Error::other(
                    "it exists and is not a regular file: give another --report name",
                ));
            }
            if meta.uid() != me {
                return Err(std::io::Error::other(
                    "it exists and belongs to another user: give another --report name",
                ));
            }
            file.set_len(0)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file
        }
        Err(error) => return Err(error),
    };
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(not(unix))]
pub use crate::portable::write_private;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "benchtool-report-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn the_report_file_is_private_and_never_follows_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("private");
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // A new file: made 0600.
        let path = dir.join("report.txt");
        write_private(&path, "one\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
        assert_eq!(mode(&path), 0o600);
        // An existing regular file of this user: truncated, and 0600.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&path, "a much longer old report\n").unwrap();
        write_private(&path, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        assert_eq!(mode(&path), 0o600);
        // A symbolic link, even to a file of this user: refused, the
        // target untouched.
        let target = dir.join("target.txt");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_private(&link, "three\n").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        // A directory, and a FIFO: refused.
        assert!(write_private(&dir, "x").is_err());
        let fifo = dir.join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: makes a FIFO at a path of this test's own directory.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let error = write_private(&fifo, "x").unwrap_err();
        assert!(!error.to_string().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn step(name: &str, outcome: Outcome) -> StepReport {
        StepReport {
            outcome,
            ..StepReport::new(name, name.replace(' ', "_"))
        }
    }

    fn report(outcomes: &[Outcome]) -> Report {
        Report {
            plan: "quick".into(),
            this: "192.0.2.10".into(),
            peer: "192.0.2.20:47067".into(),
            steps: outcomes
                .iter()
                .enumerate()
                .map(|(n, o)| step(&format!("step {n}"), *o))
                .collect(),
        }
    }

    #[test]
    fn the_whole_passes_only_when_every_step_did() {
        use Outcome::*;
        assert_eq!(report(&[Pass, Pass, Pass]).outcome(), Pass);
        assert_eq!(report(&[Pass, Fail, Pass]).outcome(), Fail);
        assert_eq!(report(&[Pass, Fail, Stopped]).outcome(), Fail);
        assert_eq!(report(&[Pass, Stopped, NotRun]).outcome(), Stopped);
        assert_eq!(report(&[Pass, NotRun]).outcome(), Stopped);
        assert_eq!(report(&[]).outcome(), Stopped);
        // A step a sleep made invalid: the whole is INVALID, unless
        // something else failed.
        assert_eq!(report(&[Pass, Invalid, Pass]).outcome(), Invalid);
        assert_eq!(report(&[Pass, Invalid, Stopped]).outcome(), Invalid);
        assert_eq!(report(&[Fail, Invalid]).outcome(), Fail);
        assert_eq!(Invalid.word(), "INVALID");
        assert_eq!(Invalid.key(), "invalid");
    }

    #[test]
    fn the_text_puts_each_result_first_and_the_units_after_the_values() {
        let mut r = report(&[Outcome::Pass, Outcome::Fail]);
        r.steps[1].name = "stream A->B, 2 channels, 30 s".into();
        r.steps[1].reasons.push("1 frame held wrong audio".into());
        r.steps[1]
            .warnings
            .push("B's link is not known to be wired".into());
        r.steps[1].figures.push(Figure::new(
            "arrival_us_median",
            "arrival, median",
            1130,
            "us",
        ));
        r.steps[1]
            .figures
            .push(Figure::new("wrong", "frames wrong", 1, ""));
        let text = r.text();
        let expected = "\
paradiso-bench report: FAIL (plan quick)
A is this machine, 192.0.2.10; B is the peer, 192.0.2.20:47067.

PASS  step 0

FAIL  stream A->B, 2 channels, 30 s
  why: 1 frame held wrong audio
  warning: B's link is not known to be wired
  arrival, median: 1130 us
  frames wrong: 1
";
        assert_eq!(text, expected);
    }

    #[test]
    fn the_file_has_one_figure_a_line() {
        let mut r = report(&[Outcome::Stopped]);
        r.steps[0].reasons.push("the peer went away".into());
        r.steps[0]
            .figures
            .push(Figure::new("sent", "packets sent", 12, ""));
        let machine = r.machine();
        let lines: Vec<&str> = machine.lines().collect();
        assert!(lines[0].starts_with("# ") && lines[0].contains("do not commit"));
        assert_eq!(
            &lines[1..],
            &[
                "format=1",
                "result=stopped",
                "plan=quick",
                "a=192.0.2.10",
                "b=192.0.2.20:47067",
                "step.1.key=step_0",
                "step.1.name=step 0",
                "step.1.result=stopped",
                "step.1.why.1=the peer went away",
                "step.1.sent=12",
            ]
        );
    }
}
