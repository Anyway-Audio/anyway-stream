// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A verdict: one check's outcome, with the clause that defines it.

#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use serde::{Deserialize, Serialize};

/// How a check came out, least to most serious.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Level {
    /// The check could not be made from what was seen; the text says what
    /// was missing.
    NotMeasured,
    /// The requirement is met.
    Pass,
    /// A fact worth reading that is neither met nor broken (a guess, or a
    /// figure no clause bounds).
    Info,
    /// A recommendation ("should") is not met, or something is unusual.
    Warn,
    /// A requirement ("shall") is not met.
    Fail,
}

impl Level {
    /// The word printed in the text report.
    pub fn word(self) -> &'static str {
        match self {
            Level::NotMeasured => "n/a ",
            Level::Pass => "pass",
            Level::Info => "info",
            Level::Warn => "WARN",
            Level::Fail => "FAIL",
        }
    }
}

/// One check's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Verdict {
    /// The check's stable name, such as `sender_timing`
    /// (docs/design/analyzer.md lists them).
    pub check: String,
    /// How it came out.
    pub level: Level,
    /// The clauses that define the check, such as `AES67-2023 7.5`. Empty
    /// when the threshold is this project's own; the text then says so.
    pub clauses: Vec<String>,
    /// What was measured and what it was held against, in one sentence.
    pub text: String,
    /// The bound the level was given by is this tool's own choice, not
    /// a figure from the clauses named: they define what is measured.
    #[serde(default)]
    pub own_bound: bool,
}

impl Verdict {
    pub(crate) fn new(check: &str, level: Level, clauses: &[&str], text: String) -> Verdict {
        Verdict {
            check: check.to_string(),
            level,
            clauses: clauses.iter().map(|c| c.to_string()).collect(),
            text,
            own_bound: false,
        }
    }
}

/// The checks whose level is given by a bound of this tool's own: no
/// standard sets the figure (any loss fails; 2 % of the sampling rate;
/// 1 ms of a step; 1.5 times the stated Sync rate; three changes of
/// leader in ten minutes; and the rest). [`Verdict::own_bound`] is set
/// on each, and its text says what the bound is.
pub const OWN_BOUNDS: [&str; 11] = [
    "sequence",
    "continuity",
    "rtp_timestamp",
    "sdp_sample_rate",
    "ttl",
    "ptp_excess_traffic",
    "ptp_delay_responses",
    "ptp_leader_changes",
    "ptp_master_contested",
    "ptp_time_steps",
    "st2022_7_recovery",
];

/// Sets [`Verdict::own_bound`] on the checks of [`OWN_BOUNDS`].
pub(crate) fn mark_own(mut verdicts: Vec<Verdict>) -> Vec<Verdict> {
    for v in &mut verdicts {
        v.own_bound = OWN_BOUNDS.contains(&v.check.as_str());
    }
    verdicts
}

/// The most serious level among `verdicts`; [`Level::NotMeasured`] for none.
pub fn worst(verdicts: &[Verdict]) -> Level {
    verdicts
        .iter()
        .map(|v| v.level)
        .max()
        .unwrap_or(Level::NotMeasured)
}
