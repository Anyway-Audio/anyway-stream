// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The networks that a clock leads beside its own (`--lead-on`), and what it
//! asks, for somebody who comes later: the words of the screen of `anyway
//! ptp`, with since when a question stands and how it is answered.

use std::net::Ipv4Addr;

use anyway_stream::leading_port::{JumpDoubt, LeadState, Question};
use anyway_stream::ptp_service::{LeadQuestion, LeadsStatus};

use super::file::{Written, WrittenNetwork, WrittenQuestion};
use crate::join;

/// What only the program knows of the networks it leads.
#[derive(Debug, Clone, Default)]
pub(crate) struct Leading {
    /// Somebody may answer: its standard input is open.
    pub(crate) heard: bool,
    /// Addresses that no interface has yet, with what is said of them.
    pub(crate) missing: Vec<(Ipv4Addr, String)>,
}

/// Since when each question stands: one of the same kind, of a network that
/// asked before, is the same.
#[derive(Default)]
pub(super) struct Since(Vec<(LeadQuestion, i64)>);

impl Since {
    fn take(&mut self, asked: &[LeadQuestion], now_ns: i64) -> Vec<i64> {
        let since = |question: &LeadQuestion| {
            let kind = std::mem::discriminant(&question.question);
            let same = |(before, _): &&(LeadQuestion, i64)| {
                kind == std::mem::discriminant(&before.question)
                    && before
                        .ports
                        .iter()
                        .any(|port| question.ports.contains(port))
            };
            self.0.iter().find(same).map_or(now_ns, |(_, at)| *at)
        };
        let all: Vec<i64> = asked.iter().map(since).collect();
        self.0 = asked.iter().cloned().zip(all.iter().copied()).collect();
        all
    }
}

fn state_code(state: LeadState) -> &'static str {
    match state {
        LeadState::Off => "off",
        LeadState::Looking => "looking",
        LeadState::Waiting => "waiting",
        LeadState::Giving => "giving",
        LeadState::Holding => "holding",
        LeadState::Quiet => "quiet",
        LeadState::Asking => "asking",
    }
}

/// Whether a network has time from its port: one that stands still, since
/// `stands_still_ns`, sends nothing, whatever its state was.
fn gets_time(state: LeadState, stands_still_ns: Option<i64>) -> bool {
    matches!(state, LeadState::Giving | LeadState::Holding) && stands_still_ns.is_none()
}

fn question_code(question: &Question) -> &'static str {
    match question {
        Question::HomeWouldLose(_) => "home_would_lose",
        Question::Jump(_) => "jump",
        Question::OtherNotKnown => "other_not_known",
        Question::HomeNotKnown => "home_not_known",
        Question::PassesTimeOn(_) => "passes_time_on",
        Question::NameTaken => "name_taken",
        // One that a newer library added.
        _ => "other",
    }
}

/// How `question` is answered now. A program with a closed input takes no
/// answer: what a restart does then is in the library's tests
/// (`a_restart_counts_as_a_yes`).
fn how(question: &Question, network: Option<&str>, heard: bool) -> String {
    let pid = std::process::id();
    if heard {
        let types = match network {
            Some(address) => format!("yes {address} or no {address}"),
            None => "yes or no".into(),
        };
        return format!("To answer, type {types} where `anyway ptp` was started (process {pid}).");
    }
    let closed = "Nobody can answer the program that runs: its standard input is closed.";
    let restart = format!("Stop it (process {pid}) and start it again: that counts as yes.");
    match question {
        Question::Jump(jump) if jump.doubt.is_some() => format!(
            "{closed} {restart} With --lead-unattended it goes on by itself from then on. To \
             answer no, leave it as it is."
        ),
        Question::Jump(_) | Question::HomeNotKnown | Question::OtherNotKnown => {
            format!("{closed} {restart} To answer no, leave it as it is.")
        }
        Question::HomeWouldLose(_) => format!(
            "{closed} A restart asks again. Make the first network's clock the preferred one, or \
             start `anyway ptp` in a terminal and answer there."
        ),
        _ => format!(
            "{closed} A restart asks again: start `anyway ptp` in a terminal and answer there."
        ),
    }
}

