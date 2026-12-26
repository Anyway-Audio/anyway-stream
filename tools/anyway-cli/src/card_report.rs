// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What `anyway card` says, and the decisions behind its words: whether
//! a stream may be heard on the card, what to do when the card changed
//! under the command, and the status line printed each second. Pure: no
//! card, no network, so it is built and tested on every system.
use std::fmt;
use std::net::Ipv4Addr;

use anyway_card_bridge::{
    BridgeConfig, BridgeState, CardClock, ClockPolicy, ClockState, FeedId, FeedState, MatchRefusal,
    SendId, SettleWhy, Silence, Stopped, Told,
};
use anyway_stream::ptp_service::PtpOptions;

use crate::mapping::Range;
use anyway_stream::output_guard::{guard_words, GuardCounts};
use anyway_stream::proto::sdp::{Sdp, StreamInfo};
use anyway_stream::proto::text::shown;
use anyway_stream::receive_session::StreamDescription;

/// What is printed for a thing the main thread tells, if anything: a
/// silence for a refused match is not (the [`Told::MatchRefused`] told
/// just after it says it, once).
pub fn told_line(told: &Told) -> Option<String> {
    match told {
        Told::Silent {
            silence: Silence::Rate {
                refused: Some(_), ..
            },
            ..
        } => None,
        told => Some(told_words(told)),
    }
}

/// What is printed for each thing the main thread tells, as it tells it.
pub fn told_words(told: &Told) -> String {
    match told {
        Told::Silent {
            name,
            found: Some(stream),
            range,
            silence,
            ..
        } => format!(
            "\"{}\" (found {stream}) is silent on inputs {}: {}.",
            shown(name),
            Range::from(*range),
            silence_words(silence)
        ),
        Told::Silent {
            name,
            found: None,
            range,
            silence,
            ..
        } => format!(
            "\"{}\" is silent on inputs {}: {}.",
            shown(name),
            Range::from(*range),
            silence_words(silence)
        ),
        Told::LateLockTooNoisy {
            jitter_ns, kept, ..
        } => late_lock_too_noisy(*jitter_ns, *kept),
        Told::TookPtp {
            grandmaster,
            has_sends,
            ..
        } => format!(
            "The clock is now PTP (grandmaster {grandmaster}); the card settles on it and the \
             streams are joined again{}.",
            if *has_sends {
                "; the sends are withdrawn and announced again with the PTP clock"
            } else {
                ""
            }
        ),
        Told::PtpLost { grandmaster, .. } => format!(
            "The PTP clock is gone (grandmaster {grandmaster}): the card runs on from its last \
             time, on this Mac's own clock."
        ),
        Told::PtpAgain { grandmaster, .. } => {
            format!("The card follows PTP again (grandmaster {grandmaster}).")
        }
        Told::SendsNotBack => "The old sends did not come back from the card's thread within 2 s; \
             the new ones are opened anyway (the card's thread lets go of the old ones \
             before it starts the new)."
            .to_string(),
        Told::SendsReopened => {
            "The sends are announced again, with the PTP clock in their descriptions.".to_string()
        }
        Told::SendsOnNoisyLock { jitter_ns, .. } => noisy_sends_words(*jitter_ns),
        Told::ReopenFailed { error, wait_ns, .. } => format!(
            "The sends could not be opened again under PTP: {error}. Trying again in \
             {} s; the receives carry on.",
            wait_ns / 1_000_000_000
        ),
        Told::Receiving {
            stream,
            range,
            as_clock,
            ..
        } => format!(
            "Receiving {stream} onto inputs {}{}{}",
            Range::from(*range),
            crate::encoding_label(stream),
            if *as_clock {
                "; the card will follow its own clock once it settles"
            } else {
                ""
            }
        ),
        Told::PacketsAgain { name, .. } => {
            format!("\"{}\": packets are arriving again.", shown(name))
        }
        Told::FollowsStream { name, .. } => {
            format!("The card follows the clock of \"{}\".", shown(name))
        }
        Told::CardTrouble(words) => format!("The card reports trouble: {words}."),
        Told::Matched {
            name,
            rate,
            was,
            remade,
            ..
        } => format!(
            "The card moved from {was} Hz to {rate} Hz to match \"{}\".{}",
            shown(name),
            if *remade {
                " Programs using the card were disconnected."
            } else {
                ""
            }
        ),
        Told::GraphStayed {
            rate,
            was: Some(was),
            by: Some(by),
            graph,
            ..
        } => format!(
            "The card moved from {was} Hz to {rate} Hz to match \"{}\", but PipeWire's graph \
             stayed at {graph} Hz: PipeWire converts between them. The card was made again \
             without the force (a short gap).",
            shown(by)
        ),
        Told::GraphStayed { rate, graph, .. } => format!(
            "PipeWire's graph stayed at {graph} Hz, not the card's {rate} Hz: PipeWire converts \
             between them. The card was made again without the force (a short gap)."
        ),
        Told::NotStarted { rate, .. } => format!(
            "PipeWire did not start the card within {} s, so the force was not taken; the card \
             was made again without the force, at {rate} Hz (a short gap).",
            anyway_card_bridge::pipewire::START_DEADLINE_NS / 1_000_000_000
        ),
        Told::SharedGraphOverridden { programs, rate, .. } => format!(
            "--force-shared-rate: PipeWire's graph was moved to {rate} Hz although other \
             programs were using it ({}).",
            programs.join(", ")
        ),
        Told::MatchLost { graph, .. } => format!(
            "match lost: PipeWire's graph moved to {graph} Hz (another program forced it); \
             PipeWire converts."
        ),
        Told::MatchRegained { rate, .. } => {
            format!("match regained: PipeWire's graph is back at {rate} Hz.")
        }
        Told::NotDriving => crate::rate_match::NOT_DRIVING_WORDS.to_owned(),
        Told::MatchRefused {
            name,
            rate,
            card,
            why,
            ..
        } => format!(
            "\"{}\": silent: the stream runs at {rate} Hz; the card at {card} Hz, and could \
             not be matched: {}.",
            shown(name),
            refusal_words(why, *rate)
        ),
        other => format!("The bridge told: {other:?}."),
    }
}

/// What to say when the sends are timed by a PTP lock noisier than
/// receives accept (`jitter_ns`, as `Bridge::noisy_ptp_jitter_ns` gives
/// it).
pub fn noisy_sends_note(jitter_ns: f64) -> String {
    noisy_sends_words(jitter_ns)
}

fn noisy_sends_words(jitter_ns: f64) -> String {
    format!(
        "The PTP lock is noisy (jitter {:.1} ms, over the 1 ms receivers accept): the sends \
         are timed by it all the same, and receivers may time them by their packets instead.",
        jitter_ns / 1e6
    )
}

/// What is printed, once, for `LateLock::TooNoisy`.
pub fn late_lock_too_noisy(jitter_ns: f64, kept: CardClock) -> String {
    format!(
        "A PTP master was heard, but its lock is too unsteady to follow (PTP jitter {:.1} ms; \
         a wired network gives well under 1 ms): the card stays on {}.",
        jitter_ns / 1e6,
        clock_words(kept)
    )
}

/// Why a receive's channels are silent, in words for the terminal.
pub fn silence_words(silence: &Silence) -> String {
    match silence {
        Silence::NotFound => "not on the network yet".to_string(),
        Silence::Channels { stream, range, .. } => format!(
            "the stream has {stream} channel{}, its range {range}; it is not squeezed in or cut",
            if *stream == 1 { "" } else { "s" }
        ),
        Silence::Rate {
            rate,
            card,
            refused: None,
            ..
        } => format!("the stream runs at {rate} Hz; the card at {card} Hz"),
        Silence::Rate {
            rate,
            card,
            refused: Some(why),
            ..
        } => format!(
            "the stream runs at {rate} Hz; the card at {card} Hz, and could not be matched: {}",
            refusal_words(why, *rate)
        ),
        Silence::OtherDomain { stream, ours, .. } => format!(
            "the stream names PTP domain {stream}; the card follows domain {ours}"
        ),
        Silence::OffClock { why, .. } => format!(
            "it would be timed by its own packets ({}) while the card follows PTP; that needs resampling",
            crate::why_words(why)
        ),
        Silence::MacClock => "the card runs on this Mac's clock (--free-run), which no received stream is timed by".to_string(),
        Silence::SecondStreamClock => "another stream's own clock times the card; a second one would need resampling".to_string(),
        Silence::ClockSettling => "its clock is settling; the card will follow it".to_string(),
        Silence::Stopped => "its packets stopped; it is joined again when it returns".to_string(),
        Silence::Failed(error) => format!("could not join it: {error}; tried again until it joins"),
        Silence::AwaitingDescription => "its packets are not as described (another media clock offset or format); heard again once a new description arrives".to_string(),
        other => format!("{other:?}"),
    }
}

