// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The decisions behind what the card bridge does: which clock the card
//! follows, whether a received stream may be heard on the card, what to do
//! when the card changed under the program that owns it. Pure: no card, no
//! network, so it is built and tested on every system. The words that tell a
//! person about them belong to the program that talks to one.

use anyway_stream::clock::MediaClock;
use anyway_stream::proto::sdp::RefClock;
use anyway_stream::receive_session::{choose_timing, Timing, Why};
use anyway_stream::send_session::{frames_for_packet_time, SEND_RATES};

use crate::line::Reattached;
use crate::state::BridgeError;

/// The rate a card runs at unless it is asked for another
/// ([`CardFormat::DEFAULT`], [`CardHost::rate`](crate::CardHost::rate)),
/// and the only one the Mac's card runs at for now.
pub const CARD_RATE: u32 = 48_000;

/// The rate the card and every stream on it run at, and the packet the
/// sends are cut in: one format for the whole bridge, since every feed
/// and send is the card's own frames, one for one, with nothing converted
/// between them. [`CardFormat::DEFAULT`] is 48 kHz in 1 ms packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardFormat {
    rate: u32,
    packet_frames: u32,
}

impl Default for CardFormat {
    fn default() -> CardFormat {
        CardFormat::DEFAULT
    }
}

impl CardFormat {
    /// 48 kHz in 1 ms (48-frame) packets.
    pub const DEFAULT: CardFormat = CardFormat {
        rate: CARD_RATE,
        packet_frames: 48,
    };

    /// The packet times a bridge sends in, in µs: as `anyway send`
    /// sends, but for 4 ms. The bridge's passes follow its first send's
    /// packets, and a pass 4 ms after the last would come later than a
    /// card's inputs are written ahead of it.
    pub const PACKET_TIMES_US: [u32; 4] = [125, 250, 333, 1000];

    /// `rate` (one of the rates a stream is sent at: 44.1, 48, 88.2, 96,
    /// 176.4 or 192 kHz) in packets of `packet_time_us` (one of
    /// [`CardFormat::PACKET_TIMES_US`]; as AES67 counts it, so "1000" at
    /// 44.1 kHz is 48 frames), or [`BridgeError::Spec`] saying why not.
    pub fn new(rate: u32, packet_time_us: u32) -> Result<CardFormat, BridgeError> {
        if !SEND_RATES.contains(&rate) {
            return Err(BridgeError::Spec(format!(
                "a card at {rate} Hz: the rates a bridge runs at are 44100, 48000, 88200, \
                 96000, 176400 and 192000 Hz"
            )));
        }
        let packet_frames = frames_for_packet_time(rate, packet_time_us)
            .filter(|_| CardFormat::PACKET_TIMES_US.contains(&packet_time_us))
            .ok_or_else(|| {
                BridgeError::Spec(format!(
                    "a packet time of {packet_time_us} µs: a bridge sends in packets of 125, \
                     250, 333 or 1000 µs"
                ))
            })?;
        Ok(CardFormat {
            rate,
            packet_frames,
        })
    }

    /// The rate, in Hz.
    pub fn rate(self) -> u32 {
        self.rate
    }

    /// A send's packet, in frames.
    pub fn packet_frames(self) -> u32 {
        self.packet_frames
    }

    /// A send's packet, in nanoseconds (rounded down).
    pub fn packet_ns(self) -> i64 {
        self.packet_frames as i64 * 1_000_000_000 / self.rate as i64
    }

    /// Frames in `ms` milliseconds, rounded.
    pub fn frames_in_ms(self, ms: f64) -> u32 {
        (ms * self.rate as f64 / 1000.0).round() as u32
    }

    /// The room, in frames, the engine keeps between what the card does
    /// and what it writes or cuts: two packets, and never less than 2 ms
    /// (96 frames at 48 kHz in 1 ms packets, as always), so that shorter
    /// packets do not shrink it below a pass's lateness.
    pub(crate) fn margin_frames(self) -> u32 {
        (2 * self.packet_frames).max(self.rate.div_ceil(500))
    }

    /// How many frames of the card's output the engine keeps for its sends.
    /// A send further behind than 100 ms skips to the present (the
    /// library's limit on how late a packet leaves), so what is older than
    /// that is never cut: 100 ms, a packet and the margin it is cut behind
    /// ([`CardFormat::margin_frames`]), and the largest `block` read at
    /// once. Never less than 9,600, 200 ms at 48 kHz.
    pub(crate) fn history_frames(self, block: usize) -> usize {
        let behind = self.rate.div_ceil(10) + self.packet_frames + self.margin_frames();
        (behind as usize + block).max(9_600)
    }

