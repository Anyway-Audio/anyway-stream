// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What `paradiso card` says, and the decisions behind its words: whether
//! a stream may be heard on the card, what to do when the card changed
//! under the command, and the status line printed each second. Pure: no
//! card, no network, so it is built and tested on every system.

use std::fmt;

use paradiso::proto::sdp::RefClock;
use paradiso::receive_session::{choose_timing, Timing, Why};

use crate::mapping::Range;

/// The only rate the card runs at.
pub const CARD_RATE: u32 = 48_000;

/// A PTP lock with more jitter than this is too noisy to time a received
/// stream by: the threshold the library's `choose_timing` applies (a test
/// holds the two together).
pub const NOISY_JITTER_NS: f64 = 1_000_000.0;

/// Whether a PTP lock with this jitter is too noisy, as the library judges.
pub fn noisy(jitter_ns: f64) -> bool {
    jitter_ns > NOISY_JITTER_NS
}

/// How long a PTP lock heard after the start must stay locked and steady
/// (not [`noisy`]) before it takes the card's clock, so a lock flickering
/// round the threshold does not take it and lose it again.
pub const STEADY_HOLD_NS: i64 = 3_000_000_000;

/// What to do about a PTP lock heard after the start, while the card is on
/// another clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LateLock {
    /// Keep the clock the card has (no lock, or not steady for long enough).
    Wait,
    /// Keep the clock the card has, and say once that a master was heard
    /// whose lock is too unsteady to follow.
    TooNoisy { jitter_ns: f64 },
    /// The lock has been steady for the hold: PTP takes the card's clock.
    Take,
}

/// Judges a late PTP lock, reading by reading (the main loop's 50 ms).
#[derive(Debug, Default)]
pub struct LatePtp {
    steady_since: Option<i64>,
    told_noisy: bool,
}

impl LatePtp {
    /// `locked`: the service gives a model; `jitter_ns`: its jitter now.
    pub fn judge(&mut self, locked: bool, jitter_ns: f64, now_ns: i64) -> LateLock {
        if !locked || noisy(jitter_ns) {
            self.steady_since = None;
            if locked && !self.told_noisy {
                self.told_noisy = true;
                return LateLock::TooNoisy { jitter_ns };
            }
            return LateLock::Wait;
        }
        let since = *self.steady_since.get_or_insert(now_ns);
        match now_ns - since >= STEADY_HOLD_NS {
            true => LateLock::Take,
            false => LateLock::Wait,
        }
    }
}

/// What is printed, once, for [`LateLock::TooNoisy`].
pub fn late_lock_too_noisy(jitter_ns: f64, kept: CardClock) -> String {
    format!(
        "A PTP master was heard, but its lock is too unsteady to follow (PTP jitter {:.1} ms; \
         a wired network gives well under 1 ms): the card stays on {}.",
        jitter_ns / 1e6,
        kept.words()
    )
}

/// The card's clock is not moving: its latest zero timestamp (host ticks;
/// 0 before the first) is more than a second old at `now_ticks`. A
/// plug-in without the idle ticker stamps one every 16,384 frames (0.34 s)
/// while a program plays or records through the card, and none otherwise:
/// its clock only moves then, so this means no program is using it. A
/// plug-in with the idle ticker stamps one every period with or without a
/// program (a thread of its own wakes every quarter period), so its latest
/// zero timestamp is at most about 1.25 periods (0.43 s) old while no
/// program has IO started and about 2.25 periods (0.77 s) while one has IO
/// started but Core Audio is not asking: this is never true of it while it
/// runs.
pub fn card_idle(zero_ticks: u64, now_ticks: u64, ticks_per_second: f64) -> bool {
    zero_ticks == 0 || now_ticks.saturating_sub(zero_ticks) as f64 > ticks_per_second
}

/// Why the card has been settling for long.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SettleWhy {
    /// The card's clock is not moving: on a plug-in without the idle
    /// ticker, no program is using it (see [`card_idle`]).
    NoProgram,
    /// The clock it follows moves about too much to settle on; the PTP
    /// jitter when that clock is PTP.
    Unsteady { jitter_ns: Option<f64> },
}