/// Puts the networks led and the questions that stand into `written`.
pub(super) fn write(
    written: &mut Written,
    leads: &LeadsStatus,
    leading: &Leading,
    since: &mut Since,
) {
    let one = leads.ports.len() + leading.missing.len() == 1;
    let named = |address: &Ipv4Addr| address.to_string();
    let ports = leads.ports.iter().map(|line| {
        let status = &line.status;
        WrittenNetwork {
            interface: line.foot.name.clone(),
            address: named(&line.foot.address),
            state: state_code(status.state).into(),
            since_ns: Some(status.since_ns),
            gets_time: gets_time(status.state, status.stands_still_ns),
            text: join::line_words(leads, status),
        }
    });
    let missing = leading.missing.iter().map(|(address, why)| WrittenNetwork {
        address: named(address),
        state: "missing".into(),
        text: why.clone(),
        ..WrittenNetwork::default()
    });
    written.networks = ports.chain(missing).collect();
    let stands = since.take(&leads.asked, written.written_ns);
    let several = leads.asked.len() > 1;
    let questions = leads.asked.iter().zip(stands).map(|(asked, since_ns)| {
        let networks: Vec<String> = join::addresses(leads, &asked.ports)
            .iter()
            .map(named)
            .collect();
        let jump = match asked.question {
            Question::Jump(jump) => Some(jump),
            _ => None,
        };
        let first = networks.first().map(String::as_str).filter(|_| several);
        WrittenQuestion {
            code: question_code(&asked.question).into(),
            since_ns,
            jump_ns: jump.and_then(|jump| jump.ns),
            doubt: jump.and_then(|jump| jump.doubt).map(|doubt| {
                match doubt {
                    JumpDoubt::Worse => "worse",
                    JumpDoubt::Again => "again",
                    _ => "other",
                }
                .into()
            }),
            without_time: join::without(leads, asked).iter().map(named).collect(),
            text: join::asked_words(leads, asked, one),
            next: how(&asked.question, first, leading.heard),
            networks,
        }
    });
    written.questions = questions.collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_stands_since_it_was_first_asked() {
        let home = |ports| LeadQuestion::new(Question::HomeNotKnown, ports);
        let other = |ports| LeadQuestion::new(Question::OtherNotKnown, ports);
        let mut since = Since::default();
        assert_eq!(since.take(&[home(vec![2])], 10), [10]);
        // Another network asks it too; another thing is asked.
        assert_eq!(
            since.take(&[home(vec![2, 3]), other(vec![4])], 20),
            [10, 20]
        );
        assert_eq!(since.take(&[home(vec![3]), other(vec![4])], 30), [10, 20]);
        assert_eq!(since.take(&[other(vec![3])], 40), [40]);
        assert_eq!(since.take(&[], 50), [0i64; 0]);
        assert_eq!(since.take(&[other(vec![3])], 60), [60]);
    }

    #[test]
    fn a_port_that_stands_still_gives_no_time() {
        for state in [LeadState::Giving, LeadState::Holding] {
            assert!(gets_time(state, None));
            assert!(!gets_time(state, Some(10)));
        }
        for state in [LeadState::Waiting, LeadState::Asking, LeadState::Quiet] {
            assert!(!gets_time(state, None));
        }
    }

    /// No way is named that does not lead on.
    #[test]
    fn how_to_answer_depends_on_who_can_hear_it() {
        let open = how(&Question::HomeNotKnown, None, true);
        assert!(open.contains("type yes or no where"), "{open}");
        let several = how(&Question::HomeNotKnown, Some("192.0.2.5"), true);
        assert!(
            several.contains("yes 192.0.2.5 or no 192.0.2.5"),
            "{several}"
        );
        let closed = how(&Question::HomeNotKnown, None, false);
        assert!(closed.contains("that counts as yes"), "{closed}");
        assert!(!closed.contains("--lead-unattended"), "{closed}");
        let again = how(&Question::NameTaken, None, false);
        assert!(again.contains("A restart asks again"), "{again}");
    }
}
