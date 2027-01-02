// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A clock's state as people and programs read it: plain lines, one JSON
//! object, and Prometheus text.

use std::fmt::Write as _;

use anyway_stream::ptp_condition::{Purpose, State};

use super::file::{
    is_yes, purpose_code, Found, Written, WrittenField, WrittenNetwork, WrittenQuestion,
    WrittenReason,
};
use crate::doctor::report::json_string;

const S: i64 = 1_000_000_000;

/// A length of time in the unit that reads best.
fn span(ns: i64) -> String {
    if ns.unsigned_abs() < 1_000 {
        return "less than 1 µs".into();
    }
    let ns = ns.unsigned_abs() as f64;
    let (value, unit) = if ns >= 1e9 {
        (ns / 1e9, "s")
    } else if ns >= 1e6 {
        (ns / 1e6, "ms")
    } else {
        (ns / 1e3, "µs")
    };
    if (value * 10.0).round() < 100.0 && unit != "µs" {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.0} {unit}")
    }
}

/// The first line: what the clock does. "Locked" stands only where the clock
/// itself says so.
pub(super) fn headline(clock: &Written) -> String {
    let domain = clock.domain;
    let follows = match &clock.leader {
        Some(leader) => format!(
            "It follows the clock {}, its leader, in PTP domain {domain}.",
            leader.grandmaster
        ),
        None => format!("It is in PTP domain {domain}."),
    };
    match state(clock) {
        Some(State::Locked) => format!("Locked. {follows}"),
        Some(State::Unsure) => format!("Not sure of its time. {follows}"),
        Some(State::Adjusting) => format!("Moving to the leader's time. {follows}"),
        Some(State::Holding) => {
            format!("Runs on alone, on the last time it had. {follows}")
        }
        Some(State::Locking) => format!("Still measuring. {follows}"),
        Some(State::Listening) => {
            format!("It listens for other clocks in PTP domain {domain}.")
        }
        Some(State::NoLeader) => {
            format!("It has no clock to follow in PTP domain {domain}.")
        }
        Some(State::Leading) => {
            format!("This computer gives the time itself in PTP domain {domain}.")
        }
        Some(State::NoNetwork) => "Its network interface is not there.".into(),
        // One that a newer version added.
        _ => format!("State: {}. {follows}", clock.state),
    }
}

fn state(clock: &Written) -> Option<State> {
    State::ALL.into_iter().find(|s| s.code() == clock.state)
}

/// What is measured, a line for each: the agreement with the leader, and the
/// way to it.
fn facts(clock: &Written) -> Vec<String> {
    let mut facts = Vec::new();
    // Beside a trouble with the time given it would be false comfort.
    let sure = clock.reasons.iter().all(|r| r.audio != "stops");
    let locked = state(clock) == Some(State::Locked) && sure;
    if let Some(offset_ns) = clock.offset_ns.filter(|_| locked) {
        facts.push(format!(
            "The leader's last time message was {} off this clock. That is agreement with the \
             leader, not accuracy: whether the leader is right does not show here.",
            span(offset_ns)
        ));
    }
    if clock.leader.is_some() {
        let stamps = match clock.stamps.as_str() {
            "card" => "The network card notes when messages come and go: the most exact way.",
            "system" => {
                "The system notes when messages come and go, not the network card: less exact. The \
                 answer below allows for it."
            }
            _ => {
                "This program notes when messages come and go, not the network card: the least \
                 exact way. The answer below allows for it."
            }
        };
        facts.push(match clock.path_delay_ns {
            Some(ns) => format!("A message takes {} from the leader to here.", span(ns)),
            None => "How long a message takes from the leader to here is not known yet.".into(),
        });
        facts.push(stamps.into());
    }
    // (With a leader, why it does not follow stands among the reasons.)
    if let Some(card) = &clock.card {
        if card.held || (clock.leader.is_none() && card.steps > 0) {
            facts.extend(of_the_card(clock));
        }
    }
    facts
}

/// How the network card's clock stands, where this clock sets it.
fn of_the_card(clock: &Written) -> Option<String> {
    let card = clock.card.as_ref()?;
    let device = &card.device;
    Some(match (card.held, card.offset_ns) {
        (true, Some(offset_ns)) => format!(
            "The network card's clock ({device}) follows the leader. When last measured it was \
             {} off.",
            span(offset_ns)
        ),
        (true, None) => format!("The network card's clock ({device}) follows the leader."),
        _ if clock.leader.is_some() => {
            format!("The network card's clock ({device}) is not on its leader's time now.")
        }
        _ if card.steps > 0 => format!(
            "The network card's clock ({device}) follows no leader now. It runs on alone, at the \
             rate it had, and drifts."
        ),
        _ => format!("The network card's clock ({device}) follows no leader yet."),
    })
}