/// The reason, from what the command can tell: whether the card is idle,
/// what it follows, and the PTP jitter if there is a service.
pub fn settle_why(card_idle: bool, clock: CardClock, ptp_jitter_ns: Option<f64>) -> SettleWhy {
    if card_idle {
        SettleWhy::NoProgram
    } else {
        SettleWhy::Unsteady {
            jitter_ns: ptp_jitter_ns.filter(|_| clock == CardClock::Ptp),
        }
    }
}

/// How long the card has been settling on the clock it follows now: a
/// change of clock (PTP taking over from a stream's own clock) starts the
/// count again, so a long-settle reason is about the clock named.
#[derive(Debug, Default)]
pub struct SettleTimer {
    since: Option<(i64, CardClock)>,
}

impl SettleTimer {
    /// Nanoseconds the card has been settling on clock at now (local
    /// nanoseconds), or None when it is not settling.
    pub fn settling_for(&mut self, settling: bool, clock: CardClock, now: i64) -> Option<i64> {
        if !settling {
            self.since = None;
            return None;
        }
        match self.since {
            Some((start, on)) if on == clock => Some(now - start),
            _ => {
                self.since = Some((now, clock));
                Some(0)
            }
        }
    }
}

/// What the card's clock follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardClock {
    /// Nothing yet (no PTP lock and no sends): the card runs on this Mac's
    /// clock until the first receive's own clock has settled.
    Waiting,
    /// The PTP service, locked.
    Ptp,
    /// This Mac's own clock (`--free-run` with sends).
    Mac,
    /// A received stream's own clock.
    Stream,
}

impl CardClock {
    fn words(self) -> &'static str {
        match self {
            CardClock::Waiting => "no clock yet",
            CardClock::Ptp => "PTP",
            CardClock::Mac => "this Mac's clock",
            CardClock::Stream => "a stream's own clock",
        }
    }
}

/// What a stream on the network offers, as far as hearing it goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    pub channels: u16,
    pub sample_rate: u32,
    /// The PTP domain the stream names, when it names one.
    pub ptp_domain: Option<u8>,
}

impl Offer {
    pub fn new(channels: u16, sample_rate: u32, ref_clock: &RefClock) -> Offer {
        let ptp_domain = match ref_clock {
            RefClock::Ptp { domain, .. } => Some(*domain),
            _ => None,
        };
        Offer {
            channels,
            sample_rate,
            ptp_domain,
        }
    }
}

/// Whether a stream names the PTP clock this command follows: PTP in its
/// domain, or any traceable PTP clock. Only then is the PTP service handed
/// to its receive session.
pub fn names_our_ptp(ref_clock: &RefClock, domain: u8) -> bool {
    match ref_clock {
        RefClock::Ptp { domain: named, .. } => *named == domain,
        RefClock::PtpTraceable => true,
        _ => false,
    }
}

/// What the library will time a stream by if it is started now: its own
/// decision ([`choose_timing`]) on what the session will be given.
pub fn predict_timing(
    stream_clock: bool,
    ref_clock: &RefClock,
    domain: u8,
    locked: bool,
    jitter_ns: f64,
) -> Timing {
    let ours = names_our_ptp(ref_clock, domain);
    choose_timing(stream_clock, ours, ours && locked, jitter_ns)
}

/// What to do with a stream that has been found.
#[derive(Clone, Debug, PartialEq)]
pub enum Hearing {
    /// Start it and put it on the card.
    Yes,
    /// Start it; once its own clock has settled the card follows it.
    AsClock,
    /// The card's clock is about to change (PTP has locked): ask again then.
    Later,
    /// Leave its channels silent, for this reason.
    No(Silence),
}

