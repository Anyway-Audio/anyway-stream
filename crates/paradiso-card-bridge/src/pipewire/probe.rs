// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The probe of a forced rate and the match that follows it
//! ([`MatchProbe`], resampler-design §5.3, §5.4), and whether a card
//! drives PipeWire's graph ([`NotDriving`], §5.5). Pure: fed readings and
//! times, so built and tested everywhere. Moved here from `paradiso-cli`
//! (its `rate_match` module, whose tests T11 and T12 still drive them),
//! for the Linux bridge host to share.

/// How long the graph has to move to a forced rate before the force is
/// taken as not taken (§5.4).
pub const MATCH_PROBE_NS: i64 = 2_000_000_000;

/// Consecutive cycle starts, while streaming, on which the card did not
/// drive PipeWire's graph before that is said (§5.5).
pub const NOT_DRIVING_RUN: u32 = 50;

/// How long a node made with the force has to start streaming before the
/// force is taken as not taken: a forced node
/// that has not run must not move the graph later, with no survey.
pub const START_DEADLINE_NS: i64 = 5_000_000_000;

/// What the probe of a forced rate saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeEvent {
    /// The graph runs at the stream's rate.
    Matched,
    /// The node did not stream within [`START_DEADLINE_NS`] of its
    /// creation: the force is taken as not taken.
    NotStarted,
    /// The graph did not move within [`MATCH_PROBE_NS`]: it runs at
    /// `graph` Hz.
    NotTaken {
        /// The graph's rate, in Hz.
        graph: u32,
    },
    /// After a match, the graph moved to `graph` Hz.
    Lost {
        /// The graph's rate, in Hz.
        graph: u32,
    },
    /// After a loss, the graph is back at the stream's rate.
    Regained,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeState {
    /// Forced; waiting for the graph, since its first reading.
    Probing {
        since: Option<i64>,
    },
    Matched,
    Lost,
    /// Not forced (the force was not taken, and the node made again
    /// without it): nothing more to see.
    Unforced,
}

/// The probe of a card made with `node.force-rate` (§5.4) and the match
/// that follows (§5.3), fed the graph's rate as the card reads it.
#[derive(Clone, Debug)]
pub struct MatchProbe {
    rate: u32,
    /// When the forced node was made, in local ns.
    made: i64,
    state: ProbeState,
}

impl MatchProbe {
    /// A probe for a card forced to `rate`, made at local time `made`.
    pub fn new(rate: u32, made: i64) -> MatchProbe {
        MatchProbe {
            rate,
            made,
            state: ProbeState::Probing { since: None },
        }
    }

    /// The graph's rate at local time `now` (0: not known yet): what
    /// changed, if anything. The probe's 2 s count from the first reading
    /// (the node streaming and cycling).
    pub fn see(&mut self, now: i64, graph: u32) -> Option<ProbeEvent> {
        if graph == 0 {
            // Not streamed yet: past the deadline, the force goes.
            let waiting = self.state == ProbeState::Probing { since: None };
            if waiting && now - self.made >= START_DEADLINE_NS {
                self.state = ProbeState::Unforced;
                return Some(ProbeEvent::NotStarted);
            }
            return None;
        }
        let at_rate = graph == self.rate;
        match self.state {
            ProbeState::Probing { since } => {
                let since = since.unwrap_or(now);
                if at_rate {
                    self.state = ProbeState::Matched;
                    Some(ProbeEvent::Matched)
                } else if now - since >= MATCH_PROBE_NS {
                    self.state = ProbeState::Unforced;
                    Some(ProbeEvent::NotTaken { graph })
                } else {
                    self.state = ProbeState::Probing { since: Some(since) };
                    None
                }
            }
            ProbeState::Matched if !at_rate => {
                self.state = ProbeState::Lost;
                Some(ProbeEvent::Lost { graph })
            }
            ProbeState::Lost if at_rate => {
                self.state = ProbeState::Matched;
                Some(ProbeEvent::Regained)
            }
            _ => None,
        }
    }

    /// The rate the card was forced to.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Whether the graph runs at the stream's rate by the force now.
    pub fn matched(&self) -> bool {
        self.state == ProbeState::Matched
    }

    /// Whether a match was had and is lost now.
    pub fn lost(&self) -> bool {
        self.state == ProbeState::Lost
    }
}

/// Counts cycle starts on which the card was streaming and did not drive
/// PipeWire's graph (§5.5).
#[derive(Clone, Copy, Debug, Default)]
pub struct NotDriving {
    run: u32,
}

impl NotDriving {
    /// A cycle start: `streaming`, and whether the card drives the graph
    /// (`pw_stream_is_driving`). True once, when the run reaches
    /// [`NOT_DRIVING_RUN`]; a cycle that drives restarts the run. A cycle
    /// while not streaming changes nothing.
    pub fn cycle(&mut self, streaming: bool, driving: bool) -> bool {
        if !streaming {
            return false;
        }
        if driving {
            self.run = 0;
            return false;
        }
        self.run = self.run.saturating_add(1);
        self.run == NOT_DRIVING_RUN
    }

    /// Whether the card is not driving now (the run reached its length).
    pub fn now(&self) -> bool {
        self.run >= NOT_DRIVING_RUN
    }
}