    /// The media clock the card's line counts in: frames since the PTP
    /// epoch at the card's rate.
    pub(crate) fn media(self) -> MediaClock {
        MediaClock {
            sample_rate: self.rate,
            offset: 0,
        }
    }
}

/// A PTP lock with more jitter than this is too noisy to time a received
/// stream by: the threshold the library's `choose_timing` applies (a test
/// holds the two together). A host asks [`SettleWhy::too_noisy`] and
/// `Bridge::noisy_ptp_jitter_ns`.
pub(crate) const NOISY_JITTER_NS: f64 = 1_000_000.0;

/// Whether a PTP lock with this jitter is too noisy, as the library judges.
pub(crate) fn noisy(jitter_ns: f64) -> bool {
    jitter_ns > NOISY_JITTER_NS
}

/// The jitter, if a PTP lock with it is too noisy ([`noisy`]).
pub(crate) fn noisy_jitter(jitter_ns: f64) -> Option<f64> {
    noisy(jitter_ns).then_some(jitter_ns)
}

/// How long a PTP lock heard after the start must stay locked and steady
/// (not [`noisy`]) before it takes the card's clock, so a lock flickering
/// round the threshold does not take it and lose it again.
pub(crate) const STEADY_HOLD_NS: i64 = 3_000_000_000;

/// What to do about a PTP lock heard after the start, while the card is on
/// another clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LateLock {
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
pub(crate) struct LatePtp {
    steady_since: Option<i64>,
    told_noisy: bool,
}