/// May this stream be heard on its channels? Only if it has exactly as
/// many channels as its range, runs at the card's rate, and the library
/// would time it by the clock the card follows: anything else would need
/// squeezing, truncating or resampling.
pub fn may_hear(
    range_size: u32,
    offer: Offer,
    domain: u8,
    card: CardClock,
    timing: &Timing,
) -> Hearing {
    if offer.channels as u32 != range_size {
        return Hearing::No(Silence::Channels {
            stream: offer.channels,
            range: range_size,
        });
    }
    if offer.sample_rate != CARD_RATE {
        return Hearing::No(Silence::Rate(offer.sample_rate));
    }
    match (card, timing) {
        (CardClock::Ptp, _) if offer.ptp_domain.is_some_and(|d| d != domain) => {
            Hearing::No(Silence::OtherDomain {
                stream: offer.ptp_domain.unwrap_or_default(),
                ours: domain,
            })
        }
        (CardClock::Ptp, Timing::Ptp) => Hearing::Yes,
        (CardClock::Ptp, Timing::Stream { why }) => Hearing::No(Silence::OffClock { why: *why }),
        (CardClock::Mac, _) => Hearing::No(Silence::MacClock),
        (CardClock::Waiting, Timing::Stream { .. }) => Hearing::AsClock,
        (CardClock::Stream, Timing::Stream { .. }) => Hearing::No(Silence::SecondStreamClock),
        // A PTP-timed stream while the card is not on PTP: PTP has just
        // locked, and the card is about to take it.
        (CardClock::Waiting | CardClock::Stream, Timing::Ptp) => Hearing::Later,
    }
}

/// Why a receive's channels are silent.
#[derive(Clone, Debug, PartialEq)]
pub enum Silence {
    /// Not on the network (yet).
    NotFound,
    /// The stream has another channel count than its range.
    Channels { stream: u16, range: u32 },
    /// Not at the card's rate.
    Rate(u32),
    /// It names PTP in another domain than the one followed.
    OtherDomain { stream: u8, ours: u8 },
    /// The library would time it by its own packets while the card follows PTP.
    OffClock { why: Why },
    /// The card runs on this Mac's clock, which no received stream is timed by.
    MacClock,
    /// Another stream's own clock already times the card.
    SecondStreamClock,
    /// Its own clock is settling; the card will follow it.
    ClockSettling,
    /// Its packets stopped; it is joined again when it is found.
    Stopped,
    /// It could not be joined.
    Failed(String),
}

impl fmt::Display for Silence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Silence::NotFound => f.write_str("not on the network yet"),
            Silence::Channels { stream, range } => write!(
                f,
                "the stream has {stream} channel{}, its range {range}; it is not squeezed in or cut",
                if *stream == 1 { "" } else { "s" }
            ),
            Silence::Rate(rate) => write!(f, "the stream runs at {rate} Hz; the card at {CARD_RATE} Hz"),
            Silence::OtherDomain { stream, ours } => write!(
                f,
                "the stream names PTP domain {stream}; the card follows domain {ours}"
            ),
            Silence::OffClock { why } => write!(
                f,
                "it would be timed by its own packets ({}) while the card follows PTP; that needs resampling",
                crate::why_words(why)
            ),
            Silence::MacClock => f.write_str(
                "the card runs on this Mac's clock (--free-run), which no received stream is timed by",
            ),
            Silence::SecondStreamClock => f.write_str(
                "another stream's own clock times the card; a second one would need resampling",
            ),
            Silence::ClockSettling => f.write_str("its clock is settling; the card will follow it"),
            Silence::Stopped => f.write_str("its packets stopped; it is joined again when it returns"),
            Silence::Failed(error) => write!(f, "could not join it: {error}"),
        }
    }
}

/// What reattaching to a card that changed under the command gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reattached {
    /// Attached again, with these (inputs, outputs).
    Counts(usize, usize),
    /// Another program owns the card now.
    Busy(u32),
    /// Not reachable for now (Core Audio restarting, say).
    Unavailable,
}

/// What the command does after the card changed under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterStale {
    /// Settle again and carry on.
    CarryOn,
    /// Try again shortly.
    TryAgain,
    Stop(Stopped),
}

