// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What `anyway doctor` found: one line per check, as text or as JSON,
//! and the exit status that sums it up.

use std::fmt::Write as _;

/// How one check came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Status {
    /// Fine as far as this check can tell.
    Ok,
    /// Not checked: the system does not say, the check needs a
    /// permission it does not have, or it is not built for this system.
    Skip,
    /// Likely to cause trouble, or could not be ruled out.
    Warn,
    /// Will cause trouble.
    Fail,
}

impl Status {
    /// The word printed for it, padded to one width in the text.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Status::Ok => "OK",
            Status::Skip => "SKIP",
            Status::Warn => "WARN",
            Status::Fail => "FAIL",
        }
    }

    /// The lower-case word in the JSON.
    fn json_word(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Skip => "skip",
            Status::Warn => "warn",
            Status::Fail => "fail",
        }
    }
}

/// One finding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Check {
    /// A short fixed name, such as `ptp` or `eee`: the same in every run,
    /// for scripts that read the JSON.
    pub(crate) id: &'static str,
    pub(crate) status: Status,
    /// One line: what was found.
    pub(crate) summary: String,
    /// One line: what to do about it, when there is something to do.
    pub(crate) fix: Option<String>,
    /// Further lines: what each part of the check saw.
    pub(crate) details: Vec<String>,
    /// The same facts for scripts, a JSON object, where the check has one.
    pub(crate) data: Option<String>,
}

impl Check {
    pub(crate) fn new(id: &'static str, status: Status, summary: impl Into<String>) -> Check {
        Check {
            id,
            status,
            summary: summary.into(),
            fix: None,
            details: Vec::new(),
            data: None,
        }
    }

    pub(crate) fn fix(mut self, fix: impl Into<String>) -> Check {
        self.fix = Some(fix.into());
        self
    }

    pub(crate) fn detail(mut self, line: impl Into<String>) -> Check {
        self.details.push(line.into());
        self
    }

    pub(crate) fn details(mut self, lines: impl IntoIterator<Item = String>) -> Check {
        self.details.extend(lines);
        self
    }
}

/// Exit status: nothing wrong found (SKIP included).
pub(crate) const EXIT_OK: i32 = 0;
/// Exit status: at least one WARN, no FAIL.
pub(crate) const EXIT_WARN: i32 = 3;
/// Exit status: at least one FAIL.
pub(crate) const EXIT_FAIL: i32 = 4;

/// The exit status for these checks: 4 with any FAIL, else 3 with any
/// WARN, else 0. (1 is kept for a run that could not be made at all, and
/// 2 for refused arguments, as for every other subcommand.)
pub(crate) fn exit_status(checks: &[Check]) -> i32 {
    match checks.iter().map(|c| c.status).max() {
        Some(Status::Fail) => EXIT_FAIL,
        Some(Status::Warn) => EXIT_WARN,
        _ => EXIT_OK,
    }
}

/// The version of the JSON object's layout: raised only if a field is
/// renamed or removed; fields and check ids are only ever added.
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// Every check, in the order printed. Each run lists every one; a check
/// that could not run on this system is there as SKIP.
pub(crate) const CHECK_IDS: [&str; 15] = [
    "interface",
    "link",
    "eee",
    "multicast",
    "igmp",
    "ptp",
    "ptp-identity",
    "dscp",
    "stamps",
    "time",
    "sessions",
    "ports",
    "firewall",
    "permissions",
    "realtime",
];

/// The checks in [`CHECK_IDS`]'s order, each once: a check missing (its
/// part of the run did not come back, or it is not made on this system)
/// is put in as SKIP saying why.
pub(crate) fn complete(mut checks: Vec<Check>, why_missing: impl Fn(&str) -> String) -> Vec<Check> {
    let mut out = Vec::with_capacity(CHECK_IDS.len());
    for id in CHECK_IDS {
        match checks.iter().position(|c| c.id == id) {
            Some(at) => out.push(checks.remove(at)),
            None => out.push(Check::new(id, Status::Skip, why_missing(id))),
        }
    }
    out
}