/// Why a stream at `rate` Hz could not be matched by the card, in words
/// for the terminal.
pub fn refusal_words(why: &MatchRefusal, rate: u32) -> String {
    let quoted = |names: &[String]| {
        names
            .iter()
            .map(|name| format!("\"{}\"", shown(name)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match why {
        MatchRefusal::NotOffered => format!("the card does not offer {rate} Hz"),
        MatchRefusal::Fixed { by: Some(by), .. } => format!(
            "the card's rate was already chosen, to match \"{}\"",
            shown(by)
        ),
        MatchRefusal::Fixed { by: None, .. } => "the card's rate was already chosen".into(),
        MatchRefusal::Sends { names, .. } => format!(
            "the card is sending ({}), and match does not move a card that is sending",
            quoted(names)
        ),
        MatchRefusal::SharedGraph { running, .. } => format!(
            "other programs are using PipeWire ({}); --force-shared-rate moves it anyway",
            running
                .iter()
                .map(|name| shown(name).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        MatchRefusal::ForcedByUser { rate, .. } => format!("PipeWire's settings force {rate} Hz"),
        MatchRefusal::NotTaken { .. } => format!("PipeWire did not move to {rate} Hz within 2 s"),
        MatchRefusal::Failed { words, .. } => format!("the card could not be moved ({words})"),
        other => format!("{other:?}"),
    }
}

/// Why the command stopped while running, in words for the terminal.
pub fn stopped_words(stopped: &Stopped) -> String {
    match stopped {
        Stopped::Busy { pid: Some(pid), .. } => {
            format!("Another program (process {pid}) took the Anyway Card; stopped.")
        }
        Stopped::Busy { pid: None, .. } => "Another program took the Anyway Card; stopped.".into(),
        Stopped::Resized { now, needs, .. } => format!(
            "The Anyway Card was resized under this command to {} in, {} out; \
             the mapping needs at least {} in, {} out. Stopped.",
            now.0, now.1, needs.0, needs.1
        ),
        Stopped::Failed => "A thread of the card's bridge failed; the card is released.".into(),
        Stopped::TooWide { now, most, .. } => format!(
            "The Anyway Card came back with {} in, {} out, more than the {most} a side \
             this command handles. Stopped.",
            now.0, now.1
        ),
        other => format!("The card's bridge stopped: {other:?}."),
    }
}

/// What the card's clock follows, in words.
fn clock_words(clock: CardClock) -> &'static str {
    match clock {
        CardClock::Waiting => "no clock yet",
        CardClock::Ptp => "PTP",
        CardClock::Mac => "this Mac's clock",
        CardClock::Stream => "a stream's own clock",
        _ => "another clock",
    }
}

/// The clock, as the status line gives it.
#[derive(Clone, Debug, PartialEq)]
pub enum ClockLine {
    /// No clock yet: waiting for a receive's own clock.
    Waiting,
    /// The card is settling on this clock: no audio yet.
    Settling(CardClock),
    /// Settling for longer than it should take, and why.
    SettlingLong {
        clock: CardClock,
        seconds: u64,
        why: SettleWhy,
    },
    /// Locked on PTP: the text `ptp_line` gives.
    Ptp(String),
    /// Locked on this stream's own clock.
    StreamTimed(String),
    /// Locked on this Mac's own clock.
    FreeRunning,
    /// The stream whose clock timed the card stopped: its last model is
    /// held until another stream's clock settles.
    Held,
    /// A state of a newer bridge than this command knows: its Debug form.
    Unknown(String),
}

impl fmt::Display for ClockLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClockLine::Waiting => f.write_str("no clock yet (waiting for a stream)"),
            ClockLine::Settling(clock) => write!(f, "settling on {}", clock_words(*clock)),
            ClockLine::SettlingLong {
                clock,
                seconds,
                why,
            } => {
                write!(f, "settling on {} for {seconds} s: ", clock_words(*clock))?;
                match why {
                    SettleWhy::NoProgram => f.write_str(
                        "waiting for a program to use the card (this card's clock only moves \
                         while a program plays or records through it; a newer plug-in keeps \
                         the clock moving)",
                    ),
                    SettleWhy::Unsteady {
                        jitter_ns: Some(jitter),
                        ..
                    } if why.too_noisy() => write!(
                        f,
                        "the clock is too unsteady to follow (PTP jitter {:.1} ms; a wired \
                         network gives well under 1 ms)",
                        jitter / 1e6
                    ),
                    // 0.0 is the service's "not measured yet".
                    SettleWhy::Unsteady {
                        jitter_ns: Some(jitter),
                        ..
                    } if *jitter == 0.0 => f.write_str(
                        "the card has not settled on it yet (no PTP jitter reading yet)",
                    ),
                    SettleWhy::Unsteady {
                        jitter_ns: Some(jitter),
                        ..
                    } => write!(
                        f,
                        "the card has not settled on it yet, though PTP jitter is low \
                         ({:.2} ms)",
                        jitter / 1e6
                    ),
                    SettleWhy::Unsteady {
                        jitter_ns: None, ..
                    } => f.write_str("the clock is too unsteady to follow"),
                    _ => f.write_str("the card has not settled on it yet"),
                }
            }
            ClockLine::Ptp(text) => f.write_str(text),
            ClockLine::StreamTimed(name) => write!(f, "stream-timed by \"{}\"", shown(name)),
            ClockLine::FreeRunning => f.write_str("free-running"),
            ClockLine::Held => f.write_str("holding the last clock (it is gone)"),
            ClockLine::Unknown(text) => write!(f, "an unknown state ({text})"),
        }
    }
}

/// The card's part of the status line.
#[derive(Clone, Debug, PartialEq)]
pub struct CardLine {
    pub clock: ClockLine,
    pub resyncs: u64,
    /// Card input frames the card found missing, since it started.
    pub input_missing: u64,
    /// The least the command's input stayed ahead of the card in the last
    /// second, in frames; none when it wrote nothing.
    pub lead_frames: Option<i64>,
    /// Feeds left silent because a read buffer could not hold one frame.
    pub feeds_too_wide: u64,
    /// What the guard on the card's inputs changed since it started.
    pub guarded: GuardCounts,
    /// The card changed and is not reachable yet.
    pub waiting_for_card: bool,
    /// Something runs the card's cycles (false only for a card that knows
    /// nothing does: never the Mac's).
    pub driven: bool,
    /// The card's cycles that had not finished when the next began, since
    /// it started (0 on the Mac's card).
    pub unfinished: u64,
}

/// One stream's part.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamLine {
    pub name: String,
    pub range: Range,
    pub state: StreamState,
}

#[derive(Clone, Debug, PartialEq)]
pub enum StreamState {
    Receiving {
        /// Packets in the last second.
        packets: u64,
        lost: u64,
        late: u64,
        /// The loudest sample put on its channels in the last second.
        peak: f32,
        /// Its network interface is away: kept, and joined again when
        /// the interface is back.
        interface_away: bool,
    },
    Sending {
        /// Packets in the last second.
        packets: u64,
        peak: f32,
        /// Packets sent without (all of) the card's audio, in all: while
        /// the card settles, or before its output was read.
        silent: u64,
        /// Its network interface is away: it goes on trying, and is back
        /// at the first packet that leaves.
        interface_away: bool,
        /// Packets not sent because the interface was away, in all.
        away_packets: u64,
    },
    Silent(Silence),
    /// A state of a newer bridge than this command knows: its Debug form.
    Unknown(String),
}

