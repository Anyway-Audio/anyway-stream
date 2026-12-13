// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What `paradiso card` says, and the decisions behind its words: whether
//! a stream may be heard on the card, what to do when the card changed
//! under the command, and the status line printed each second. Pure: no
//! card, no network, so it is built and tested on every system.
use std::fmt;

use paradiso_card_bridge::main_thread::Told;
use paradiso_card_bridge::rules::*;

use crate::mapping::Range;

/// What is printed for each thing the main thread tells, as it tells it.
pub fn told_words(told: &Told) -> String {
    match told {
        Told::Silent {
            name,
            found: Some(stream),
            range,
            silence,
        } => format!(
            "\"{name}\" (found {stream}) is silent on inputs {}: {}.",
            Range::from(*range),
            silence_words(silence)
        ),
        Told::Silent {
            name,
            found: None,
            range,
            silence,
        } => format!(
            "\"{name}\" is silent on inputs {}: {}.",
            Range::from(*range),
            silence_words(silence)
        ),
        Told::LateLockTooNoisy { jitter_ns, kept } => late_lock_too_noisy(*jitter_ns, *kept),
        Told::TookPtp {
            grandmaster,
            has_sends,
        } => format!(
            "The clock is now PTP (grandmaster {grandmaster}); the card settles on it and the \
             streams are joined again{}.",
            if *has_sends {
                "; the sends are withdrawn and announced again with the PTP clock"
            } else {
                ""
            }
        ),
        Told::SendsNotBack => "The old sends did not come back from the card's thread within 2 s; \
             the new ones are opened anyway (the card's thread lets go of the old ones \
             before it starts the new)."
            .to_string(),
        Told::SendsReopened => {
            "The sends are announced again, with the PTP clock in their descriptions.".to_string()
        }
        Told::SendsOnNoisyLock { jitter_ns } => noisy_sends_words(*jitter_ns),
        Told::ReopenFailed { error, wait_ns } => format!(
            "The sends could not be opened again under PTP: {error}. Trying again in \
             {} s; the receives carry on.",
            wait_ns / 1_000_000_000
        ),
        Told::Receiving {
            stream,
            range,
            as_clock,
        } => format!(
            "Receiving {stream} onto inputs {}{}",
            Range::from(*range),
            if *as_clock {
                "; the card will follow its own clock once it settles"
            } else {
                ""
            }
        ),
        Told::PacketsAgain { name } => format!("\"{name}\": packets are arriving again."),
        Told::FollowsStream { name } => format!("The card follows the clock of \"{name}\"."),
    }
}

/// What to say when the sends are timed by a PTP lock noisier than
/// receives accept.
pub fn noisy_sends_note(jitter_ns: f64) -> Option<String> {
    noisy(jitter_ns).then(|| noisy_sends_words(jitter_ns))
}

fn noisy_sends_words(jitter_ns: f64) -> String {
    format!(
        "The PTP lock is noisy (jitter {:.1} ms, over the 1 ms receivers accept): the sends \
         are timed by it all the same, and receivers may time them by their packets instead.",
        jitter_ns / 1e6
    )
}

/// What is printed, once, for [`LateLock::TooNoisy`].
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
        Silence::Channels { stream, range } => format!(
            "the stream has {stream} channel{}, its range {range}; it is not squeezed in or cut",
            if *stream == 1 { "" } else { "s" }
        ),
        Silence::Rate(rate) => format!("the stream runs at {rate} Hz; the card at {CARD_RATE} Hz"),
        Silence::OtherDomain { stream, ours } => format!(
            "the stream names PTP domain {stream}; the card follows domain {ours}"
        ),
        Silence::OffClock { why } => format!(
            "it would be timed by its own packets ({}) while the card follows PTP; that needs resampling",
            crate::why_words(why)
        ),
        Silence::MacClock => "the card runs on this Mac's clock (--free-run), which no received stream is timed by".to_string(),
        Silence::SecondStreamClock => "another stream's own clock times the card; a second one would need resampling".to_string(),
        Silence::ClockSettling => "its clock is settling; the card will follow it".to_string(),
        Silence::Stopped => "its packets stopped; it is joined again when it returns".to_string(),
        Silence::Failed(error) => format!("could not join it: {error}"),
    }
}

/// Why the command stopped while running, in words for the terminal.
pub fn stopped_words(stopped: &Stopped) -> String {
    match stopped {
        Stopped::Busy(pid) => {
            format!("Another program (process {pid}) took the Paradiso sound card; stopped.")
        }
        Stopped::Resized { now, needs } => format!(
            "The Paradiso sound card was resized under this command to {} in, {} out; \
             the mapping needs at least {} in, {} out. Stopped.",
            now.0, now.1, needs.0, needs.1
        ),
        Stopped::Failed => "A thread of the card's bridge failed; the card is released.".into(),
    }
}