/// Where and how long the run was, for the head of the report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunFacts {
    pub(crate) version: &'static str,
    pub(crate) os: &'static str,
    pub(crate) interface_name: String,
    pub(crate) interface_address: String,
    pub(crate) domain: u8,
    /// The seconds actually listened (shorter after Ctrl-C).
    pub(crate) seconds: u64,
    /// Whether it ran as root (Linux and macOS), which hides missing
    /// permissions.
    pub(crate) root: bool,
}

fn counts(checks: &[Check]) -> [usize; 4] {
    let mut n = [0; 4];
    for check in checks {
        n[match check.status {
            Status::Ok => 0,
            Status::Warn => 1,
            Status::Fail => 2,
            Status::Skip => 3,
        }] += 1;
    }
    n
}

/// The report as text: a head line, one block per check, and a count.
pub(crate) fn text(facts: &RunFacts, checks: &[Check]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "anyway doctor {} on {}: interface {} ({}), PTP domain {}, listened {} s{}",
        facts.version,
        facts.os,
        facts.interface_name,
        facts.interface_address,
        facts.domain,
        facts.seconds,
        if facts.root { ", run as root" } else { "" }
    );
    out.push('\n');
    let width = checks.iter().map(|c| c.id.len()).max().unwrap_or(0);
    let indent = " ".repeat(6 + width + 2);
    for check in checks {
        let _ = writeln!(
            out,
            "{:<6}{:<width$}  {}",
            check.status.word(),
            check.id,
            check.summary
        );
        for line in &check.details {
            let _ = writeln!(out, "{indent}{line}");
        }
        if let Some(fix) = &check.fix {
            let _ = writeln!(out, "{indent}fix: {fix}");
        }
    }
    let [ok, warn, fail, skip] = counts(checks);
    let _ = writeln!(
        out,
        "\n{ok} OK, {warn} WARN, {fail} FAIL, {skip} not checked (SKIP). Exit status {}.",
        exit_status(checks)
    );
    out
}