impl LatePtp {
    /// `locked`: the service gives a model; `jitter_ns`: its jitter now.
    pub(crate) fn judge(&mut self, locked: bool, jitter_ns: f64, now_ns: i64) -> LateLock {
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
/// runs. (The Mac's card reads its health by it; other systems' cards say
/// whether they are idle their own way.)
#[cfg(any(target_os = "macos", test))]
pub(crate) fn card_idle(zero_ticks: u64, now_ticks: u64, ticks_per_second: f64) -> bool {
    zero_ticks == 0 || now_ticks.saturating_sub(zero_ticks) as f64 > ticks_per_second
}

/// Why the card has been settling for long.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum SettleWhy {
    /// The card's clock is not moving: on a plug-in without the idle
    /// ticker, no program is using it (its latest zero timestamp is more
    /// than a second old).
    NoProgram,
    /// The clock it follows moves about too much to settle on; the PTP
    /// jitter when that clock is PTP.
    #[non_exhaustive]
    Unsteady {
        /// The PTP jitter, in nanoseconds, when the clock is PTP.
        jitter_ns: Option<f64>,
    },
}

impl SettleWhy {
    /// Whether the clock is PTP with a jitter reading over the 1 ms
    /// receivers accept (the threshold the library times receives by): the
    /// clock is too unsteady to follow, rather than not settled yet.
    pub fn too_noisy(&self) -> bool {
        matches!(self, SettleWhy::Unsteady { jitter_ns: Some(jitter), .. } if noisy(*jitter))
    }
}

/// The reason, from what the command can tell: whether the card is idle,
/// what it follows, and the PTP jitter if there is a service.
pub(crate) fn settle_why(
    card_idle: bool,
    clock: CardClock,
    ptp_jitter_ns: Option<f64>,
) -> SettleWhy {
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
pub(crate) struct SettleTimer {
    since: Option<(i64, CardClock)>,
}

impl SettleTimer {
    /// Nanoseconds the card has been settling on clock at now (local
    /// nanoseconds), or None when it is not settling.
    pub(crate) fn settling_for(
        &mut self,
        settling: bool,
        clock: CardClock,
        now: i64,
    ) -> Option<i64> {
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
#[non_exhaustive]
pub enum CardClock {
    /// Nothing yet (no PTP lock and no sends): the card runs on this Mac's
    /// clock until the first receive's own clock has settled.
    Waiting,
    /// The PTP service, locked.
    Ptp,
    /// This Mac's own clock.
    Mac,
    /// A received stream's own clock.
    Stream,
}

/// What a stream on the network offers, as far as hearing it goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub(crate) channels: u16,
    pub(crate) sample_rate: u32,
    /// The PTP domain the stream names, when it names one.
    pub(crate) ptp_domain: Option<u8>,
}

impl Offer {
    pub(crate) fn new(channels: u16, sample_rate: u32, ref_clock: &RefClock) -> Offer {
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
pub(crate) fn names_our_ptp(ref_clock: &RefClock, domain: u8) -> bool {
    match ref_clock {
        RefClock::Ptp { domain: named, .. } => *named == domain,
        RefClock::PtpTraceable => true,
        _ => false,
    }
}

/// What the library will time a stream by if it is started now: its own
/// decision ([`choose_timing`]) on what the session will be given.
pub(crate) fn predict_timing(
    stream_clock: bool,
    ref_clock: &RefClock,
    domain: u8,
    locked: bool,
    jitter_ns: f64,
) -> Timing {
    let ours = names_our_ptp(ref_clock, domain);
    choose_timing(stream_clock, ours, ours && locked, jitter_ns)
}

/// What the bridge does with a stream at another rate than the card's
/// ([`BridgeConfig::rate_mismatch`](crate::BridgeConfig::rate_mismatch)).
/// The bridge converts no rate under either.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RateMismatch {
    /// The card keeps its rate: a stream at another rate is silent, with
    /// both rates said ([`Silence::Rate`]).
    #[default]
    Keep,
    /// Move the card to the first hearable stream's rate, unless it is
    /// sending; keep it, with the reason, when it cannot
    /// ([`MatchRefusal`]). The rate is chosen once a run: by the first
    /// feed the card's clock could carry, whatever its rate.
    Match,
}

/// Why the card was not moved to a stream's rate under
/// [`RateMismatch::Match`]: the stream is silent
/// ([`Silence::Rate`], its `refused`), and the card keeps its rate.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MatchRefusal {
    /// The card does not run at that rate: it refused it
    /// ([`CardHost::set_rate`](crate::CardHost::set_rate); the Mac's card
    /// runs at 48 kHz only), or does not offer it
    /// ([`CardHost::offers`](crate::CardHost::offers)), or no packet of the
    /// sends' time holds a whole number of its frames.
    NotOffered,
    /// The card's rate was already chosen for the run.
    #[non_exhaustive]
    Fixed {
        /// The rate chosen, in Hz.
        rate: u32,
        /// The feed whose stream chose it (heard at it, or moved to it);
        /// none when it was kept because a match was refused.
        by: Option<String>,
    },
    /// The card is sending: match never moves a card that has a send
    /// (added and not removed, whether or not it has sent yet), since
    /// receivers elsewhere may be fixed at its rate.
    #[non_exhaustive]
    Sends {
        /// The names of the sends that hold the rate.
        names: Vec<String>,
    },
    /// Other programs use the sound server's shared graph (a PipeWire
    /// card), and moving it was not forced.
    #[non_exhaustive]
    SharedGraph {
        /// The programs (or nodes) running, as the server names them.
        running: Vec<String>,
    },
    /// The sound server's own settings force a rate (PipeWire's
    /// `clock.force-rate`).
    #[non_exhaustive]
    ForcedByUser {
        /// The rate they force, in Hz.
        rate: u32,
    },
    /// The move was asked of the sound server, which did not take it in
    /// time.
    #[non_exhaustive]
    NotTaken {
        /// The rate the server's graph stayed at, in Hz.
        graph: u32,
    },
    /// The card could not be moved, in its (or its sound server's) words:
    /// [`CardHost::set_rate`](crate::CardHost::set_rate) failed other than
    /// by refusing the rate (a node that could not be made again, say),
    /// or the survey of its sound server could not be made
    /// ([`CardHost::may_move`](crate::CardHost::may_move)).
    #[non_exhaustive]
    Failed {
        /// What went wrong.
        words: String,
    },
}

/// The refusals a host's sound server gives, for a host (or a command)
/// that surveys the server itself before it moves a rate.
impl MatchRefusal {
    /// [`MatchRefusal::SharedGraph`]: other programs, named as the
    /// server names them, use the server's graph.
    pub fn shared_graph(running: Vec<String>) -> MatchRefusal {
        MatchRefusal::SharedGraph { running }
    }

    /// [`MatchRefusal::ForcedByUser`]: the server's own settings force
    /// `rate` Hz.
    pub fn forced_by_user(rate: u32) -> MatchRefusal {
        MatchRefusal::ForcedByUser { rate }
    }

    /// [`MatchRefusal::Failed`]: the card could not be moved, for `words`.
    pub fn failed(words: impl Into<String>) -> MatchRefusal {
        MatchRefusal::Failed {
            words: words.into(),
        }
    }

    /// [`MatchRefusal::NotTaken`]: the server's graph stayed at `graph`
    /// Hz.
    pub fn not_taken(graph: u32) -> MatchRefusal {
        MatchRefusal::NotTaken { graph }
    }
}

/// What [`may_hear`] may do about a stream at another rate than the
/// card's.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RateChoice {
    /// [`RateMismatch::Keep`]: silent, no match asked.
    Keep,
    /// [`RateMismatch::Match`], the card's rate not yet chosen: ask to
    /// move it.
    Open,
    /// [`RateMismatch::Match`], refused for this reason: silent with it.
    Refused(MatchRefusal),
}

/// What to do with a stream that has been found.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Hearing {
    /// Start it and put it on the card.
    Yes,
    /// Start it; once its own clock has settled the card follows it.
    AsClock,
    /// The card's clock is about to change (PTP has locked): ask again then.
    Later,
    /// The card's clock could carry it, at another rate: move the card to
    /// `rate` (under [`RateMismatch::Match`], the rate not yet chosen),
    /// then ask again.
    Match {
        /// The stream's rate, in Hz.
        rate: u32,
    },
    /// Leave its channels silent, for this reason.
    No(Silence),
}

/// May this stream be heard on its channels? Only if it has exactly as
/// many channels as its range, the library would time it by the clock the
/// card follows, and it runs at the card's rate (`card_rate`): anything
/// else would need squeezing, truncating or resampling, which the bridge
/// does not do.
///
/// Asked in that order: the channels, then every clock decision, then the
/// rate, and the rate only of a stream the card's clock could carry. A
/// stream the card's clock cannot carry would not be heard at any rate,
/// and its clock reason is what to change first; nor does match move the
/// card for it. At another rate, `rate` says what may be done:
/// [`Hearing::Match`] while the card's rate is open under match, else
/// silence ([`Silence::Rate`], with the refusal under match).
pub(crate) fn may_hear(
    range_size: u32,
    card_rate: u32,
    offer: Offer,
    domain: u8,
    card: CardClock,
    timing: &Timing,
    rate: &RateChoice,
) -> Hearing {
    if offer.channels as u32 != range_size {
        return Hearing::No(Silence::Channels {
            stream: offer.channels,
            range: range_size,
        });
    }
    match clock_hearing(offer, domain, card, timing) {
        Hearing::Yes | Hearing::AsClock if offer.sample_rate != card_rate => match rate {
            RateChoice::Open => Hearing::Match {
                rate: offer.sample_rate,
            },
            RateChoice::Keep | RateChoice::Refused(_) => Hearing::No(Silence::Rate {
                rate: offer.sample_rate,
                card: card_rate,
                refused: match rate {
                    RateChoice::Refused(why) => Some(why.clone()),
                    _ => None,
                },
            }),
        },
        hearing => hearing,
    }
}

/// The clock decisions of [`may_hear`], before the rate is asked.
fn clock_hearing(offer: Offer, domain: u8, card: CardClock, timing: &Timing) -> Hearing {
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
        // A way of timing a newer library added: not one this bridge knows
        // how to hear.
        (_, other) => Hearing::No(Silence::Failed(format!(
            "timed in a way this bridge does not know ({other:?})"
        ))),
    }
}