/// What a stream's part starts with while its interface is away.
fn away_words(away: bool) -> &'static str {
    if away {
        "interface away  "
    } else {
        ""
    }
}

fn level(peak: f32) -> String {
    if peak > 0.0 {
        format!("{:.1} dBFS", 20.0 * peak.log10())
    } else {
        "silent".to_string()
    }
}

/// The line printed each second.
pub fn status_line(card: &CardLine, streams: &[StreamLine]) -> String {
    let mut line = format!("{} | resyncs {}", card.clock, card.resyncs);
    if card.waiting_for_card {
        line.push_str(" | card: waiting for the card to come back");
    } else {
        let lead = match card.lead_frames {
            Some(frames) => format!("{frames} frames"),
            None => "n/a".to_string(),
        };
        line.push_str(&format!(
            " | card: input frames missing {}, lead {lead}",
            card.input_missing
        ));
    }
    if card.feeds_too_wide > 0 {
        line.push_str(&format!(
            ", {} feed reads too wide to make",
            card.feeds_too_wide
        ));
    }
    if let Some(words) = guard_words(card.guarded) {
        line.push_str(&format!(", {words}"));
    }
    // Only for a card that says so (never the Mac's): its line is as it was.
    if !card.driven {
        line.push_str(", not driven (nothing runs its cycles)");
    }
    if card.unfinished > 0 {
        line.push_str(&format!(
            ", {} cycle{} unfinished",
            card.unfinished,
            if card.unfinished == 1 { "" } else { "s" }
        ));
    }
    for stream in streams {
        let (side, what) = match &stream.state {
            StreamState::Receiving {
                packets,
                lost,
                late,
                peak,
                interface_away,
            } => (
                "in",
                format!(
                    "{}{packets} pkt/s  lost {lost} late {late} in all  peak {}",
                    away_words(*interface_away && *packets == 0),
                    level(*peak)
                ),
            ),
            StreamState::Sending {
                packets,
                peak,
                silent,
                interface_away,
                away_packets,
            } => {
                let silent = match silent {
                    0 => String::new(),
                    n => format!("  {n} sent without the card's audio"),
                };
                // Said only while nothing leaves: a send back at the
                // first packet that leaves is not away.
                let away = *interface_away && *packets == 0;
                let not_sent = match (away, away_packets) {
                    (false, _) | (true, 0) => String::new(),
                    (true, n) => format!("  {n} not sent"),
                };
                (
                    "out",
                    format!(
                        "{}{packets} pkt/s{not_sent}  peak {}{silent}",
                        away_words(away),
                        level(*peak)
                    ),
                )
            }
            StreamState::Silent(why) => ("in", format!("silent: {}", silence_words(why))),
            StreamState::Unknown(text) => ("in", format!("an unknown state ({text})")),
        };
        line.push_str(&format!(
            " | \"{}\" {side} {}: {what}",
            shown(&stream.name),
            stream.range
        ));
    }
    line
}

/// How the card is clocked for the command's flags, as the bridge takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clocking {
    pub policy: ClockPolicy,
    pub lock_wait_secs: u64,
    pub stream_timed_receives: bool,
}

/// How long the command waits for a PTP lock as it starts.
pub const LOCK_WAIT_SECS: u64 = 15;

/// Sets the card's PTP from the flags: the domain, the clock identity
/// (`--clock-id`), the PTP version sent (`--ptp-minor-version`), and whether its clock serves by quality: unless
/// `no_serve` (`--no-serve`). With `--grandmaster` the policy's priority
/// ([`clocking`]) has it serve at `--priority1` instead.
pub fn set_card_ptp(config: &mut BridgeConfig, options: &PtpOptions, no_serve: bool) {
    config.domain = options.domain;
    config.ptp_minor_version = options.ptp_minor_version;
    config.clock_id = options.identity.map(|identity| identity.0);
    config.serve_by_quality = !no_serve;
}

/// The clocking for `--free-run`, `--stream-clock`, whether the mapping
/// has sends, and the grandmaster priority (`--grandmaster`, then
/// `--priority1`). With --stream-clock PTP is started only for sends
/// (with --free-run, not at all: the sends are on this Mac's clock), and
/// the receives are timed by their own packets; with --free-run PTP is
/// not waited for, and takes the clock if it locks later. Without sends,
/// no lock leaves the card on the first stream's own clock.
pub fn clocking(
    free_run: bool,
    stream_clock: bool,
    has_sends: bool,
    grandmaster_priority1: Option<u8>,
) -> Clocking {
    let ptp = ClockPolicy::ptp(grandmaster_priority1);
    let (policy, lock_wait_secs) = match (stream_clock, free_run, has_sends) {
        (true, _, false) => (ClockPolicy::StreamClock, 0),
        (true, true, true) => (ClockPolicy::Mac, 0),
        (true, false, true) | (false, false, true) => (ptp, LOCK_WAIT_SECS),
        (false, true, true) => (ClockPolicy::ptp_or_mac(grandmaster_priority1), 0),
        (false, free_run, false) => (
            ClockPolicy::ptp_or_stream(grandmaster_priority1),
            if free_run { 0 } else { LOCK_WAIT_SECS },
        ),
    };
    Clocking {
        policy,
        lock_wait_secs,
        stream_timed_receives: stream_clock && has_sends,
    }
}

/// Packets sent in the last second, from a count now and a second ago. A
/// send reopened under PTP counts from 0 again (the real-time thread sets
/// its count to 0 as it takes the new send), and so does a receive started
/// again: its count then is all it sent or received since.
pub fn packets_since(count: u64, before: u64) -> u64 {
    if count >= before {
        count - before
    } else {
        count
    }
}

/// One of the command's streams on the status line: the bridge's id for it,
/// its name and channels in the mapping, and its packet count a line ago.
#[derive(Clone, Debug, PartialEq)]
pub struct Named<I> {
    pub id: I,
    pub name: String,
    pub range: Range,
    pub last: u64,
}

impl<I> Named<I> {
    pub fn new(id: I, name: String, range: Range) -> Named<I> {
        Named {
            id,
            name,
            range,
            last: 0,
        }
    }
}

/// The command's receives and sends, in the mapping's order, for the
/// status line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Streams {
    pub feeds: Vec<Named<FeedId>>,
    pub sends: Vec<Named<SendId>>,
}

impl Streams {
    /// The clock, as the status line gives it, from the bridge's state and
    /// the PTP service's line (`ptp_line`), if there is a service.
    fn clock_line(&self, clock: &ClockState, ptp: Option<&str>) -> ClockLine {
        match clock {
            ClockState::None => ClockLine::Waiting,
            ClockState::Settling {
                clock,
                for_ns,
                why: Some(why),
                ..
            } => ClockLine::SettlingLong {
                clock: *clock,
                seconds: (*for_ns / 1_000_000_000) as u64,
                why: *why,
            },
            ClockState::Settling { clock, .. } => ClockLine::Settling(*clock),
            ClockState::Ptp { .. } => match ptp {
                Some(text) => ClockLine::Ptp(text.to_string()),
                None => ClockLine::Settling(CardClock::Ptp),
            },
            ClockState::Stream { feed, .. } => ClockLine::StreamTimed(
                self.feeds
                    .iter()
                    .find(|named| named.id == *feed)
                    .map(|named| named.name.clone())
                    .unwrap_or_default(),
            ),
            ClockState::Mac => ClockLine::FreeRunning,
            ClockState::Held => ClockLine::Held,
            other => ClockLine::Unknown(format!("{other:?}")),
        }
    }