/// The two answers in one line.
fn answers(clock: &Written, ready: Option<(Purpose, bool)>) -> String {
    let word = |purpose| match ready {
        Some((asked, yes)) if asked == purpose => {
            if yes {
                "yes"
            } else {
                "no"
            }
        }
        _ if is_yes(clock.answer(purpose).0) => "yes",
        _ => "no",
    };
    let time_of_day = word(Purpose::TimeOfDay);
    let not_checked = clock.reasons.iter().any(|r| r.code == "date_not_checked");
    let time = if clock.time_of_day == "not_set_here" {
        "Time of day: this command does not set the computer's clock.".into()
    } else if time_of_day == "yes" && not_checked {
        "Ready for the time of day: yes, on the leader's word alone.".into()
    } else {
        format!("Ready for the time of day: {time_of_day}.")
    };
    format!("Ready for audio: {}. {time}", word(Purpose::Audio))
}

/// A reason and what to do: `!` when it stops, `-` when it is good to know.
pub(super) fn trouble(reason: &WrittenReason, stops: bool) -> String {
    let mark = if stops { '!' } else { '-' };
    format!("{mark} {}\n  {}", reason.text, reason.next)
}

/// How long something has been so, for people.
fn age(ns: i64) -> String {
    match ns.max(0) / S {
        s @ ..120 => format!("{s} s"),
        s @ ..7_200 => format!("{} min", s / 60),
        s @ ..172_800 => format!("{} h", s / 3_600),
        s => format!("{} days", s / 86_400),
    }
}

/// What is asked, since when, and how it is answered.
pub(super) fn question(question: &WrittenQuestion, clock: &Written) -> String {
    let since = age(clock.written_ns - question.since_ns);
    format!(
        "! {}\n  Asked for {since}. {}",
        question.text, question.next
    )
}

/// The other networks that the clock leads, and what it asks about them.
fn networks(clock: &Written) -> Vec<String> {
    if clock.networks.is_empty() {
        return Vec::new();
    }
    let line = |network: &WrittenNetwork| format!("  {:<15} {}", network.address, network.text);
    let asked = clock.questions.iter().map(|asked| question(asked, clock));
    std::iter::once("It leads other networks too:".to_string())
        .chain(clock.networks.iter().map(line))
        .chain(asked)
        .collect()
}

/// Said of a clock that hangs.
pub(super) fn silent(clock: &Found) -> String {
    format!(
        "! The PTP clock with process number {} has not answered for {} s.\n  It hangs. Stop it \
         and start it again.",
        clock.written.pid,
        clock.age_ns / S
    )
}

/// Everything about one clock. `ready` is the answer to the question asked,
/// and `asked` what else was asked for and is not so.
pub(super) fn text(clock: &Found, ready: (Purpose, bool), asked: Option<&str>) -> String {
    let written = &clock.written;
    if clock.silent() {
        return silent(clock);
    }
    let mut lines = vec![headline(written)];
    lines.extend(facts(written));
    lines.push(answers(written, Some(ready)));
    lines.extend(asked.map(|asked| format!("! {asked}")));
    for (reason, stops) in written.reasons_for(ready.0) {
        lines.push(trouble(reason, stops));
    }
    lines.extend(networks(written));
    lines.join("\n")
}

/// [`text`] for whoever asks after the card's clock: that comes first.
pub(super) fn text_of_the_card(
    clock: &Found,
    ready: (Purpose, bool),
    asked: Option<&str>,
) -> String {
    let all = text(clock, ready, asked);
    if clock.silent() {
        return all;
    }
    let Some(first) = of_the_card(&clock.written) else {
        return all;
    };
    let rest = all.lines().filter(|line| *line != first);
    std::iter::once(first.as_str())
        .chain(rest)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Which clock it is, for when there are several.
pub(super) fn title(clock: &Written) -> String {
    format!(
        "{} (process {}) on {}:",
        clock.program, clock.pid, clock.interface
    )
}

/// A JSON value. `Null` is what is not known: never 0.
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Number(f64),
    Text(String),
    List(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl std::fmt::Display for Json {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let between = |f: &mut std::fmt::Formatter<'_>, n| match n {
            0 => Ok(()),
            _ => f.write_char(','),
        };
        match self {
            Json::Null => f.write_str("null"),
            Json::Bool(value) => write!(f, "{value}"),
            Json::Int(value) => write!(f, "{value}"),
            Json::Number(value) if value.is_finite() => write!(f, "{value}"),
            Json::Number(_) => f.write_str("null"),
            Json::Text(value) => f.write_str(&json_string(value)),
            Json::List(values) => {
                f.write_char('[')?;
                for (n, value) in values.iter().enumerate() {
                    between(f, n)?;
                    write!(f, "{value}")?;
                }
                f.write_char(']')
            }
            Json::Object(values) => {
                f.write_char('{')?;
                for (n, (name, value)) in values.iter().enumerate() {
                    between(f, n)?;
                    write!(f, "{}:{value}", json_string(name))?;
                }
                f.write_char('}')
            }
        }
    }
}

