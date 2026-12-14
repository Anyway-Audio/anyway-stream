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
}

impl Outcome {
    pub fn word(self) -> &'static str {
        match self {
            Outcome::Pass => "PASS",
            Outcome::Fail => "FAIL",
            Outcome::Stopped => "STOPPED",
            Outcome::NotRun => "NOT RUN",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail => "fail",
            Outcome::Stopped => "stopped",
            Outcome::NotRun => "not-run",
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

#[cfg(test)]
mod tests {
    use super::*;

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