    /// The line printed each second, from the bridge's state taken once a
    /// second and the PTP service's line; the packet counts are kept for
    /// the next.
    pub fn status_line(&mut self, state: &BridgeState, ptp: Option<&str>) -> String {
        let card = CardLine {
            clock: self.clock_line(&state.clock, ptp),
            resyncs: state.resyncs,
            input_missing: state.input_missing,
            lead_frames: state.lead_frames,
            feeds_too_wide: state.feeds_too_wide,
            guarded: GuardCounts::new(state.inputs_clamped, state.inputs_non_finite),
            waiting_for_card: state.waiting_for_card,
            driven: state.card_driven,
            unfinished: state.card_unfinished,
        };
        let mut streams = Vec::new();
        for feed in &mut self.feeds {
            let found = state.feeds.iter().find(|(id, _)| *id == feed.id);
            let state = match found.map(|(_, state)| state) {
                Some(FeedState::Receiving {
                    packets,
                    lost,
                    late,
                    peak,
                    interface_away,
                    ..
                }) => {
                    let since = packets_since(*packets, feed.last);
                    feed.last = *packets;
                    StreamState::Receiving {
                        packets: since,
                        lost: *lost,
                        late: *late,
                        peak: *peak,
                        interface_away: *interface_away,
                    }
                }
                Some(FeedState::Silent(silence)) => {
                    feed.last = 0;
                    StreamState::Silent(silence.clone())
                }
                Some(other) => {
                    feed.last = 0;
                    StreamState::Unknown(format!("{other:?}"))
                }
                // Not in the bridge's state (yet).
                None => {
                    feed.last = 0;
                    StreamState::Silent(Silence::NotFound)
                }
            };
            streams.push(StreamLine {
                name: feed.name.clone(),
                range: feed.range,
                state,
            });
        }
        for send in &mut self.sends {
            let found = state.sends.iter().find(|(id, _)| *id == send.id);
            let (packets, peak, silent, interface_away, away_packets) =
                found.map_or((0, 0.0, 0, false, 0), |(_, state)| {
                    (
                        state.packets,
                        state.peak,
                        state.without_audio,
                        state.interface_away,
                        state.away_packets,
                    )
                });
            let since = packets_since(packets, send.last);
            send.last = packets;
            streams.push(StreamLine {
                name: send.name.clone(),
                range: send.range,
                state: StreamState::Sending {
                    packets: since,
                    peak,
                    silent,
                    interface_away,
                    away_packets,
                },
            });
        }
        status_line(&card, &streams)
    }
}

/// The stream a receive's name chooses this time round
/// ([`anyway_stream::browse::Browser::choose`]), and what to say: when the name
/// first chooses no stream because more than one is named so, the
/// streams; when it chooses one again, nothing (the description given
/// says so). `told` is whether the ambiguity was said, for this receive.
pub fn chosen_feed<E: fmt::Display>(
    feed: &str,
    choice: Result<Option<StreamInfo>, E>,
    told: &mut bool,
) -> (Option<StreamInfo>, Option<String>) {
    match choice {
        Ok(found) => {
            *told = false;
            (found, None)
        }
        Err(_) if *told => (None, None),
        Err(ambiguous) => {
            *told = true;
            let line = format!(
                "The receive \"{}\" takes no stream yet: {ambiguous}",
                shown(feed)
            );
            (None, Some(line))
        }
    }
}

/// The addresses the description `text` allows `found`, the stream read
/// from it, to come from (its source filter's); none: any.
pub fn allowed_sources(text: &str, found: Option<&StreamInfo>) -> Vec<Ipv4Addr> {
    match (Sdp::parse(text), found) {
        (Ok(sdp), Some(stream)) => StreamDescription::from_sdp(&sdp, stream).sources,
        _ => Vec::new(),
    }
}