/// What the card's clock follows, in words.
fn clock_words(clock: CardClock) -> &'static str {
    match clock {
        CardClock::Waiting => "no clock yet",
        CardClock::Ptp => "PTP",
        CardClock::Mac => "this Mac's clock",
        CardClock::Stream => "a stream's own clock",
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
            StreamState::Silent(why) => ("in", format!("silent: {}", silence_words(why))),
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
    use paradiso::receive_session::{Timing, Why};

    fn range(first: u32, last: u32) -> Range {
        Range { first, last }
    }

    #[test]
    fn everything_told_has_the_words_the_command_printed() {
        use paradiso::proto::pcm::Encoding;
        use paradiso::proto::sdp::{RefClock, StreamInfo};
        use paradiso_card_bridge::Span;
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
                Told::Silent {
                    name: "A".into(),
                    found: Some(stream.clone()),
                    range: span,
                    silence: Silence::NotFound,
                },
                format!("\"A\" (found {stream}) is silent on inputs 3-4: not on the network yet."),
            ),
            (
                Told::Silent {
                    name: "A".into(),
                    found: None,
                    range: Span { first: 5, size: 1 },
                    silence: Silence::Stopped,
                },
                "\"A\" is silent on inputs 5: its packets stopped; it is joined again when it \
                 returns."
                    .to_string(),
            ),
            (
                Told::LateLockTooNoisy {
                    jitter_ns: 2_500_000.0,
                    kept: CardClock::Stream,
                },
                "A PTP master was heard, but its lock is too unsteady to follow (PTP jitter 2.5 ms; \
                 a wired network gives well under 1 ms): the card stays on a stream's own clock."
                    .to_string(),
            ),
            (
                Told::TookPtp {
                    grandmaster: "xx-xx-xx-FF-FE-xx-xx-xx".into(),
                    has_sends: true,
                },
                "The clock is now PTP (grandmaster xx-xx-xx-FF-FE-xx-xx-xx); the card settles on \
                 it and the streams are joined again; the sends are withdrawn and announced again \
                 with the PTP clock."
                    .to_string(),
            ),
            (
                Told::TookPtp {
                    grandmaster: "xx-xx-xx-FF-FE-xx-xx-xx".into(),
                    has_sends: false,
                },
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
                Told::SendsOnNoisyLock {
                    jitter_ns: 1_500_000.0,
                },
                "The PTP lock is noisy (jitter 1.5 ms, over the 1 ms receivers accept): the sends \
                 are timed by it all the same, and receivers may time them by their packets \
                 instead."
                    .to_string(),
            ),
            (
                Told::ReopenFailed {
                    error: "no route to the group".into(),
                    wait_ns: 4_000_000_000,
                },
                "The sends could not be opened again under PTP: no route to the group. Trying \
                 again in 4 s; the receives carry on."
                    .to_string(),
            ),
            (
                Told::Receiving {
                    stream: stream.clone(),
                    range: span,
                    as_clock: false,
                },
                format!("Receiving {stream} onto inputs 3-4"),
            ),
            (
                Told::Receiving {
                    stream: stream.clone(),
                    range: span,
                    as_clock: true,
                },
                format!(
                    "Receiving {stream} onto inputs 3-4; the card will follow its own clock once \
                     it settles"
                ),
            ),
            (
                Told::PacketsAgain { name: "A".into() },
                "\"A\": packets are arriving again.".to_string(),
            ),
            (
                Told::FollowsStream { name: "A".into() },
                "The card follows the clock of \"A\".".to_string(),
            ),
        ];
        for (told, want) in cases {
            assert_eq!(told_words(&told), want, "{told:?}");
        }
        // The note at the start is the same words, for a noisy lock only.
        assert_eq!(
            noisy_sends_note(1_500_000.0),
            Some(told_words(&Told::SendsOnNoisyLock {
                jitter_ns: 1_500_000.0
            }))
        );
        assert_eq!(noisy_sends_note(1_000_000.0), None);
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
        let text = silence_words(&Silence::Channels {
            stream: 8,
            range: 2,
        });
        assert!(text.contains('8') && text.contains('2'), "{text}");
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
        assert!(
            silence_words(&why).contains("names no PTP clock"),
            "{why:?}"
        );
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
        let text = stopped_words(&stopped);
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
        assert!(stopped_words(&Stopped::Busy(4242)).contains("4242"));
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
    fn the_unsteady_late_lock_says_its_jitter_and_the_clock_kept() {
        let text = late_lock_too_noisy(15.3e6, CardClock::Mac);
        assert!(text.contains("PTP jitter 15.3 ms"), "{text}");
        assert!(text.contains("this Mac's clock"), "{text}");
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
            assert!(!silence_words(&silence).is_empty());
        }
        assert!(silence_words(&Silence::Rate(44_100)).contains("44100"));
        assert!(silence_words(&Silence::Failed("address in use".into())).contains("address in use"));
    }
}