/// Why the command stopped while running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
    Busy(u32),
    /// The card's counts no longer hold the mapping.
    Resized {
        now: (usize, usize),
        needs: (u32, u32),
    },
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stopped::Busy(pid) => write!(
                f,
                "Another program (process {pid}) took the Paradiso sound card; stopped."
            ),
            Stopped::Resized { now, needs } => write!(
                f,
                "The Paradiso sound card was resized under this command to {} in, {} out; \
                 the mapping needs at least {} in, {} out. Stopped.",
                now.0, now.1, needs.0, needs.1
            ),
        }
    }
}

/// The decision after a reattach, given the highest (input, output)
/// channel the mapping names (0 for a side it does not use).
pub fn after_reattach(reattached: Reattached, needs: (u32, u32)) -> AfterStale {
    match reattached {
        Reattached::Counts(inputs, outputs)
            if inputs >= needs.0 as usize && outputs >= needs.1 as usize =>
        {
            AfterStale::CarryOn
        }
        Reattached::Counts(inputs, outputs) => AfterStale::Stop(Stopped::Resized {
            now: (inputs, outputs),
            needs,
        }),
        Reattached::Busy(pid) => AfterStale::Stop(Stopped::Busy(pid)),
        Reattached::Unavailable => AfterStale::TryAgain,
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
}

impl fmt::Display for ClockLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClockLine::Waiting => f.write_str("no clock yet (waiting for a stream)"),
            ClockLine::Settling(clock) => write!(f, "settling on {}", clock.words()),
            ClockLine::SettlingLong {
                clock,
                seconds,
                why,
            } => {
                write!(f, "settling on {} for {seconds} s: ", clock.words())?;
                match why {
                    SettleWhy::NoProgram => f.write_str(
                        "waiting for a program to use the card (this card's clock only moves \
                         while a program plays or records through it; a newer plug-in keeps \
                         the clock moving)",
                    ),
                    SettleWhy::Unsteady {
                        jitter_ns: Some(jitter),
                    } if noisy(*jitter) => write!(
                        f,
                        "the clock is too unsteady to follow (PTP jitter {:.1} ms; a wired \
                         network gives well under 1 ms)",
                        jitter / 1e6
                    ),
                    // 0.0 is the service's "not measured yet".
                    SettleWhy::Unsteady {
                        jitter_ns: Some(jitter),
                    } if *jitter == 0.0 => f.write_str(
                        "the card has not settled on it yet (no PTP jitter reading yet)",
                    ),
                    SettleWhy::Unsteady {
                        jitter_ns: Some(jitter),
                    } => write!(
                        f,
                        "the card has not settled on it yet, though PTP jitter is low \
                         ({:.2} ms)",
                        jitter / 1e6
                    ),
                    SettleWhy::Unsteady { jitter_ns: None } => {
                        f.write_str("the clock is too unsteady to follow")
                    }
                }
            }
            ClockLine::Ptp(text) => f.write_str(text),
            ClockLine::StreamTimed(name) => write!(f, "stream-timed by \"{name}\""),
            ClockLine::FreeRunning => f.write_str("free-running"),
            ClockLine::Held => f.write_str("holding the last stream clock (its stream stopped)"),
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
    /// The card changed and is not reachable yet.
    pub waiting_for_card: bool,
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
    },
    Sending {
        /// Packets in the last second.
        packets: u64,
        peak: f32,
        /// Packets sent without (all of) the card's audio, in all: while
        /// the card settles, or before its output was read.
        silent: u64,
    },
    Silent(Silence),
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
    for stream in streams {
        let (side, what) = match &stream.state {
            StreamState::Receiving {
                packets,
                lost,
                late,
                peak,
            } => (
                "in",
                format!(
                    "{packets} pkt/s  lost {lost} late {late} in all  peak {}",
                    level(*peak)
                ),
            ),
            StreamState::Sending {
                packets,
                peak,
                silent,
            } => {
                let silent = match silent {
                    0 => String::new(),
                    n => format!("  {n} sent without the card's audio"),
                };
                (
                    "out",
                    format!("{packets} pkt/s  peak {}{silent}", level(*peak)),
                )
            }
            StreamState::Silent(why) => ("in", format!("silent: {why}")),
        };
        line.push_str(&format!(
            " | \"{}\" {side} {}: {what}",
            stream.name, stream.range
        ));
    }
    line
}