/// What `anyway card` says on a system other than macOS.
#[cfg(not(target_os = "macos"))]
pub const NOT_MACOS: &str = "anyway card is for the Anyway Card on macOS. On Linux, \
     use anyway send --card and anyway receive --card (builds with the pipewire feature).";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receive_of_the_card_takes_the_sources_its_description_allows() {
        let text = |filter: &str| {
            format!(
                "v=0\r\no=- 7 1 IN IP4 192.0.2.5\r\ns=Desk\r\nc=IN IP4 239.69.1.1/32\r\nt=0 0\r\n\
                 m=audio 5004 RTP/AVP 97\r\n{filter}a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
            )
        };
        let allowed = |filter: &str| {
            let text = text(filter);
            let stream = Sdp::parse(&text).unwrap().streams().remove(0);
            allowed_sources(&text, Some(&stream))
        };
        let (one, two) = (Ipv4Addr::new(192, 0, 2, 5), Ipv4Addr::new(192, 0, 2, 6));
        let named = "a=source-filter: incl IN IP4 239.69.1.1 192.0.2.5 192.0.2.6\r\n";
        assert_eq!(allowed(named), [one, two]);
        // Shut out, not allowed: any other may send.
        let shut_out = "a=source-filter: excl IN IP4 239.69.1.1 192.0.2.6\r\n";
        assert!(allowed(shut_out).is_empty());
        assert!(allowed("").is_empty());
        assert!(allowed_sources("", None).is_empty());
    }

    #[test]
    fn the_cards_ptp_serves_by_quality_unless_no_serve_and_at_priority1_with_grandmaster() {
        use anyway_card_bridge::{BridgeConfig, Capacity};
        use anyway_stream::proto::ptp::ClockIdentity;
        use anyway_stream::ptp_service::Serve;
        use std::net::Ipv4Addr;
        let interface = Ipv4Addr::new(192, 0, 2, 1);
        let mut options = PtpOptions::follow(5);
        options.identity = Some(ClockIdentity([3; 8]));
        // As `anyway card` builds it: the policy from `clocking`, then the
        // PTP flags, read as the bridge will start its service.
        for (sends, free_run) in [(true, false), (false, false), (true, true)] {
            for (no_serve, serve) in [(false, Serve::ByQuality), (true, Serve::Never)] {
                let clocked = clocking(free_run, false, sends, None);
                let capacity = Capacity::new(1, 1).unwrap();
                let mut config = BridgeConfig::new(interface, clocked.policy, capacity);
                set_card_ptp(&mut config, &options, no_serve);
                let ptp = config.ptp_config().expect("PTP is started");
                assert_eq!(ptp.serve, serve, "--no-serve {no_serve}");
                assert_eq!(ptp.domain, 5);
                assert_eq!(ptp.identity, Some(ClockIdentity([3; 8])));
                // PTP 2.1 unless --ptp-minor-version 0.
                assert_eq!(ptp.ptp_minor_version, 1);
                let mut old_gear = options;
                old_gear.ptp_minor_version = 0;
                set_card_ptp(&mut config, &old_gear, no_serve);
                assert_eq!(config.ptp_config().unwrap().ptp_minor_version, 0);
            }
        }
        // --grandmaster --priority1 100: by preference.
        options.grandmaster = true;
        options.priority1 = 100;
        let clocked = clocking(
            false,
            false,
            true,
            options.grandmaster.then_some(options.priority1),
        );
        let capacity = Capacity::new(1, 1).unwrap();
        let mut config = BridgeConfig::new(interface, clocked.policy, capacity);
        set_card_ptp(&mut config, &options, false);
        assert_eq!(
            config.ptp_config().unwrap().serve,
            Serve::Prefer { priority1: 100 }
        );
    }

    #[test]
    fn a_receive_whose_name_is_ambiguous_says_so_once_and_takes_nothing() {
        let mut told = false;
        let ambiguous: Result<Option<StreamInfo>, String> = Err("more than one".into());
        let (found, said) = chosen_feed("Stage", ambiguous.clone(), &mut told);
        assert_eq!(found, None);
        assert_eq!(
            said.as_deref(),
            Some("The receive \"Stage\" takes no stream yet: more than one")
        );
        assert_eq!(
            chosen_feed("Stage", ambiguous.clone(), &mut told),
            (None, None)
        );
        // Chosen again (or gone), and ambiguous later: said again.
        assert_eq!(
            chosen_feed::<String>("Stage", Ok(None), &mut told),
            (None, None)
        );
        assert!(chosen_feed("Stage", ambiguous, &mut told).1.is_some());
    }
    use anyway_card_bridge::Span;
    use anyway_stream::receive_session::Why;

    fn range(first: u32, last: u32) -> Range {
        Range { first, last }
    }

    #[test]
    fn a_state_this_command_does_not_know_is_shown_as_such_not_as_another() {
        let clock = ClockLine::Unknown("Mystery".into());
        assert_eq!(clock.to_string(), "an unknown state (Mystery)");
        let card = CardLine {
            clock,
            resyncs: 0,
            input_missing: 0,
            lead_frames: None,
            feeds_too_wide: 0,
            guarded: GuardCounts::default(),
            waiting_for_card: false,
            driven: true,
            unfinished: 0,
        };
        let streams = [StreamLine {
            name: "A".into(),
            range: range(1, 2),
            state: StreamState::Unknown("Mystery { packets: 3 }".into()),
        }];
        let line = status_line(&card, &streams);
        assert!(line.contains("an unknown state (Mystery)"), "{line}");
        assert!(
            line.contains("\"A\" in 1-2: an unknown state (Mystery { packets: 3 })"),
            "{line}"
        );
        assert!(
            !line.contains("no clock yet") && !line.contains("not found"),
            "{line}"
        );
    }
    #[test]
    fn everything_told_has_the_words_the_command_printed() {
        use anyway_card_bridge::Span;
        use anyway_stream::proto::pcm::Encoding;
        use anyway_stream::proto::sdp::{RefClock, StreamInfo};
        let stream = StreamInfo {
            name: "A".into(),
            origin: std::net::Ipv4Addr::new(192, 0, 2, 1),
            session_id: 1,
            session_version: 1,
            destination: std::net::Ipv4Addr::new(239, 69, 0, 1),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: 48_000,
            channels: 2,
            frames_per_packet: 48,
            ref_clock: RefClock::PtpTraceable,
            media_clock_offset: Some(0),
            source: None,
        };
        let span = Span { first: 3, size: 2 };
        let cases = [
            (
                Told::silent(FeedId::for_tests(0), "A", Some(stream.clone()), span, Silence::NotFound),
                format!("\"A\" (found {stream}) is silent on inputs 3-4: not on the network yet."),
            ),
            (
                Told::silent(FeedId::for_tests(0), "A", None, Span { first: 5, size: 1 }, Silence::Stopped),
                "\"A\" is silent on inputs 5: its packets stopped; it is joined again when it \
                 returns."
                    .to_string(),
            ),
            (
                Told::late_lock_too_noisy(2_500_000.0, CardClock::Stream),
                "A PTP master was heard, but its lock is too unsteady to follow (PTP jitter 2.5 ms; \
                 a wired network gives well under 1 ms): the card stays on a stream's own clock."
                    .to_string(),
            ),
            (
                Told::took_ptp("xx-xx-xx-FF-FE-xx-xx-xx", true),
                "The clock is now PTP (grandmaster xx-xx-xx-FF-FE-xx-xx-xx); the card settles on \
                 it and the streams are joined again; the sends are withdrawn and announced again \
                 with the PTP clock."
                    .to_string(),
            ),
            (
                Told::took_ptp("xx-xx-xx-FF-FE-xx-xx-xx", false),
                "The clock is now PTP (grandmaster xx-xx-xx-FF-FE-xx-xx-xx); the card settles on \
                 it and the streams are joined again."
                    .to_string(),
            ),
            (
                Told::SendsNotBack,
                "The old sends did not come back from the card's thread within 2 s; the new ones \
                 are opened anyway (the card's thread lets go of the old ones before it starts \
                 the new)."
                    .to_string(),
            ),
            (
                Told::SendsReopened,
                "The sends are announced again, with the PTP clock in their descriptions."
                    .to_string(),
            ),
            (
                Told::sends_on_noisy_lock(1_500_000.0),
                "The PTP lock is noisy (jitter 1.5 ms, over the 1 ms receivers accept): the sends \
                 are timed by it all the same, and receivers may time them by their packets \
                 instead."
                    .to_string(),
            ),
            (
                Told::reopen_failed(SendId::for_tests(0), "Resolve out", "no route to the group", 4_000_000_000),
                "The sends could not be opened again under PTP: no route to the group. Trying \
                 again in 4 s; the receives carry on."
                    .to_string(),
            ),
            (
                Told::receiving(FeedId::for_tests(0), stream.clone(), span, false),
                format!("Receiving {stream} onto inputs 3-4"),
            ),
            (
                Told::receiving(FeedId::for_tests(0), stream.clone(), span, true),
                format!(
                    "Receiving {stream} onto inputs 3-4; the card will follow its own clock once \
                     it settles"
                ),
            ),
            (
                Told::packets_again(FeedId::for_tests(0), "A"),
                "\"A\": packets are arriving again.".to_string(),
            ),
            (
                Told::follows_stream(FeedId::for_tests(0), "A"),
                "The card follows the clock of \"A\".".to_string(),
            ),
        ];
        for (told, want) in cases {
            assert_eq!(told_words(&told), want, "{told:?}");
        }
        // A stream outside AES67 is labelled, as `discover` labels it.
        for (encoding, payload_type, label) in [
            (Encoding::F32, 122, "  [F32 (Anyway Stream only)]"),
            (Encoding::L20, 120, "  [L20 (not AES67)]"),
            (Encoding::Am824, 121, "  [AM824 1×AES3]"),
        ] {
            let stream = StreamInfo {
                encoding,
                payload_type,
                ..stream.clone()
            };
            assert_eq!(
                told_words(&Told::receiving(
                    FeedId::for_tests(0),
                    stream.clone(),
                    span,
                    true
                )),
                format!(
                    "Receiving {stream} onto inputs 3-4{label}; the card will follow its own \
                     clock once it settles"
                )
            );
        }
        // The note at the start is the same words. (Only for a noisy lock:
        // the bridge's `Bridge::noisy_ptp_jitter_ns` judges that, tested
        // in its rules.rs.)
        assert_eq!(
            noisy_sends_note(1_500_000.0),
            told_words(&Told::sends_on_noisy_lock(1_500_000.0))
        );
    }

    // The decisions behind these words (which stream is heard, what a
    // changed card does, why a settle is long) are the bridge's, and are
    // tested there (its rules.rs).

    #[test]
    fn a_stream_with_another_channel_count_is_silent_whatever_the_clock() {
        let text = silence_words(&Silence::channels(8, 2));
        assert!(text.contains('8') && text.contains('2'), "{text}");
    }

    #[test]
    fn a_stream_the_library_would_time_otherwise_is_silent_with_the_reason() {
        let why = Silence::off_clock(Why::NoPtpNamed);
        assert!(
            silence_words(&why).contains("names no PTP clock"),
            "{why:?}"
        );
    }

    #[test]
    fn a_card_resized_under_the_mapping_stops_the_command() {
        let stopped = Stopped::resized((2, 2), (16, 8));
        let text = stopped_words(&stopped);
        assert!(
            text.contains("resized") && text.contains("16 in, 8 out"),
            "{text}"
        );
    }

    #[test]
    fn a_card_come_back_wider_than_the_bridge_handles_stops_the_command() {
        let stopped = Stopped::too_wide((300, 2), 256);
        let text = stopped_words(&stopped);
        assert_eq!(
            text,
            "The Anyway Card came back with 300 in, 2 out, more than the 256 a side \
             this command handles. Stopped."
        );
    }

    #[test]
    fn a_card_taken_by_another_program_stops_the_command_and_one_away_is_tried_again() {
        assert!(stopped_words(&Stopped::busy(Some(4242))).contains("4242"));
        // A card that cannot name the process: none named.
        assert_eq!(
            stopped_words(&Stopped::busy(None)),
            "Another program took the Anyway Card; stopped."
        );
    }

    fn card(clock: ClockLine) -> CardLine {
        CardLine {
            clock,
            resyncs: 0,
            input_missing: 12,
            lead_frames: Some(144),
            feeds_too_wide: 0,
            guarded: GuardCounts::default(),
            waiting_for_card: false,
            driven: true,
            unfinished: 0,
        }
    }

    #[test]
    fn the_status_line_says_a_card_not_driven_or_with_cycles_unfinished_and_else_nothing() {
        let mut line = card(ClockLine::FreeRunning);
        let plain = status_line(&line, &[]);
        assert!(!plain.contains("driven"), "{plain}");
        assert!(!plain.contains("unfinished"), "{plain}");
        line.driven = false;
        assert_eq!(
            status_line(&line, &[]),
            "free-running | resyncs 0 | card: input frames missing 12, lead 144 frames, \
             not driven (nothing runs its cycles)"
        );
        line.driven = true;
        line.unfinished = 7;
        let text = status_line(&line, &[]);
        assert!(
            text.ends_with("lead 144 frames, 7 cycles unfinished"),
            "{text}"
        );
        line.unfinished = 1;
        let text = status_line(&line, &[]);
        assert!(text.ends_with(", 1 cycle unfinished"), "{text}");
        // Said while the card is away too.
        line.waiting_for_card = true;
        line.driven = false;
        let text = status_line(&line, &[]);
        assert!(text.contains("not driven"), "{text}");
    }

    #[test]
    fn a_cards_trouble_is_said_in_its_words() {
        assert_eq!(
            told_words(&Told::CardTrouble("the sound server is gone".into())),
            "The card reports trouble: the sound server is gone."
        );
    }

    #[test]
    fn a_ptp_clock_gone_and_back_is_said() {
        assert_eq!(
            told_words(&Told::ptp_lost("00-11-22-FF-FE-33-44-55")),
            "The PTP clock is gone (grandmaster 00-11-22-FF-FE-33-44-55): the card runs on from \
             its last time, on this Mac's own clock."
        );
        assert_eq!(
            told_words(&Told::ptp_again("00-11-22-FF-FE-33-44-55")),
            "The card follows PTP again (grandmaster 00-11-22-FF-FE-33-44-55)."
        );
    }

    #[test]
    fn the_status_line_gives_each_clock_state() {
        let lines: Vec<String> = [
            ClockLine::Waiting,
            ClockLine::Settling(CardClock::Ptp),
            ClockLine::Ptp("PTP locked 00-11-22-FF-FE-33-44-55  delay 1.0 µs".into()),
            ClockLine::StreamTimed("Wi-Fi mix".into()),
            ClockLine::FreeRunning,
            ClockLine::Held,
        ]
        .into_iter()
        .map(|clock| status_line(&card(clock), &[]))
        .collect();
        assert!(lines[0].starts_with("no clock yet"), "{}", lines[0]);
        assert!(lines[1].starts_with("settling on PTP"), "{}", lines[1]);
        assert!(lines[2].starts_with("PTP locked 00-11"), "{}", lines[2]);
        assert!(
            lines[3].starts_with("stream-timed by \"Wi-Fi mix\""),
            "{}",
            lines[3]
        );
        assert!(lines[4].starts_with("free-running"), "{}", lines[4]);
        assert!(lines[5].starts_with("holding the last"), "{}", lines[5]);
        assert_eq!(
            status_line(&card(ClockLine::Settling(CardClock::Stream)), &[]),
            "settling on a stream's own clock | resyncs 0 | card: input frames missing 12, lead 144 frames"
        );
    }

    #[test]
    fn the_status_line_gives_resyncs_the_cards_state_and_wide_feeds() {
        let mut line = card(ClockLine::FreeRunning);
        line.resyncs = 3;
        line.lead_frames = None;
        line.feeds_too_wide = 2;
        let text = status_line(&line, &[]);
        assert!(text.contains("resyncs 3"), "{text}");
        assert!(text.contains("lead n/a"), "{text}");
        assert!(text.contains("2 feed reads too wide"), "{text}");
        assert!(!text.contains("clamped"), "{text}");
        line.guarded = GuardCounts::new(480, 2);
        let text = status_line(&line, &[]);
        assert!(
            text.contains(", 480 samples clamped, 2 non-finite"),
            "{text}"
        );
        line.waiting_for_card = true;
        let text = status_line(&line, &[]);
        assert!(text.contains("waiting for the card"), "{text}");
        assert!(!text.contains("missing"), "{text}");
    }

    #[test]
    fn the_status_line_gives_each_stream() {
        let streams = [
            StreamLine {
                name: "Atmos 1-8".into(),
                range: range(1, 8),
                state: StreamState::Receiving {
                    packets: 1000,
                    lost: 2,
                    late: 1,
                    peak: 0.1,
                    interface_away: false,
                },
            },
            StreamLine {
                name: "Atmos 9-16".into(),
                range: range(9, 16),
                state: StreamState::Silent(Silence::NotFound),
            },
            StreamLine {
                name: "Resolve out".into(),
                range: range(1, 2),
                state: StreamState::Sending {
                    packets: 1000,
                    peak: 0.0,
                    silent: 0,
                    interface_away: false,
                    away_packets: 0,
                },
            },
            StreamLine {
                name: "Mic".into(),
                range: range(5, 5),
                state: StreamState::Sending {
                    packets: 1000,
                    peak: 1.0,
                    silent: 2400,
                    interface_away: false,
                    away_packets: 0,
                },
            },
        ];
        let text = status_line(&card(ClockLine::FreeRunning), &streams);
        assert!(
            text.contains(
                "| \"Atmos 1-8\" in 1-8: 1000 pkt/s  lost 2 late 1 in all  peak -20.0 dBFS"
            ),
            "{text}"
        );
        assert!(
            text.contains("| \"Atmos 9-16\" in 9-16: silent: not on the network yet"),
            "{text}"
        );
        assert!(
            text.contains("| \"Resolve out\" out 1-2: 1000 pkt/s  peak silent"),
            "{text}"
        );
        assert!(
            text.contains(
                "| \"Mic\" out 5: 1000 pkt/s  peak 0.0 dBFS  2400 sent without the card's audio"
            ),
            "{text}"
        );
    }

    #[test]
    fn each_flag_combination_has_its_clock_policy() {
        let gm = Some(1);
        let clocked = |policy, lock_wait_secs, stream_timed_receives| Clocking {
            policy,
            lock_wait_secs,
            stream_timed_receives,
        };
        let ptp = ClockPolicy::ptp(gm);
        // (--free-run, --stream-clock, sends)
        let cases = [
            (
                false,
                false,
                false,
                clocked(ClockPolicy::ptp_or_stream(gm), 15, false),
            ),
            (false, false, true, clocked(ptp, 15, false)),
            (
                true,
                false,
                false,
                clocked(ClockPolicy::ptp_or_stream(gm), 0, false),
            ),
            (
                true,
                false,
                true,
                clocked(ClockPolicy::ptp_or_mac(gm), 0, false),
            ),
            (
                false,
                true,
                false,
                clocked(ClockPolicy::StreamClock, 0, false),
            ),
            (false, true, true, clocked(ptp, 15, true)),
            (
                true,
                true,
                false,
                clocked(ClockPolicy::StreamClock, 0, false),
            ),
            (true, true, true, clocked(ClockPolicy::Mac, 0, true)),
        ];
        for (free_run, stream_clock, sends, want) in cases {
            assert_eq!(
                clocking(free_run, stream_clock, sends, gm),
                want,
                "--free-run {free_run}, --stream-clock {stream_clock}, sends {sends}"
            );
        }
        // Without --grandmaster.
        assert_eq!(
            clocking(false, false, true, None).policy,
            ClockPolicy::ptp(None)
        );
    }

    #[test]
    fn a_feed_and_a_send_whose_interface_is_away_say_so_with_their_names_escaped() {
        use anyway_card_bridge::SendState;
        let mut streams = Streams {
            feeds: vec![Named::new(
                FeedId::for_tests(0),
                "Pull\u{1b}[2J Loop".into(),
                range(1, 2),
            )],
            sends: vec![Named::new(
                SendId::for_tests(0),
                "Pull\u{1b}[2J Loop".into(),
                range(1, 2),
            )],
        };
        streams.feeds[0].last = 5_000;
        streams.sends[0].last = 5_000;
        let mut send = SendState::default();
        send.packets = 5_000;
        send.open = true;
        send.interface_away = true;
        send.away_packets = 3_000;
        let mut away = BridgeState::default();
        away.clock = ClockState::ptp("xx-xx-xx-FF-FE-xx-xx-xx", 0.0);
        away.lead_frames = Some(88);
        away.feeds = vec![(
            FeedId::for_tests(0),
            FeedState::receiving_away(5_000, 0, 0, 0.0),
        )];
        away.sends = vec![(SendId::for_tests(0), send)];
        let line = streams.status_line(&away, Some("PTP grandmaster (this machine)"));
        assert_eq!(
            line,
            "PTP grandmaster (this machine) | resyncs 0 | card: input frames missing 0, lead 88 \
             frames | \"Pull\\u{1b}[2J Loop\" in 1-2: interface away  0 pkt/s  lost 0 late 0 in \
             all  peak silent | \"Pull\\u{1b}[2J Loop\" out 1-2: interface away  0 pkt/s  3000 \
             not sent  peak silent"
        );
        // Packets flowing in the last second: not said, though the
        // state still says away (it is read once a second).
        streams.feeds[0].last = 4_000;
        streams.sends[0].last = 4_000;
        let line = streams.status_line(&away, Some("PTP grandmaster (this machine)"));
        assert!(!line.contains("interface away"), "{line}");
        assert!(line.contains("in 1-2: 1000 pkt/s"), "{line}");
        assert!(line.contains("out 1-2: 1000 pkt/s  peak"), "{line}");
        // A join that failed says it is tried again.
        let failed = silence_words(&Silence::Failed(
            "Can't assign requested address (os error 49)".into(),
        ));
        assert_eq!(
            failed,
            "could not join it: Can't assign requested address (os error 49); tried again \
             until it joins"
        );
    }

    #[test]
    fn the_status_line_from_a_bridge_state_is_the_line_the_command_printed() {
        use anyway_card_bridge::SendState;
        let mut streams = Streams {
            feeds: vec![Named::new(
                FeedId::for_tests(0),
                "Anyway Loop".into(),
                range(1, 2),
            )],
            sends: vec![Named::new(
                SendId::for_tests(0),
                "Anyway Loop".into(),
                range(1, 2),
            )],
        };
        // Locked on PTP (this machine the grandmaster), one receive and one
        // send: the line in sound-card.md, the second after the counts
        // were 1000 and 1000.
        streams.feeds[0].last = 1_000;
        streams.sends[0].last = 1_000;
        let peak = 10f32.powf(-80.0 / 20.0);
        let send = |packets, peak, without_audio| {
            let mut send = SendState::default();
            send.packets = packets;
            send.peak = peak;
            send.without_audio = without_audio;
            send.open = true;
            send
        };
        let mut locked = BridgeState::default();
        locked.clock = ClockState::ptp("xx-xx-xx-FF-FE-xx-xx-xx", 0.0);
        locked.input_missing = 1_464_792;
        locked.lead_frames = Some(85);
        locked.feeds = vec![(
            FeedId::for_tests(0),
            FeedState::receiving(2_016, 0, 0, peak),
        )];
        locked.sends = vec![(SendId::for_tests(0), send(2_018, peak, 4_942))];
        assert_eq!(
            streams.status_line(
                &locked,
                Some("PTP grandmaster (this machine) xx-xx-xx-FF-FE-xx-xx-xx")
            ),
            "PTP grandmaster (this machine) xx-xx-xx-FF-FE-xx-xx-xx | resyncs 0 | card: input \
             frames missing 1464792, lead 85 frames | \"Anyway Loop\" in 1-2: 1016 pkt/s  \
             lost 0 late 0 in all  peak -80.0 dBFS | \"Anyway Loop\" out 1-2: 1018 pkt/s  \
             peak -80.0 dBFS  4942 sent without the card's audio"
        );
        // Settling long, and why; a send reopened counts from 0 again.
        let mut settling = BridgeState::default();
        settling.clock =
            ClockState::settling(CardClock::Ptp, 12_500_000_000, Some(SettleWhy::NoProgram));
        settling.resyncs = 1;
        settling.input_missing = 12;
        settling.feeds_too_wide = 2;
        settling.feeds = vec![(
            FeedId::for_tests(0),
            FeedState::Silent(Silence::ClockSettling),
        )];
        settling.sends = vec![(SendId::for_tests(0), send(400, 0.0, 400))];
        assert_eq!(
            streams.status_line(&settling, None),
            "settling on PTP for 12 s: waiting for a program to use the card (this card's \
             clock only moves while a program plays or records through it; a newer plug-in \
             keeps the clock moving) | resyncs 1 | card: input frames missing 12, lead n/a, 2 \
             feed reads too wide to make | \"Anyway Loop\" in 1-2: silent: its clock is \
             settling; the card will follow it | \"Anyway Loop\" out 1-2: 400 pkt/s  peak \
             silent  400 sent without the card's audio"
        );
        // Free-running, the receive silent; the card stale.
        let mut free = Streams {
            feeds: vec![Named::new(
                FeedId::for_tests(3),
                "Atmos 9-16".into(),
                range(9, 16),
            )],
            sends: Vec::new(),
        };
        let mut free_running = BridgeState::default();
        free_running.clock = ClockState::Mac;
        free_running.waiting_for_card = true;
        free_running.feeds = vec![(FeedId::for_tests(3), FeedState::Silent(Silence::MacClock))];
        assert_eq!(
            free.status_line(&free_running, None),
            "free-running | resyncs 0 | card: waiting for the card to come back | \"Atmos \
             9-16\" in 9-16: silent: the card runs on this Mac's clock (--free-run), which no \
             received stream is timed by"
        );
        // Each clock state as the status line gave it.
        let line = |clock: ClockState, ptp: Option<&str>| {
            let mut state = BridgeState::default();
            state.clock = clock;
            let mut streams = Streams {
                feeds: vec![Named::new(
                    FeedId::for_tests(0),
                    "Wi-Fi mix".into(),
                    range(1, 2),
                )],
                sends: Vec::new(),
            };
            let text = streams.status_line(&state, ptp);
            text.split(" | ").next().unwrap().to_string()
        };
        assert_eq!(
            line(ClockState::None, None),
            "no clock yet (waiting for a stream)"
        );
        assert_eq!(
            line(ClockState::Held, None),
            "holding the last clock (it is gone)"
        );
        assert_eq!(
            line(ClockState::stream(FeedId::for_tests(0)), None),
            "stream-timed by \"Wi-Fi mix\""
        );
        let settling = ClockState::settling(CardClock::Mac, 3_000_000_000, None);
        assert_eq!(line(settling, None), "settling on this Mac's clock");
        let ptp = ClockState::ptp("gm", 0.0);
        assert_eq!(line(ptp.clone(), Some("PTP locked gm")), "PTP locked gm");
        assert_eq!(line(ptp, None), "settling on PTP");
    }

    #[test]
    fn a_long_settle_says_why() {
        let idle = ClockLine::SettlingLong {
            clock: CardClock::Ptp,
            seconds: 12,
            why: SettleWhy::NoProgram,
        }
        .to_string();
        assert!(idle.starts_with("settling on PTP for 12 s"), "{idle}");
        assert!(
            idle.contains("waiting for a program to use the card"),
            "{idle}"
        );
        assert!(
            idle.ends_with("a newer plug-in keeps the clock moving)"),
            "{idle}"
        );
        let noisy = ClockLine::SettlingLong {
            clock: CardClock::Ptp,
            seconds: 30,
            why: SettleWhy::unsteady(Some(17.2e6)),
        }
        .to_string();
        assert!(noisy.contains("too unsteady"), "{noisy}");
        assert!(noisy.contains("PTP jitter 17.2 ms"), "{noisy}");
        let stream = ClockLine::SettlingLong {
            clock: CardClock::Stream,
            seconds: 11,
            why: SettleWhy::unsteady(None),
        }
        .to_string();
        assert!(
            stream.contains("too unsteady") && !stream.contains("jitter"),
            "{stream}"
        );
    }

    #[test]
    fn a_long_settle_with_low_jitter_is_not_called_unsteady_jitter() {
        // Seen live: a grandmaster that had just started, PTP jitter not
        // yet measured (0.0) or tens of microseconds.
        let low = ClockLine::SettlingLong {
            clock: CardClock::Ptp,
            seconds: 10,
            why: SettleWhy::unsteady(Some(0.0)),
        }
        .to_string();
        assert!(!low.contains("too unsteady"), "{low}");
        assert!(low.contains("no PTP jitter reading yet"), "{low}");
        assert!(!low.contains("0.00 ms"), "{low}");
        let measured = ClockLine::SettlingLong {
            clock: CardClock::Ptp,
            seconds: 10,
            why: SettleWhy::unsteady(Some(50_000.0)),
        }
        .to_string();
        assert!(
            measured.contains("PTP jitter is low (0.05 ms)"),
            "{measured}"
        );
    }

    #[test]
    fn the_unsteady_late_lock_says_its_jitter_and_the_clock_kept() {
        let text = late_lock_too_noisy(15.3e6, CardClock::Mac);
        assert!(text.contains("PTP jitter 15.3 ms"), "{text}");
        assert!(text.contains("this Mac's clock"), "{text}");
    }

    /// T9: what a stream at another rate says under keep.
    #[test]
    fn under_keep_a_stream_at_another_rate_says_both_rates() {
        let told = Told::silent(
            FeedId::for_tests(0),
            "Stage",
            None,
            Span { first: 1, size: 2 },
            Silence::rate(44_100, 48_000),
        );
        assert_eq!(
            told_words(&told),
            "\"Stage\" is silent on inputs 1-2: the stream runs at 44100 Hz; the card at 48000 Hz."
        );
        assert_eq!(told_line(&told), Some(told_words(&told)));
    }

    /// T9: the card moved under match.
    #[test]
    fn under_match_a_moved_card_says_from_what_rate_to_what() {
        assert_eq!(
            told_words(&Told::matched(
                FeedId::for_tests(0),
                "Stage",
                96_000,
                48_000
            )),
            "The card moved from 48000 Hz to 96000 Hz to match \"Stage\"."
        );
    }

    /// T13's words: a card made again to move it, the graph that stayed,
    /// the match lost and regained, and the card not driving
    /// (resampler-design §4.2, §5.3 to §5.5).
    #[test]
    fn the_linux_hosts_news_is_said_in_the_designs_words() {
        assert_eq!(
            told_words(&Told::matched_remade(
                FeedId::for_tests(0),
                "Stage",
                44_100,
                48_000
            )),
            "The card moved from 48000 Hz to 44100 Hz to match \"Stage\". Programs using \
             the card were disconnected."
        );
        assert_eq!(
            told_words(&Told::graph_stayed(
                44_100,
                Some(48_000),
                Some("Stage".into()),
                48_000
            )),
            "The card moved from 48000 Hz to 44100 Hz to match \"Stage\", but PipeWire's \
             graph stayed at 48000 Hz: PipeWire converts between them. The card was made \
             again without the force (a short gap)."
        );
        assert_eq!(
            told_words(&Told::graph_stayed(44_100, None, None, 48_000)),
            "PipeWire's graph stayed at 48000 Hz, not the card's 44100 Hz: PipeWire converts \
             between them. The card was made again without the force (a short gap)."
        );
        assert_eq!(
            told_words(&Told::match_lost(48_000, 44_100)),
            "match lost: PipeWire's graph moved to 48000 Hz (another program forced it); \
             PipeWire converts."
        );
        assert_eq!(
            told_words(&Told::match_regained(44_100)),
            "match regained: PipeWire's graph is back at 44100 Hz."
        );
        assert_eq!(
            told_words(&Told::NotDriving),
            crate::rate_match::NOT_DRIVING_WORDS
        );
        assert_eq!(
            told_words(&Told::not_started(44_100)),
            "PipeWire did not start the card within 5 s, so the force was not taken; the card \
             was made again without the force, at 44100 Hz (a short gap)."
        );
        assert_eq!(
            told_words(&Told::shared_graph_overridden(
                vec!["Firefox".into(), "pw-cat".into()],
                44_100
            )),
            "--force-shared-rate: PipeWire's graph was moved to 44100 Hz although other \
             programs were using it (Firefox, pw-cat)."
        );
    }

    /// What a feed refused a match for `why` says (the stream at 44100 Hz,
    /// the card at 48000 Hz).
    fn refused(why: MatchRefusal) -> String {
        told_words(&Told::match_refused(
            FeedId::for_tests(0),
            "Stage",
            44_100,
            48_000,
            why,
        ))
    }

    const REFUSED: &str = "\"Stage\": silent: the stream runs at 44100 Hz; the card at 48000 Hz, \
                           and could not be matched: ";

    /// T9 and the Mac hand check: the card does not offer the rate.
    #[test]
    fn a_match_refused_by_the_card_says_the_rate_it_does_not_offer() {
        assert_eq!(
            refused(MatchRefusal::NotOffered),
            format!("{REFUSED}the card does not offer 44100 Hz.")
        );
    }

    #[test]
    fn a_match_refused_once_the_rate_is_chosen_names_who_chose_it() {
        assert_eq!(
            refused(MatchRefusal::fixed(48_000, Some("Other".into()))),
            format!("{REFUSED}the card's rate was already chosen, to match \"Other\".")
        );
        assert_eq!(
            refused(MatchRefusal::fixed(48_000, None)),
            format!("{REFUSED}the card's rate was already chosen.")
        );
    }

    #[test]
    fn a_match_refused_for_the_sends_names_them() {
        assert_eq!(
            refused(MatchRefusal::sends(vec!["Desk".into(), "Mon".into()])),
            format!(
                "{REFUSED}the card is sending (\"Desk\", \"Mon\"), and match does not move a \
                 card that is sending."
            )
        );
    }

    #[test]
    fn a_match_refused_for_the_shared_graph_names_the_programs() {
        assert_eq!(
            refused(MatchRefusal::shared_graph(vec![
                "Firefox".into(),
                "mpv".into()
            ])),
            format!(
                "{REFUSED}other programs are using PipeWire (Firefox, mpv); \
                 --force-shared-rate moves it anyway."
            )
        );
    }

    #[test]
    fn a_match_refused_by_the_users_settings_says_the_rate_they_force() {
        assert_eq!(
            refused(MatchRefusal::forced_by_user(48_000)),
            format!("{REFUSED}PipeWire's settings force 48000 Hz.")
        );
    }

    #[test]
    fn a_match_not_taken_says_the_rate_asked_and_the_wait() {
        assert_eq!(
            refused(MatchRefusal::not_taken(48_000)),
            format!("{REFUSED}PipeWire did not move to 44100 Hz within 2 s.")
        );
    }

    /// A move that failed says why, in the card's words.
    #[test]
    fn a_match_that_failed_says_why_in_the_cards_words() {
        assert_eq!(
            refused(MatchRefusal::failed(
                "PipeWire could not make the card's node again"
            )),
            format!(
                "{REFUSED}the card could not be moved (PipeWire could not make the card's \
                 node again)."
            )
        );
    }

    /// The refusal is said once, by `Told::MatchRefused`: the silence told
    /// just before it, which carries the same refusal, is not printed.
    #[test]
    fn a_refused_match_is_printed_once() {
        let silent = Told::silent(
            FeedId::for_tests(0),
            "Stage",
            None,
            Span { first: 1, size: 2 },
            Silence::rate_refused(44_100, 48_000, MatchRefusal::NotOffered),
        );
        assert_eq!(told_line(&silent), None);
        let refused = Told::match_refused(
            FeedId::for_tests(0),
            "Stage",
            44_100,
            48_000,
            MatchRefusal::NotOffered,
        );
        assert_eq!(told_line(&refused), Some(told_words(&refused)));
        // Its silence, asked for alone (the status of a feed), says why.
        assert_eq!(
            silence_words(&Silence::rate_refused(
                44_100,
                48_000,
                MatchRefusal::NotOffered
            )),
            "the stream runs at 44100 Hz; the card at 48000 Hz, and could not be matched: \
             the card does not offer 44100 Hz"
        );
    }

    #[test]
    fn every_reason_for_silence_has_words() {
        for silence in [
            Silence::NotFound,
            Silence::rate(44_100, 48_000),
            Silence::other_domain(1, 0),
            Silence::off_clock(Why::NoisyLock { jitter_ns: 2e6 }),
            Silence::MacClock,
            Silence::SecondStreamClock,
            Silence::ClockSettling,
            Silence::Stopped,
            Silence::Failed("address in use".into()),
        ] {
            assert!(!silence_words(&silence).is_empty());
        }
        let words = silence_words(&Silence::rate(44_100, 96_000));
        assert!(
            words.contains("44100") && words.contains("96000"),
            "{words}"
        );
        assert!(silence_words(&Silence::Failed("address in use".into())).contains("address in use"));
    }
}