fn object<const N: usize>(values: [(&str, Json); N]) -> Json {
    Json::Object(values.map(|(name, value)| (name.to_string(), value)).into())
}

fn or_null<T>(value: Option<T>, to: impl FnOnce(T) -> Json) -> Json {
    value.map_or(Json::Null, to)
}

fn words(value: &str) -> Json {
    Json::Text(value.into())
}

fn field_json(field: &WrittenField) -> Json {
    match (&field.text, &field.list, field.number) {
        (Some(text), ..) => words(text),
        (_, Some(list), _) => Json::List(list.iter().map(|name| words(name)).collect()),
        (.., number) => or_null(number, Json::Number),
    }
}

fn clock_json(clock: &Found) -> Json {
    let written = &clock.written;
    let own = written.own_purpose();
    let seconds_ago = |at: i64| Json::Int((written.written_ns - at).max(0) / S);
    let reason = |reason: &WrittenReason| {
        let fields = reason.fields.iter();
        object([
            ("code", words(&reason.code)),
            ("level", words(reason.level(own))),
            ("level_audio", words(&reason.audio)),
            ("level_time_of_day", words(&reason.time_of_day)),
            ("since_s", seconds_ago(reason.since_ns)),
            (
                "fields",
                Json::Object(fields.map(|f| (f.name.clone(), field_json(f))).collect()),
            ),
            ("text", words(&reason.text)),
            ("do", words(&reason.next)),
        ])
    };
    let leader = |leader: &super::file::WrittenLeader| {
        object([
            ("grandmaster", words(&leader.grandmaster)),
            ("port", or_null(leader.port.as_deref(), words)),
            ("class", or_null(leader.class, |v| Json::Int(v.into()))),
            (
                "accuracy",
                or_null(leader.accuracy, |v| Json::Text(format!("0x{v:02x}"))),
            ),
            ("time_traceable", or_null(leader.time_traceable, Json::Bool)),
            (
                "timescale",
                or_null(leader.ptp_timescale, |ptp| {
                    words(if ptp { "ptp" } else { "arbitrary" })
                }),
            ),
            (
                "utc_offset",
                or_null(leader.utc_offset, |v| Json::Int(v.into())),
            ),
            (
                "utc_offset_valid",
                or_null(leader.utc_offset_valid, Json::Bool),
            ),
        ])
    };
    let system = |clock: &super::file::WrittenSystemClock| {
        object([
            ("set_here", Json::Bool(clock.steers)),
            ("state", words(&clock.state)),
            ("offset_ns", or_null(clock.offset_ns, Json::Int)),
            (
                "kernel_synchronised",
                or_null(clock.kernel_synchronised, Json::Bool),
            ),
            ("max_error_ns", or_null(clock.max_error_ns, Json::Int)),
            ("utc_offset", Json::Int(clock.utc_offset.into())),
            ("utc_offset_source", words(&clock.utc_offset_source)),
        ])
    };
    let card = |card: &super::file::WrittenCard| {
        object([
            ("clock", words(&card.device)),
            ("follows", Json::Bool(card.held)),
            ("offset_ns", or_null(card.offset_ns, Json::Int)),
            ("steps", Json::Int(card.steps as i64)),
            ("last_step_ns", or_null(card.last_step_ns, Json::Int)),
        ])
    };
    let change = |change: &super::file::WrittenChange| {
        object([
            ("n", Json::Int(change.number as i64)),
            (
                "ago_ms",
                Json::Int((written.written_ns - change.at_ns).max(0) / 1_000_000),
            ),
            ("event", words(&change.event)),
            ("code", words(&change.code)),
        ])
    };
    let texts = |all: &[String]| Json::List(all.iter().map(|one| words(one)).collect());
    let network = |network: &WrittenNetwork| {
        object([
            ("interface", words(&network.address)),
            ("state", words(&network.state)),
            ("state_since_s", or_null(network.since_ns, seconds_ago)),
            ("gets_time", Json::Bool(network.gets_time)),
            ("text", words(&network.text)),
        ])
    };
    let asked = |asked: &WrittenQuestion| {
        object([
            ("code", words(&asked.code)),
            ("since_s", seconds_ago(asked.since_ns)),
            ("jump_ns", or_null(asked.jump_ns, Json::Int)),
            ("doubt", or_null(asked.doubt.as_deref(), words)),
            ("networks", texts(&asked.networks)),
            ("without_time", texts(&asked.without_time)),
            ("text", words(&asked.text)),
            ("do", words(&asked.next)),
        ])
    };
    let answers = object([
        ("audio", words(&written.audio)),
        ("time_of_day", words(&written.time_of_day)),
        ("since_s", or_null(written.answer(own).1, seconds_ago)),
    ]);
    object([
        ("program", words(&written.program)),
        ("pid", Json::Int(written.pid.into())),
        ("version", words(&written.version)),
        ("age_ms", Json::Int(clock.age_ns / 1_000_000)),
        ("answers", Json::Bool(!clock.silent())),
        ("interface", words(&written.address)),
        ("domain", Json::Int(written.domain.into())),
        ("state", words(&written.state)),
        ("state_since_s", seconds_ago(written.state_since_ns)),
        ("for", words(&written.purpose)),
        ("ready", answers),
        (
            "reasons",
            Json::List(written.reasons.iter().map(reason).collect()),
        ),
        ("leader", or_null(written.leader.as_ref(), leader)),
        ("offset_ns", or_null(written.offset_ns, Json::Int)),
        ("scatter_ns", or_null(written.scatter_ns, Json::Int)),
        ("time_error_ns", or_null(written.time_error_ns, Json::Int)),
        ("path_delay_ns", or_null(written.path_delay_ns, Json::Int)),
        (
            "path_delay_age_s",
            or_null(written.path_delay_age_ns, |ns| Json::Int(ns / S)),
        ),
        ("delay_mechanism", words(&written.delay_mechanism)),
        ("stamps", words(&written.stamps)),
        (
            "leader_minus_computer_s",
            or_null(written.leader_minus_computer_ns, |ns| {
                Json::Number(ns as f64 / 1e9)
            }),
        ),
        ("compared", words(&written.compared)),
        ("ethernet_look", words(&written.ethernet_look)),
        (
            "system_clock",
            or_null(written.system_clock.as_ref(), system),
        ),
        ("card", or_null(written.card.as_ref(), card)),
        (
            "changes",
            Json::List(written.changes.iter().map(change).collect()),
        ),
        (
            "leads",
            Json::List(written.networks.iter().map(network).collect()),
        ),
        (
            "questions",
            Json::List(written.questions.iter().map(asked).collect()),
        ),
    ])
}