/// What `paradiso card` says on a system other than macOS.
#[cfg(not(target_os = "macos"))]
pub const NOT_MACOS: &str = "paradiso card is for the Paradiso sound card on macOS. On Linux, \
     use paradiso send --card and paradiso receive --card (builds with the pipewire feature).";

#[cfg(test)]
mod tests {
    use super::*;
    use paradiso::proto::ptp::ClockIdentity;

    fn range(first: u32, last: u32) -> Range {
        Range { first, last }
    }

    const PTP_HERE: Offer = Offer {
        channels: 8,
        sample_rate: 48_000,
        ptp_domain: Some(0),
    };

    fn stream_timed(why: Why) -> Timing {
        Timing::Stream { why }
    }

    #[test]
    fn a_stream_on_the_cards_ptp_clock_is_heard() {
        assert_eq!(
            may_hear(8, PTP_HERE, 0, CardClock::Ptp, &Timing::Ptp),
            Hearing::Yes
        );
    }

    #[test]
    fn a_stream_with_another_channel_count_is_silent_whatever_the_clock() {
        for card in [CardClock::Ptp, CardClock::Waiting, CardClock::Mac] {
            let hearing = may_hear(2, PTP_HERE, 0, card, &Timing::Ptp);
            assert_eq!(
                hearing,
                Hearing::No(Silence::Channels {
                    stream: 8,
                    range: 2
                })
            );
        }
        let text = Silence::Channels {
            stream: 8,
            range: 2,
        }
        .to_string();
        assert!(text.contains('8') && text.contains('2'), "{text}");
    }

    #[test]
    fn a_stream_at_another_rate_is_silent() {
        let offer = Offer {
            sample_rate: 96_000,
            ..PTP_HERE
        };
        assert_eq!(
            may_hear(8, offer, 0, CardClock::Ptp, &Timing::Ptp),
            Hearing::No(Silence::Rate(96_000))
        );
    }

    #[test]
    fn a_stream_the_library_would_time_otherwise_is_silent_with_the_reason() {
        let offer = Offer {
            ptp_domain: None,
            ..PTP_HERE
        };
        let hearing = may_hear(8, offer, 0, CardClock::Ptp, &stream_timed(Why::NoPtpNamed));
        assert_eq!(
            hearing,
            Hearing::No(Silence::OffClock {
                why: Why::NoPtpNamed
            })
        );
        let Hearing::No(why) = hearing else {
            unreachable!()
        };
        assert!(why.to_string().contains("names no PTP clock"), "{why}");
        // PTP in another domain.
        let offer = Offer {
            ptp_domain: Some(3),
            ..PTP_HERE
        };
        assert_eq!(
            may_hear(8, offer, 0, CardClock::Ptp, &stream_timed(Why::NoPtpNamed)),
            Hearing::No(Silence::OtherDomain { stream: 3, ours: 0 })
        );
        // On this Mac's clock nothing received is heard.
        assert_eq!(
            may_hear(8, PTP_HERE, 0, CardClock::Mac, &stream_timed(Why::NoLock)),
            Hearing::No(Silence::MacClock)
        );
        // A second stream-timed stream.
        assert_eq!(
            may_hear(
                8,
                PTP_HERE,
                0,
                CardClock::Stream,
                &stream_timed(Why::NoLock)
            ),
            Hearing::No(Silence::SecondStreamClock)
        );
    }

    #[test]
    fn with_no_clock_yet_the_first_stream_times_the_card() {
        assert_eq!(
            may_hear(
                8,
                PTP_HERE,
                0,
                CardClock::Waiting,
                &stream_timed(Why::NoLock)
            ),
            Hearing::AsClock
        );
        // PTP-timed while the card is not on PTP: PTP has just locked.
        for card in [CardClock::Waiting, CardClock::Stream] {
            assert_eq!(may_hear(8, PTP_HERE, 0, card, &Timing::Ptp), Hearing::Later);
        }
    }