/// `text` as a JSON string, quotes included (RFC 8259 7).
pub(crate) fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The report as one JSON object (see docs/COMMAND.md for its fields).
pub(crate) fn json(facts: &RunFacts, checks: &[Check]) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "{{\"schema_version\":{SCHEMA_VERSION},\"tool\":\"anyway doctor\",\"version\":{},\"os\":{},\"root\":{},\
         \"interface\":{{\"name\":{},\"address\":{}}},\"domain\":{},\"seconds\":{},\
         \"exit_status\":{},\"checks\":[",
        json_string(facts.version),
        json_string(facts.os),
        facts.root,
        json_string(&facts.interface_name),
        json_string(&facts.interface_address),
        facts.domain,
        facts.seconds,
        exit_status(checks)
    );
    for (i, check) in checks.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"id\":{},\"status\":\"{}\",\"summary\":{},\"fix\":{},\"details\":[",
            json_string(check.id),
            check.status.json_word(),
            json_string(&check.summary),
            check
                .fix
                .as_deref()
                .map(json_string)
                .unwrap_or_else(|| "null".into())
        );
        for (j, line) in check.details.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push_str(&json_string(line));
        }
        out.push(']');
        if let Some(data) = &check.data {
            let _ = write!(out, ",\"data\":{data}");
        }
        out.push('}');
    }
    let [ok, warn, fail, skip] = counts(checks);
    let _ = writeln!(
        out,
        "],\"counts\":{{\"ok\":{ok},\"warn\":{warn},\"fail\":{fail},\"skip\":{skip}}}}}"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> RunFacts {
        RunFacts {
            version: "0.0.0",
            os: "linux",
            interface_name: "eth0".into(),
            interface_address: "192.0.2.10".into(),
            domain: 0,
            seconds: 5,
            root: false,
        }
    }

    #[test]
    fn the_exit_status_is_the_worst_finding() {
        let ok = Check::new("a", Status::Ok, "fine");
        let skip = Check::new("b", Status::Skip, "not here");
        let warn = Check::new("c", Status::Warn, "hm");
        let fail = Check::new("d", Status::Fail, "no");
        assert_eq!(exit_status(&[]), EXIT_OK);
        assert_eq!(exit_status(&[ok.clone(), skip.clone()]), EXIT_OK);
        assert_eq!(exit_status(&[ok.clone(), warn.clone(), skip]), EXIT_WARN);
        assert_eq!(exit_status(&[fail, warn, ok]), EXIT_FAIL);
    }

    #[test]
    fn text_has_one_aligned_block_per_check_and_a_count() {
        let checks = vec![
            Check::new("ptp", Status::Ok, "a leader is heard").detail("domain 0"),
            Check::new("eee", Status::Warn, "Energy-Efficient Ethernet is on").fix("turn it off"),
        ];
        let text = text(&facts(), &checks);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("anyway doctor 0.0.0 on linux: interface eth0"));
        assert_eq!(lines[2], "OK    ptp  a leader is heard");
        assert_eq!(lines[3], "           domain 0");
        assert_eq!(lines[4], "WARN  eee  Energy-Efficient Ethernet is on");
        assert_eq!(lines[5], "           fix: turn it off");
        assert_eq!(
            lines[7],
            "1 OK, 1 WARN, 0 FAIL, 0 not checked (SKIP). Exit status 3."
        );
    }

    #[test]
    fn every_check_is_listed_once_in_a_fixed_order() {
        assert_eq!(
            CHECK_IDS,
            [
                "interface",
                "link",
                "eee",
                "multicast",
                "igmp",
                "ptp",
                "ptp-identity",
                "dscp",
                "stamps",
                "time",
                "sessions",
                "ports",
                "firewall",
                "permissions",
                "realtime"
            ]
        );
        let given = vec![
            Check::new("realtime", Status::Ok, "granted"),
            Check::new("ptp", Status::Warn, "none"),
        ];
        let all = complete(given, |id| format!("{id} not made here"));
        let ids: Vec<&str> = all.iter().map(|c| c.id).collect();
        assert_eq!(ids, CHECK_IDS);
        assert_eq!(all[5].status, Status::Warn);
        assert_eq!(all[14].status, Status::Ok);
        assert_eq!(all[0].status, Status::Skip);
        assert_eq!(all[0].summary, "interface not made here");
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_string("plain"), "\"plain\"");
        assert_eq!(json_string("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(json_string("x\ny\u{1}"), "\"x\\ny\\u0001\"");
        assert_eq!(json_string("µs"), "\"µs\"");
    }

    #[test]
    fn json_holds_every_check_and_the_counts() {
        let checks = vec![
            Check::new("ptp", Status::Fail, "two clocks share an identity")
                .fix("give one a new identity")
                .detail("one")
                .detail("two"),
            Check::new("igmp", Status::Skip, "needs root"),
        ];
        let json = json(&facts(), &checks);
        assert!(json.starts_with(
            "{\"schema_version\":1,\"tool\":\"anyway doctor\",\"version\":\"0.0.0\",\"os\":\"linux\",\"root\":false,"
        ));
        assert!(json.contains("\"interface\":{\"name\":\"eth0\",\"address\":\"192.0.2.10\"}"));
        assert!(json.contains("\"exit_status\":4"));
        assert!(json.contains(
            "{\"id\":\"ptp\",\"status\":\"fail\",\"summary\":\"two clocks share an identity\",\
             \"fix\":\"give one a new identity\",\"details\":[\"one\",\"two\"]}"
        ));
        assert!(json.contains(
            "{\"id\":\"igmp\",\"status\":\"skip\",\"summary\":\"needs root\",\"fix\":null,\"details\":[]}"
        ));
        assert!(json
            .trim_end()
            .ends_with("\"counts\":{\"ok\":0,\"warn\":0,\"fail\":1,\"skip\":1}}"));
        // Balanced, as a cheap check that it is one object.
        assert_eq!(json.matches('{').count(), json.matches('}').count());
        assert_eq!(json.matches('[').count(), json.matches(']').count());
    }
}