/// Why a receive's channels are silent.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Silence {
    /// Not on the network (yet).
    NotFound,
    /// The stream has another channel count than its range.
    #[non_exhaustive]
    Channels {
        /// The stream's channels.
        stream: u16,
        /// The channels of its range.
        range: u32,
    },
    /// Not at the card's rate (the bridge converts no rate).
    #[non_exhaustive]
    Rate {
        /// The stream's rate, in Hz.
        rate: u32,
        /// The card's rate, in Hz.
        card: u32,
        /// Under [`RateMismatch::Match`], why the card was not moved to
        /// the stream's rate; none under [`RateMismatch::Keep`].
        refused: Option<MatchRefusal>,
    },
    /// It names PTP in another domain than the one followed.
    #[non_exhaustive]
    OtherDomain {
        /// The domain the stream names.
        stream: u8,
        /// The domain followed.
        ours: u8,
    },
    /// The library would time it by its own packets while the card follows PTP.
    #[non_exhaustive]
    OffClock {
        /// Why the library would time it so.
        why: Why,
    },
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
    /// Its packets come, but cannot be played by its description: not at the
    /// media clock offset it gives, or not in its format. Its sender came
    /// back on another one, say. It is joined again as soon as the host gives the new
    /// description ([`Bridge::remember_description`](crate::Bridge::remember_description)).
    AwaitingDescription,
}

/// What the command does after the card changed under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AfterStale {
    /// Settle again and carry on.
    CarryOn,
    /// Try again shortly.
    TryAgain,
    Stop(Stopped),
}