    #[test]
    fn the_library_is_asked_with_what_the_session_will_be_given() {
        let gm = ClockIdentity([1, 2, 3, 4, 5, 6, 7, 8]);
        let here = RefClock::Ptp {
            grandmaster: gm,
            domain: 0,
        };
        let there = RefClock::Ptp {
            grandmaster: gm,
            domain: 5,
        };
        assert_eq!(predict_timing(false, &here, 0, true, 50_000.0), Timing::Ptp);
        assert_eq!(
            predict_timing(false, &RefClock::PtpTraceable, 0, true, 50_000.0),
            Timing::Ptp
        );
        assert_eq!(
            predict_timing(false, &there, 0, true, 50_000.0),
            stream_timed(Why::NoPtpNamed)
        );
        assert_eq!(
            predict_timing(false, &here, 0, false, 0.0),
            stream_timed(Why::NoLock)
        );
        assert_eq!(
            predict_timing(true, &here, 0, true, 50_000.0),
            stream_timed(Why::Asked)
        );
        assert_eq!(
            predict_timing(false, &RefClock::Local, 0, true, 50_000.0),
            stream_timed(Why::NoPtpNamed)
        );
        assert!(names_our_ptp(&here, 0) && !names_our_ptp(&there, 0));
        assert_eq!(Offer::new(2, 48_000, &there).ptp_domain, Some(5));
        assert_eq!(Offer::new(2, 48_000, &RefClock::Local).ptp_domain, None);
    }

    #[test]
    fn a_card_that_changed_but_still_holds_the_mapping_carries_on() {
        assert_eq!(
            after_reattach(Reattached::Counts(16, 8), (16, 8)),
            AfterStale::CarryOn
        );
        assert_eq!(
            after_reattach(Reattached::Counts(64, 64), (16, 0)),
            AfterStale::CarryOn
        );
    }

    #[test]
    fn a_card_resized_under_the_mapping_stops_the_command() {
        let after = after_reattach(Reattached::Counts(2, 2), (16, 8));
        assert_eq!(
            after,
            AfterStale::Stop(Stopped::Resized {
                now: (2, 2),
                needs: (16, 8)
            })
        );
        let AfterStale::Stop(stopped) = after else {
            unreachable!()
        };
        let text = stopped.to_string();
        assert!(
            text.contains("resized") && text.contains("16 in, 8 out"),
            "{text}"
        );
        // One side short is enough.
        assert!(matches!(
            after_reattach(Reattached::Counts(16, 4), (16, 8)),
            AfterStale::Stop(Stopped::Resized { .. })
        ));
    }

    #[test]
    fn a_card_taken_by_another_program_stops_the_command_and_one_away_is_tried_again() {
        let after = after_reattach(Reattached::Busy(4242), (2, 2));
        assert_eq!(after, AfterStale::Stop(Stopped::Busy(4242)));
        assert!(Stopped::Busy(4242).to_string().contains("4242"));
        assert_eq!(
            after_reattach(Reattached::Unavailable, (2, 2)),
            AfterStale::TryAgain
        );
    }