/// All clocks as one JSON object on one line. Names are only ever added;
/// `schema` rises if one goes.
pub(super) fn json(clocks: &[Found]) -> String {
    object([
        ("schema", Json::Int(1)),
        (
            "clocks",
            Json::List(clocks.iter().map(clock_json).collect()),
        ),
    ])
    .to_string()
}

/// One change as a JSON object on one line.
pub(super) fn change_json(clock: &Written, n: u64, event: &str, code: &str) -> String {
    object([
        ("pid", Json::Int(clock.pid.into())),
        ("interface", words(&clock.address)),
        ("domain", Json::Int(clock.domain.into())),
        ("n", Json::Int(n as i64)),
        ("event", words(event)),
        ("code", words(code)),
    ])
    .to_string()
}

/// Prometheus text. No name of a clock is in it, and what is not known is
/// left out. Two clocks in one domain are told apart by the interface.
pub(super) fn metrics(clocks: &[Found]) -> String {
    let mut out = String::new();
    let mut family = |name: &str, help: &str, of: &dyn Fn(&Found) -> Vec<(String, f64)>| {
        let samples: Vec<_> = clocks
            .iter()
            .flat_map(|clock| {
                let written = &clock.written;
                let which = format!(
                    "domain=\"{}\",interface=\"{}\"",
                    written.domain, written.address
                );
                of(clock)
                    .into_iter()
                    .map(move |(labels, value)| (format!("{which}{labels}"), value))
            })
            .collect();
        if samples.is_empty() {
            return;
        }
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
        for (labels, value) in samples {
            let _ = writeln!(out, "{name}{{{labels}}} {value}");
        }
    };
    let alive = |clock: &Found| !clock.silent();
    let plain = |value: Option<f64>| -> Vec<(String, f64)> {
        value.map(|v| (String::new(), v)).into_iter().collect()
    };
    let seconds = |ns: Option<i64>| ns.map(|ns| ns as f64 / 1e9);
    family(
        "anyway_ptp_up",
        "1 while the clock answers, 0 when it hangs.",
        &|c| plain(Some(f64::from(alive(c)))),
    );
    family(
        "anyway_ptp_state",
        "1 for the state the clock is in, 0 for the others.",
        &|c| {
            State::ALL
                .iter()
                .filter(|_| alive(c))
                .map(|s| {
                    let is = s.code() == c.written.state;
                    (format!(",state=\"{}\"", s.code()), f64::from(is))
                })
                .collect()
        },
    );
    family(
        "anyway_ptp_ready",
        "1 when ready for this, 0 when not. Left out where the question does not arise.",
        &|c| {
            [Purpose::Audio, Purpose::TimeOfDay]
                .into_iter()
                .filter(|p| c.written.answer(*p).0 != "not_set_here")
                .map(|p| {
                    let yes = alive(c) && is_yes(c.written.answer(p).0);
                    (format!(",for=\"{}\"", purpose_code(p)), f64::from(yes))
                })
                .collect()
        },
    );
    family(
        "anyway_ptp_reason",
        "1 for each reason that stands.",
        &|c| {
            let own = c.written.own_purpose();
            let mut codes: Vec<&str> = c
                .written
                .reasons_for(own)
                .into_iter()
                .filter(|_| alive(c))
                .map(|(reason, _)| reason.code.as_str())
                .collect();
            codes.dedup();
            codes
                .into_iter()
                .map(|code| (format!(",code=\"{code}\""), 1.0))
                .collect()
        },
    );
    family(
        "anyway_ptp_lead_gets_time",
        "1 while this clock gives time to another network it leads, 0 while not.",
        &|c| {
            let networks = c.written.networks.iter().filter(|_| alive(c));
            networks
                .map(|n| {
                    (
                        format!(",network=\"{}\"", n.address),
                        f64::from(n.gets_time),
                    )
                })
                .collect()
        },
    );
    family(
        "anyway_ptp_question_age_seconds",
        "For how long a question about the other networks has waited for a person.",
        &|c| {
            let questions = c.written.questions.iter().filter(|_| alive(c));
            questions
                .map(|q| {
                    let network = q.networks.first().map_or("", String::as_str);
                    let age = (c.written.written_ns - q.since_ns) as f64 / 1e9;
                    (format!(",code=\"{}\",network=\"{network}\"", q.code), age)
                })
                .collect()
        },
    );
    type Value = fn(&Written) -> Option<i64>;
    let values: [(&str, &str, Value); 7] = [
        (
            "anyway_ptp_offset_seconds",
            "The last time message less the time followed: agreement with the leader, not accuracy.",
            |w| w.offset_ns,
        ),
        (
            "anyway_ptp_scatter_seconds",
            "How unevenly the time messages arrive (RMS).",
            |w| w.scatter_ns,
        ),
        (
            "anyway_ptp_path_delay_seconds",
            "How long the way to the leader takes.",
            |w| w.path_delay_ns,
        ),
        (
            "anyway_ptp_path_delay_age_seconds",
            "How old the last measurement of the way is.",
            |w| w.path_delay_age_ns,
        ),
        (
            "anyway_ptp_path_delay_change_error_seconds",
            "The largest time error, if only one direction of a path delay that changed did.",
            |w| {
                let mut reasons = w.reasons.iter();
                let changed = reasons.find(|r| r.code == "path_delay_changed")?;
                let error = changed.fields.iter().find(|f| f.name == "error_us")?;
                error.number.map(|us| (us * 1e3).round() as i64)
            },
        ),
        (
            "anyway_ptp_leader_minus_computer_seconds",
            "The leader's time less this computer's, where it was compared.",
            |w| w.leader_minus_computer_ns,
        ),
        (
            "anyway_ptp_state_age_seconds",
            "For how long the clock has been in its state.",
            |w| Some(w.written_ns - w.state_since_ns),
        ),
    ];
    for (name, help, value) in values {
        family(name, help, &|c| {
            plain(seconds(value(&c.written).filter(|_| alive(c))))
        });
    }
    out
}
