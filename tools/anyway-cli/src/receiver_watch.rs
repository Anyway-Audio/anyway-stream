// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `send` to a unicast address: whether its receiver is still there
//! (AES67-2023 clause 6.3), what is done when it is not, and what is said.

use std::sync::atomic::{AtomicBool, Ordering};

use anyway_stream::keepalive::{KeepAlive, KeepAliveReader, KeepAliveState, KeepAliveStatus};
use anyway_stream::net::local_now_ns;
use anyway_stream::send_session::SendSession;
use clap::ValueEnum;

/// What `--keep-alive` takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum KeepAliveArg {
    /// Stop when a receiver that was heard is gone, ask for it every 2 s,
    /// and go on when it is heard
    #[default]
    Stop,
    /// Say what is known of the receiver, and never stop
    Watch,
    /// Ask the receiver nothing, and never stop
    Off,
}

/// Whether a receiver never heard is sent to all the same
/// (`aes67.unicast-keepalive`), set from `--conformance` once.
static UNHEARD_GOES_ON: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_unheard_goes_on(on: bool) {
    UNHEARD_GOES_ON.store(on, Ordering::Relaxed);
}

/// What the library is asked for.
pub(crate) fn policy(arg: KeepAliveArg) -> KeepAlive {
    match arg {
        KeepAliveArg::Off => KeepAlive::Off,
        KeepAliveArg::Watch => KeepAlive::Watch,
        KeepAliveArg::Stop if UNHEARD_GOES_ON.load(Ordering::Relaxed) => KeepAlive::Stop,
        KeepAliveArg::Stop => KeepAlive::Strict,
    }
}

/// The receiver of each leg, and what was last said of it.
pub(crate) struct Receivers {
    legs: Vec<(KeepAliveReader, KeepAliveStatus)>,
}

impl Receivers {
    pub(crate) fn of(session: &SendSession) -> Receivers {
        let legs = (0..session.leg_count())
            .filter_map(|leg| session.keep_alive(leg))
            .map(|reader| {
                let status = reader.status();
                (reader, status)
            })
            .collect();
        Receivers { legs }
    }

    /// Says each change of state once.
    pub(crate) fn changes(&mut self, mut say: impl FnMut(String)) {
        for (reader, was) in &mut self.legs {
            let now = reader.status();
            if now.can_ping != was.can_ping && !now.can_ping {
                say(
                    "This system lets no ordinary program ping (net.ipv4.ping_group_range): \
                     only a receiver that sends reports will be heard."
                        .to_string(),
                );
            }
            if now.state != was.state {
                say(change(reader, was.state, now, local_now_ns()));
            }
            *was = now;
        }
    }

    /// What the status line adds: nothing while every receiver is heard.
    pub(crate) fn line(&self) -> String {
        self.legs
            .iter()
            .filter_map(|(reader, status)| {
                let left = status.next_look_ns.map(|at| at - local_now_ns());
                let words = match (status.state, left) {
                    (KeepAliveState::Unheard, _) => "nothing heard from the receiver".to_string(),
                    (KeepAliveState::Stopped(_), Some(left)) if left > 0 => {
                        format!("stopped, looks again in {} s", left / 1_000_000_000 + 1)
                    }
                    (KeepAliveState::Stopped(_), _) => {
                        "stopped, looking for the receiver".to_string()
                    }
                    _ => return None,
                };
                Some(format!(" | {} {words}", reader.receiver()))
            })
            .collect()
    }
}

fn change(reader: &KeepAliveReader, was: KeepAliveState, now: KeepAliveStatus, at: i64) -> String {
    let words = now.describe(reader.receiver());
    if !now.state.is_stopped() {
        return match was {
            KeepAliveState::Stopped(_) => format!("Sending again: {words}."),
            _ => format!("{}.", capital(&words)),
        };
    }
    let heard = match now.last_sign_ns {
        Some(sign) => format!(" (last {:.0} s ago)", (at - sign).max(0) as f64 / 1e9),
        None => String::new(),
    };
    // The way out stands beside what is promised.
    format!(
        "{}{heard}; --keep-alive watch would send all the same.",
        capital(&words)
    )
}

/// The text with a capital at its front.
fn capital(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_is_what_stop_asks_for_once_the_row_is_off() {
        assert_eq!(policy(KeepAliveArg::Stop), KeepAlive::Stop);
        assert_eq!(policy(KeepAliveArg::Watch), KeepAlive::Watch);
        assert_eq!(policy(KeepAliveArg::Off), KeepAlive::Off);
    }

    #[test]
    fn a_sentence_begins_with_a_capital() {
        assert_eq!(capital("stopped: x"), "Stopped: x");
        assert_eq!(capital(""), "");
    }
}