/// Why the bridge stopped by itself while running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stopped {
    /// Another program took the card: this process, where the card knew it.
    #[non_exhaustive]
    Busy {
        /// The process that took it, where the card knew it.
        pid: Option<u32>,
    },
    /// The card was resized below what the feeds and sends need.
    #[non_exhaustive]
    Resized {
        /// The card's (inputs, outputs) now.
        now: (usize, usize),
        /// The (inputs, outputs) the feeds and sends need.
        needs: (u32, u32),
    },
    /// A thread of the program failed (the bridge's: its main thread or
    /// its real-time thread panicked); the card is released.
    Failed,
    /// The card was attached again with more channels on a side than the
    /// bridge was started for. (A card already that wide when the bridge
    /// starts is refused at start: `Owned::start` gives
    /// [`BridgeError::Card`](crate::BridgeError::Card).)
    #[non_exhaustive]
    TooWide {
        /// The card's (inputs, outputs) now.
        now: (usize, usize),
        /// The most channels a side the bridge handles.
        most: usize,
    },
}

/// The decision after a reattach, given the highest (input, output)
/// channel the mapping names (0 for a side it does not use) and the most
/// channels a side the engine was built for.
pub(crate) fn after_reattach(reattached: Reattached, needs: (u32, u32), most: usize) -> AfterStale {
    match reattached {
        Reattached::Counts(inputs, outputs) if inputs > most || outputs > most => {
            AfterStale::Stop(Stopped::TooWide {
                now: (inputs, outputs),
                most,
            })
        }
        Reattached::Counts(inputs, outputs)
            if inputs >= needs.0 as usize && outputs >= needs.1 as usize =>
        {
            AfterStale::CarryOn
        }
        Reattached::Counts(inputs, outputs) => AfterStale::Stop(Stopped::Resized {
            now: (inputs, outputs),
            needs,
        }),
        Reattached::Busy(pid) => AfterStale::Stop(Stopped::Busy { pid }),
        Reattached::Unavailable => AfterStale::TryAgain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream::proto::ptp::ClockIdentity;

    const PTP_HERE: Offer = Offer {
        channels: 8,
        sample_rate: 48_000,
        ptp_domain: Some(0),
    };

    fn stream_timed(why: Why) -> Timing {
        Timing::Stream { why }
    }

    /// [`super::may_hear`] under [`RateMismatch::Keep`], as every test
    /// before the policy asked it.
    fn may_hear(
        range_size: u32,
        card_rate: u32,
        offer: Offer,
        domain: u8,
        card: CardClock,
        timing: &Timing,
    ) -> Hearing {
        super::may_hear(
            range_size,
            card_rate,
            offer,
            domain,
            card,
            timing,
            &RateChoice::Keep,
        )
    }

    /// T3: under match, a stream at another rate the card's clock can
    /// carry asks for the card to move while its rate is open, and is
    /// silent with the reason once the rate is fixed.
    #[test]
    fn match_moves_an_open_rate_and_refuses_once_it_is_fixed() {
        let at_96 = Offer {
            sample_rate: 96_000,
            ..PTP_HERE
        };
        let hear = |offer, choice: &RateChoice| {
            super::may_hear(8, 48_000, offer, 0, CardClock::Ptp, &Timing::Ptp, choice)
        };
        assert_eq!(
            hear(at_96, &RateChoice::Open),
            Hearing::Match { rate: 96_000 }
        );
        let fixed = MatchRefusal::Fixed {
            rate: 48_000,
            by: Some("Other".into()),
        };
        assert_eq!(
            hear(at_96, &RateChoice::Refused(fixed.clone())),
            Hearing::No(Silence::Rate {
                rate: 96_000,
                card: 48_000,
                refused: Some(fixed.clone()),
            })
        );
        // A stream at the card's rate is heard, open or fixed.
        assert_eq!(hear(PTP_HERE, &RateChoice::Open), Hearing::Yes);
        assert_eq!(hear(PTP_HERE, &RateChoice::Refused(fixed)), Hearing::Yes);
        // Under keep: silent, with no refusal (match was not asked).
        assert_eq!(
            hear(at_96, &RateChoice::Keep),
            Hearing::No(Silence::Rate {
                rate: 96_000,
                card: 48_000,
                refused: None,
            })
        );
        // A clock reason still comes first: match never moves the card for
        // a stream its clock could not carry.
        assert_eq!(
            super::may_hear(
                8,
                48_000,
                at_96,
                0,
                CardClock::Mac,
                &stream_timed(Why::NoLock),
                &RateChoice::Open
            ),
            Hearing::No(Silence::MacClock)
        );
    }

    /// T4: a stream that is to time the card (`AsClock`) at another rate:
    /// silent under keep, moves an open rate under match, and silent with
    /// the reason once the rate is fixed.
    #[test]
    fn a_first_stream_clock_at_another_rate_under_each_value() {
        let at_44 = Offer {
            sample_rate: 44_100,
            ..PTP_HERE
        };
        let hear = |choice: &RateChoice| {
            super::may_hear(
                8,
                48_000,
                at_44,
                0,
                CardClock::Waiting,
                &stream_timed(Why::NoLock),
                choice,
            )
        };
        assert_eq!(
            hear(&RateChoice::Keep),
            Hearing::No(Silence::Rate {
                rate: 44_100,
                card: 48_000,
                refused: None,
            })
        );
        assert_eq!(hear(&RateChoice::Open), Hearing::Match { rate: 44_100 });
        let fixed = MatchRefusal::NotOffered;
        assert_eq!(
            hear(&RateChoice::Refused(fixed.clone())),
            Hearing::No(Silence::Rate {
                rate: 44_100,
                card: 48_000,
                refused: Some(fixed),
            })
        );
        // At the card's rate it times the card, whatever the value.
        for choice in [RateChoice::Keep, RateChoice::Open] {
            assert_eq!(
                super::may_hear(
                    8,
                    48_000,
                    PTP_HERE,
                    0,
                    CardClock::Waiting,
                    &stream_timed(Why::NoLock),
                    &choice,
                ),
                Hearing::AsClock
            );
        }
    }

    #[test]
    fn a_settle_is_too_noisy_and_a_ptp_jitter_noisy_only_past_the_threshold() {
        let unsteady = |jitter_ns| SettleWhy::Unsteady { jitter_ns };
        assert!(unsteady(Some(NOISY_JITTER_NS + 1.0)).too_noisy());
        assert!(!unsteady(Some(NOISY_JITTER_NS)).too_noisy());
        assert!(!unsteady(Some(0.0)).too_noisy());
        assert!(!unsteady(None).too_noisy());
        assert!(!SettleWhy::NoProgram.too_noisy());
        assert_eq!(noisy_jitter(1_500_000.0), Some(1_500_000.0));
        assert_eq!(noisy_jitter(NOISY_JITTER_NS), None);
        assert_eq!(noisy_jitter(0.0), None);
    }

    #[test]
    fn a_stream_on_the_cards_ptp_clock_is_heard() {
        assert_eq!(
            may_hear(8, 48_000, PTP_HERE, 0, CardClock::Ptp, &Timing::Ptp),
            Hearing::Yes
        );
    }

    #[test]
    fn a_stream_at_another_rate_is_silent() {
        let offer = Offer {
            sample_rate: 96_000,
            ..PTP_HERE
        };
        assert_eq!(
            may_hear(8, 48_000, offer, 0, CardClock::Ptp, &Timing::Ptp),
            Hearing::No(Silence::Rate {
                rate: 96_000,
                card: 48_000,
                refused: None,
            })
        );
    }

    /// T1: every clock decision comes before the rate, so a stream the
    /// card's clock could not carry says the clock reason (what to change
    /// first), whatever its rate.
    #[test]
    fn a_clock_reason_comes_before_the_rate() {
        let at = |rate, domain| Offer {
            sample_rate: rate,
            ptp_domain: domain,
            ..PTP_HERE
        };
        // Off the card's PTP clock, at another rate.
        assert_eq!(
            may_hear(
                8,
                48_000,
                at(44_100, None),
                0,
                CardClock::Ptp,
                &stream_timed(Why::NoPtpNamed)
            ),
            Hearing::No(Silence::OffClock {
                why: Why::NoPtpNamed
            })
        );
        // On this Mac's clock, at another rate.
        assert_eq!(
            may_hear(
                8,
                48_000,
                at(96_000, Some(0)),
                0,
                CardClock::Mac,
                &stream_timed(Why::NoLock)
            ),
            Hearing::No(Silence::MacClock)
        );
        // PTP in another domain, at another rate.
        assert_eq!(
            may_hear(
                8,
                48_000,
                at(96_000, Some(3)),
                0,
                CardClock::Ptp,
                &Timing::Ptp
            ),
            Hearing::No(Silence::OtherDomain { stream: 3, ours: 0 })
        );
        // A second stream-timed stream, at another rate.
        assert_eq!(
            may_hear(
                8,
                48_000,
                at(88_200, Some(0)),
                0,
                CardClock::Stream,
                &stream_timed(Why::NoLock)
            ),
            Hearing::No(Silence::SecondStreamClock)
        );
        // PTP has just locked: wait for it, then judge the rate.
        for card in [CardClock::Waiting, CardClock::Stream] {
            assert_eq!(
                may_hear(8, 48_000, at(44_100, Some(0)), 0, card, &Timing::Ptp),
                Hearing::Later
            );
        }
        // The channel count still comes first of all.
        assert_eq!(
            may_hear(2, 48_000, at(44_100, None), 0, CardClock::Mac, &Timing::Ptp),
            Hearing::No(Silence::Channels {
                stream: 8,
                range: 2
            })
        );
    }

    #[test]
    fn a_stream_at_the_cards_own_rate_is_heard_whatever_that_rate() {
        for rate in SEND_RATES {
            let offer = Offer {
                sample_rate: rate,
                ..PTP_HERE
            };
            assert_eq!(
                may_hear(8, rate, offer, 0, CardClock::Ptp, &Timing::Ptp),
                Hearing::Yes
            );
            // And one at 48 kHz is silent on a card at another rate, saying both.
            if rate != 48_000 {
                assert_eq!(
                    may_hear(8, rate, PTP_HERE, 0, CardClock::Ptp, &Timing::Ptp),
                    Hearing::No(Silence::Rate {
                        rate: 48_000,
                        card: rate,
                        refused: None,
                    })
                );
            }
        }
    }

    #[test]
    fn a_card_format_is_a_rate_streams_are_sent_at_in_packets_of_one_ms_or_less() {
        assert_eq!(CardFormat::default(), CardFormat::DEFAULT);
        assert_eq!(CardFormat::new(48_000, 1000), Ok(CardFormat::DEFAULT));
        let f = CardFormat::new(96_000, 1000).unwrap();
        assert_eq!(
            (f.rate(), f.packet_frames(), f.packet_ns()),
            (96_000, 96, 1_000_000)
        );
        let f = CardFormat::new(44_100, 1000).unwrap();
        // AES67's "1 ms" at 44.1 kHz: 48 frames, about 1.088 ms.
        assert_eq!((f.packet_frames(), f.packet_ns()), (48, 1_088_435));
        let f = CardFormat::new(192_000, 125).unwrap();
        assert_eq!((f.packet_frames(), f.packet_ns()), (24, 125_000));
        assert_eq!(CardFormat::new(48_000, 333).unwrap().packet_frames(), 16);
        for (rate, us) in [(32_000, 1000), (48_000, 4000), (96_000, 500), (0, 1000)] {
            assert!(
                matches!(CardFormat::new(rate, us), Err(BridgeError::Spec(_))),
                "{rate} Hz, {us} µs"
            );
        }
        let words = |rate, us| match CardFormat::new(rate, us) {
            Err(BridgeError::Spec(words)) => words,
            other => panic!("{other:?}"),
        };
        assert!(words(32_000, 1000).contains("44100, 48000"));
        assert!(words(48_000, 4000).contains("125, 250, 333 or 1000"));
    }

    #[test]
    fn the_engines_margin_is_two_packets_and_never_under_2_ms() {
        let margin = |rate, us| CardFormat::new(rate, us).unwrap().margin_frames();
        // As it always was at 48 kHz in 1 ms packets.
        assert_eq!(margin(48_000, 1000), 96);
        assert_eq!(margin(96_000, 1000), 192);
        assert_eq!(margin(192_000, 1000), 384);
        // 44.1 kHz's 48-frame packets: two packets (2.18 ms).
        assert_eq!(margin(44_100, 1000), 96);
        // Short packets keep 2 ms.
        assert_eq!(margin(48_000, 125), 96);
        assert_eq!(margin(192_000, 125), 384);
        // 2 ms at 44.1 kHz is 88.2 frames: 89, never under.
        assert_eq!(margin(44_100, 125), 89);
        assert_eq!(CardFormat::new(96_000, 250).unwrap().frames_in_ms(2.5), 240);
    }

    #[test]
    fn with_no_clock_yet_the_first_stream_times_the_card() {
        assert_eq!(
            may_hear(
                8,
                48_000,
                PTP_HERE,
                0,
                CardClock::Waiting,
                &stream_timed(Why::NoLock)
            ),
            Hearing::AsClock
        );
        // PTP-timed while the card is not on PTP: PTP has just locked.
        for card in [CardClock::Waiting, CardClock::Stream] {
            assert_eq!(
                may_hear(8, 48_000, PTP_HERE, 0, card, &Timing::Ptp),
                Hearing::Later
            );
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
            after_reattach(Reattached::Counts(16, 8), (16, 8), 256),
            AfterStale::CarryOn
        );
        assert_eq!(
            after_reattach(Reattached::Counts(64, 64), (16, 0), 256),
            AfterStale::CarryOn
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

    // Moved from the command's tests (card_report.rs), whose words for
    // these stay there.

    #[test]
    fn a_stream_with_another_channel_count_is_silent_whatever_the_clock() {
        for card in [CardClock::Ptp, CardClock::Waiting, CardClock::Mac] {
            let hearing = may_hear(2, 48_000, PTP_HERE, 0, card, &Timing::Ptp);
            assert_eq!(
                hearing,
                Hearing::No(Silence::Channels {
                    stream: 8,
                    range: 2
                })
            );
        }
    }

    #[test]
    fn a_stream_the_library_would_time_otherwise_is_silent_with_the_reason() {
        let offer = Offer {
            ptp_domain: None,
            ..PTP_HERE
        };
        let hearing = may_hear(
            8,
            48_000,
            offer,
            0,
            CardClock::Ptp,
            &stream_timed(Why::NoPtpNamed),
        );
        assert_eq!(
            hearing,
            Hearing::No(Silence::OffClock {
                why: Why::NoPtpNamed
            })
        );
        // PTP in another domain.
        let offer = Offer {
            ptp_domain: Some(3),
            ..PTP_HERE
        };
        assert_eq!(
            may_hear(
                8,
                48_000,
                offer,
                0,
                CardClock::Ptp,
                &stream_timed(Why::NoPtpNamed)
            ),
            Hearing::No(Silence::OtherDomain { stream: 3, ours: 0 })
        );
        // On this Mac's clock nothing received is heard.
        assert_eq!(
            may_hear(
                8,
                48_000,
                PTP_HERE,
                0,
                CardClock::Mac,
                &stream_timed(Why::NoLock)
            ),
            Hearing::No(Silence::MacClock)
        );
        // A second stream-timed stream.
        assert_eq!(
            may_hear(
                8,
                48_000,
                PTP_HERE,
                0,
                CardClock::Stream,
                &stream_timed(Why::NoLock)
            ),
            Hearing::No(Silence::SecondStreamClock)
        );
    }

    #[test]
    fn a_card_resized_under_the_mapping_stops_the_bridge() {
        let after = after_reattach(Reattached::Counts(2, 2), (16, 8), 256);
        assert_eq!(
            after,
            AfterStale::Stop(Stopped::Resized {
                now: (2, 2),
                needs: (16, 8)
            })
        );
        // One side short is enough.
        assert!(matches!(
            after_reattach(Reattached::Counts(16, 4), (16, 8), 256),
            AfterStale::Stop(Stopped::Resized { .. })
        ));
    }

    #[test]
    fn a_card_attached_again_wider_than_the_bridge_handles_stops_it() {
        let after = after_reattach(Reattached::Counts(10, 8), (2, 2), 8);
        let too_wide = Stopped::TooWide {
            now: (10, 8),
            most: 8,
        };
        assert_eq!(after, AfterStale::Stop(too_wide));
        assert_eq!(
            after_reattach(Reattached::Counts(8, 10), (2, 2), 8),
            AfterStale::Stop(Stopped::TooWide {
                now: (8, 10),
                most: 8
            })
        );
        // Wide enough for the needs is not enough: too wide wins.
        assert_eq!(
            after_reattach(Reattached::Counts(10, 8), (10, 8), 8),
            AfterStale::Stop(too_wide)
        );
        // At the most, it carries on.
        assert_eq!(
            after_reattach(Reattached::Counts(8, 8), (2, 2), 8),
            AfterStale::CarryOn
        );
    }

    #[test]
    fn a_card_taken_by_another_program_stops_the_bridge_and_one_away_is_tried_again() {
        let after = after_reattach(Reattached::Busy(Some(4242)), (2, 2), 256);
        assert_eq!(after, AfterStale::Stop(Stopped::Busy { pid: Some(4242) }));
        // A card that cannot name the process stops the bridge all the same,
        // naming none.
        let after = after_reattach(Reattached::Busy(None), (2, 2), 256);
        assert_eq!(after, AfterStale::Stop(Stopped::Busy { pid: None }));
        assert_eq!(
            after_reattach(Reattached::Unavailable, (2, 2), 256),
            AfterStale::TryAgain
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
    }
}