    fn card(clock: ClockLine) -> CardLine {
        CardLine {
            clock,
            resyncs: 0,
            input_missing: 12,
            lead_frames: Some(144),
            feeds_too_wide: 0,
            waiting_for_card: false,
        }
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
                },
            },
            StreamLine {
                name: "Mic".into(),
                range: range(5, 5),
                state: StreamState::Sending {
                    packets: 1000,
                    peak: 1.0,
                    silent: 2400,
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
    fn a_long_settle_says_why() {
        assert_eq!(
            settle_why(true, CardClock::Ptp, Some(17e6)),
            SettleWhy::NoProgram
        );
        assert_eq!(
            settle_why(false, CardClock::Ptp, Some(17e6)),
            SettleWhy::Unsteady {
                jitter_ns: Some(17e6)
            }
        );
        assert_eq!(
            settle_why(false, CardClock::Stream, Some(17e6)),
            SettleWhy::Unsteady { jitter_ns: None }
        );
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
            why: SettleWhy::Unsteady {
                jitter_ns: Some(17.2e6),
            },
        }
        .to_string();
        assert!(noisy.contains("too unsteady"), "{noisy}");
        assert!(noisy.contains("PTP jitter 17.2 ms"), "{noisy}");
        let stream = ClockLine::SettlingLong {
            clock: CardClock::Stream,
            seconds: 11,
            why: SettleWhy::Unsteady { jitter_ns: None },
        }
        .to_string();
        assert!(
            stream.contains("too unsteady") && !stream.contains("jitter"),
            "{stream}"
        );
    }

    #[test]
    fn settling_is_counted_from_the_clock_the_card_settles_on() {
        let s = 1_000_000_000;
        let mut timer = SettleTimer::default();
        assert_eq!(timer.settling_for(false, CardClock::Waiting, 0), None);
        assert_eq!(timer.settling_for(true, CardClock::Stream, 5 * s), Some(0));
        assert_eq!(
            timer.settling_for(true, CardClock::Stream, 7 * s),
            Some(2 * s)
        );
        // PTP takes over while the card settles on the stream: a new start.
        assert_eq!(timer.settling_for(true, CardClock::Ptp, 8 * s), Some(0));
        assert_eq!(
            timer.settling_for(true, CardClock::Ptp, 19 * s),
            Some(11 * s)
        );
        // Settled, then settling again on the same clock: a new start too.
        assert_eq!(timer.settling_for(false, CardClock::Ptp, 20 * s), None);
        assert_eq!(timer.settling_for(true, CardClock::Ptp, 30 * s), Some(0));
    }

    #[test]
    fn a_long_settle_with_low_jitter_is_not_called_unsteady_jitter() {
        // Seen live: a grandmaster that had just started, PTP jitter not
        // yet measured (0.0) or tens of microseconds.
        let low = ClockLine::SettlingLong {
            clock: CardClock::Ptp,
            seconds: 10,
            why: SettleWhy::Unsteady {
                jitter_ns: Some(0.0),
            },
        }
        .to_string();
        assert!(!low.contains("too unsteady"), "{low}");
        assert!(low.contains("no PTP jitter reading yet"), "{low}");
        assert!(!low.contains("0.00 ms"), "{low}");
        let measured = ClockLine::SettlingLong {
            clock: CardClock::Ptp,
            seconds: 10,
            why: SettleWhy::Unsteady {
                jitter_ns: Some(50_000.0),
            },
        }
        .to_string();
        assert!(
            measured.contains("PTP jitter is low (0.05 ms)"),
            "{measured}"
        );
    }

    #[test]
    fn a_late_ptp_lock_takes_the_clock_only_once_steady_for_the_hold() {
        let ms = 1_000_000;
        let mut late = LatePtp::default();
        // No lock: nothing to say.
        assert_eq!(late.judge(false, 0.0, 0), LateLock::Wait);
        // Locked and steady, but not yet for the hold.
        assert_eq!(late.judge(true, 50_000.0, 100 * ms), LateLock::Wait);
        assert_eq!(
            late.judge(true, 50_000.0, 100 * ms + STEADY_HOLD_NS - 1),
            LateLock::Wait
        );
        assert_eq!(
            late.judge(true, 50_000.0, 100 * ms + STEADY_HOLD_NS),
            LateLock::Take
        );
    }

    #[test]
    fn a_noisy_late_ptp_lock_is_told_once_and_does_not_take_the_clock() {
        let s = 1_000_000_000;
        let mut late = LatePtp::default();
        assert_eq!(
            late.judge(true, 15e6, 0),
            LateLock::TooNoisy { jitter_ns: 15e6 }
        );
        for t in 1..30 {
            assert_eq!(late.judge(true, 15e6, t * s), LateLock::Wait);
        }
        // Exactly at the threshold is not noisy (as the library judges).
        assert_eq!(late.judge(true, NOISY_JITTER_NS, 30 * s), LateLock::Wait);
        assert_eq!(
            late.judge(true, NOISY_JITTER_NS, 30 * s + STEADY_HOLD_NS),
            LateLock::Take
        );
    }

    #[test]
    fn a_late_ptp_lock_flickering_round_the_threshold_does_not_take_the_clock() {
        let ms = 1_000_000;
        let mut late = LatePtp::default();
        let mut t = 0;
        let mut told = 0;
        // Steady for just under the hold, then one noisy reading, again and again.
        for _ in 0..20 {
            for _ in 0..(STEADY_HOLD_NS / (50 * ms) - 1) {
                assert_eq!(late.judge(true, 0.9e6, t), LateLock::Wait);
                t += 50 * ms;
            }
            if let LateLock::TooNoisy { .. } = late.judge(true, 1.1e6, t) {
                told += 1;
            }
            t += 50 * ms;
        }
        assert_eq!(told, 1, "told once, not on every flicker");
        // A lost lock starts the hold again too.
        let mut late = LatePtp::default();
        assert_eq!(late.judge(true, 0.1e6, 0), LateLock::Wait);
        assert_eq!(late.judge(false, 0.0, STEADY_HOLD_NS / 2), LateLock::Wait);
        assert_eq!(late.judge(true, 0.1e6, STEADY_HOLD_NS), LateLock::Wait);
        assert_eq!(late.judge(true, 0.1e6, 2 * STEADY_HOLD_NS), LateLock::Take);
    }

    #[test]
    fn the_unsteady_late_lock_says_its_jitter_and_the_clock_kept() {
        let text = late_lock_too_noisy(15.3e6, CardClock::Mac);
        assert!(text.contains("PTP jitter 15.3 ms"), "{text}");
        assert!(text.contains("this Mac's clock"), "{text}");
    }

    #[test]
    fn a_card_is_idle_when_its_latest_zero_timestamp_is_old() {
        let second = 24_000_000.0;
        // Zero timestamps come every 16,384 frames (0.34 s) while a program
        // runs IO; none for over a second means none is.
        assert!(!card_idle(1_000, 1_000 + 8_000_000, second));
        assert!(!card_idle(1_000, 1_000 + 24_000_000, second));
        assert!(card_idle(1_000, 1_000 + 24_000_001, second));
        // Never stamped at all.
        assert!(card_idle(0, 5_000_000_000, second));
        // A card that moves its clock with no program stamps every period
        // from a thread waking every quarter period: at most about 1.25
        // periods (0.43 s) old with no IO started, with room for a late
        // wake, and about 2.25 periods (0.77 s) with IO started but Core
        // Audio not asking.
        assert!(!card_idle(1_000, 1_000 + 10_240_000 + 8_000_000, second));
        assert!(!card_idle(1_000, 1_000 + 18_432_000, second));
        // A stamp a little in the future (read in another order) is fresh.
        assert!(!card_idle(1_000 + 100, 1_000, second));
    }

    #[test]
    fn a_noisy_lock_is_judged_as_the_library_judges_it() {
        assert_eq!(
            choose_timing(false, true, true, NOISY_JITTER_NS),
            Timing::Ptp
        );
        assert!(!noisy(NOISY_JITTER_NS));
        assert!(matches!(
            choose_timing(false, true, true, NOISY_JITTER_NS + 1.0),
            Timing::Stream {
                why: Why::NoisyLock { .. }
            }
        ));
        assert!(noisy(NOISY_JITTER_NS + 1.0));
    }

    #[test]
    fn every_reason_for_silence_has_words() {
        for silence in [
            Silence::NotFound,
            Silence::Rate(44_100),
            Silence::OtherDomain { stream: 1, ours: 0 },
            Silence::OffClock {
                why: Why::NoisyLock { jitter_ns: 2e6 },
            },
            Silence::MacClock,
            Silence::SecondStreamClock,
            Silence::ClockSettling,
            Silence::Stopped,
            Silence::Failed("address in use".into()),
        ] {
            assert!(!silence.to_string().is_empty());
        }
        assert!(Silence::Rate(44_100).to_string().contains("44100"));
        assert!(Silence::Failed("address in use".into())
            .to_string()
            .contains("address in use"));
    }
}
