// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Whose packets a leg of a redundant stream brings, by the address they
//! come from: in front of the [`Merger`], which knows a stream by its SSRC
//! and numbers only, and would take a stranger on the second path for the
//! sender restarted once the stream falls silent.
//!
//! An address is the stream's own when it is
//!
//! * *learned*: it brought [`LEARN_AFTER`] packets of the stream on a leg, in
//!   step with the other leg's copies where there are any. The first to do
//!   that opens the stream; until then every address is taken, as the
//!   merger judges;
//! * *named*: by the description (a leg's source filter, the origin) or by
//!   the program ([`LegSenders::name`]).
//!
//! What is known on one leg holds on the others. From an own address the
//! merger's rules decide, restarts included. A packet from any other goes
//! to it only if it carries on the stream as it is (same SSRC, its numbers
//! at their place in real time) while no own address brings the stream on that
//! leg: a device whose address changed, or the second card of one with two.
//! Everything else is a stranger's, however long the stream is silent.
//!
//! A named address that never sends changes nothing: many streams are
//! announced for others. One that brings another stream than the one played
//! for [`LEARN_AFTER`] packets and [`WIN_AFTER_NS`] wins over an address that
//! was only learned (the program's over the description's too): a stranger
//! that was heard first gives way then.
//!
//! A name is the last one given for its leg. One that stands on another leg
//! stands: to correct a wrong name, every leg it was given for is named. An
//! address whose last name is taken back is forgotten, unless it is the one
//! played: that goes on until the one now named brings the stream.
//!
//! Limits: senders behind one gateway or address translator have one address,
//! and are judged as if there were none. A sender that changes its address and
//! its SSRC together, a spare with an address of its own, and a second card
//! first heard after a restart, with no source filter, are strangers until the
//! program names them; so are a pair whose paths carry two SSRCs, and a second
//! path whose copies always come second with other bytes (a relay that changes
//! them), once the first path is gone. Where two addresses bring the stream to
//! one path in turn from the start, none is learned there, and the merger
//! judges alone. A forged source address is believed, and one that
//! a stranger takes over from the device.
//!
//! Plain state: no I/O, no clock, no memory asked for.

use std::net::Ipv4Addr;

use crate::anchor::ReceiveEvent;
use crate::merge::{Merger, Offer, MAX_LEGS};

/// Packets of the stream in a row that make an address its own, and packets
/// of a stranger before it is said (a stray is not).
const LEARN_AFTER: u32 = 50;
/// The packets a named address needs to win may take this many packet times,
/// or [`SILENT_AFTER_NS`] if longer: single strays do not add up. So long too,
/// once it has won, the merger may take to follow it.
const WIN_WITHIN: i64 = 150;
/// The least time a named address must bring another stream to win.
const WIN_AFTER_NS: i64 = 50_000_000;
/// A stranger not heard for this long is gone.
const GONE_AFTER_NS: i64 = 10_000_000_000;
/// And one is said once it has stood for this long: a device whose address
/// changes is one for 50 ms.
const STANDS_AFTER_NS: i64 = 200_000_000;
/// A second stranger that sent so many packets in the last one or two seconds is
/// one of several, and not a stray.
const SEVERAL: u32 = 10;
/// Strangers remembered on a leg.
const STRANGERS: usize = 4;
/// The stream not played for this long is silent.
const SILENT_AFTER_NS: i64 = 1_000_000_000;

/// How well an address is known to be the stream's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Unknown,
    Learned,
    Described,
    Program,
}

/// An address and its packets in a row, the first at `since_ns`.
#[derive(Clone, Copy, Debug)]
struct Run {
    from: Ipv4Addr,
    packets: u32,
    since_ns: i64,
}

impl Run {
    /// One more packet from `from`.
    fn more(run: &mut Option<Run>, from: Ipv4Addr, now_ns: i64) -> Run {
        let run = match run {
            Some(run) if run.from == from => run,
            _ => run.insert(Run {
                from,
                packets: 0,
                since_ns: now_ns,
            }),
        };
        run.packets = run.packets.saturating_add(1);
        *run
    }
}

/// A sender whose packets on a leg are refused.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stranger {
    pub from: Ipv4Addr,
    pub ssrc: u32,
    /// When it was first heard, local time.
    pub since_ns: i64,
    last_ns: i64,
    packets: u32,
    /// Its packets, halved each second: who sends most.
    recent: u32,
    said: bool,
}

impl Stranger {
    fn stands(&self) -> bool {
        self.packets >= LEARN_AFTER && self.last_ns.saturating_sub(self.since_ns) >= STANDS_AFTER_NS
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Leg {
    /// Its source filter lets named sources through only.
    filtered: bool,
    program: Option<Ipv4Addr>,
    learned: Option<Ipv4Addr>,
    /// The own address that last brought the stream here, and when.
    own: Option<(Ipv4Addr, i64)>,
    learning: Option<Run>,
    /// A better named address that brings another stream.
    winning: Option<Run>,
    strangers: [Option<Stranger>; STRANGERS],
    /// All refused since the stream was last played, whoever sent them: the
    /// last one's address, how many, and when the last came.
    crowd: Option<(Ipv4Addr, u32, i64)>,
}

/// See the [module](self).
#[derive(Clone, Debug)]
pub(crate) struct LegSenders {
    legs: [Leg; MAX_LEGS],
    origin: Option<Ipv4Addr>,
    /// What the address the stream is played from is known by.
    settled: Rank,
    /// When an address won: until its stream is played, the one before it is
    /// still the merger's, and carrying that on says nothing for anybody.
    won_ns: Option<i64>,
    /// When a packet was last handed on.
    played_ns: Option<i64>,
    silence_said: bool,
    halved_ns: i64,
}

impl LegSenders {
    /// `origin`: the address the description names. `filtered`: by leg,
    /// whether it takes packets from a list of sources only.
    pub fn new(origin: Ipv4Addr, filtered: impl IntoIterator<Item = bool>) -> LegSenders {
        let mut legs = [Leg::default(); MAX_LEGS];
        for (leg, filtered) in legs.iter_mut().zip(filtered) {
            leg.filtered = filtered;
        }
        LegSenders {
            legs,
            origin: (!origin.is_unspecified()).then_some(origin),
            settled: Rank::Unknown,
            won_ns: None,
            played_ns: None,
            silence_said: false,
            halved_ns: i64::MIN,
        }
    }

    /// The program says that `from` is the stream's sender on leg `leg`, and
    /// no longer the one it named there before. Unless the one played is still
    /// named on another leg, `from` can win over it.
    pub fn name(&mut self, leg: usize, from: Ipv4Addr) {
        let before = self.legs[leg].program.replace(from);
        if before == Some(from) {
            return;
        }
        if let Some(before) = before {
            self.taken_back(before);
        }
        let learned = |named| self.legs.iter().any(|l| l.learned == Some(named));
        let mut named = self.legs.iter().filter_map(|l| l.program);
        if !named.any(|named| named != from && learned(named)) {
            self.settled = self.settled.min(Rank::Described);
        }
    }

    /// The program no longer names `before` on some leg. Named nowhere else,
    /// and not the one that brings the stream, it is not known for having
    /// brought it once: it would play again as soon as the one named pauses.
    fn taken_back(&mut self, before: Ipv4Addr) {
        let lately = |at: i64| {
            self.played_ns
                .is_some_and(|played| played.saturating_sub(at) <= STANDS_AFTER_NS)
        };
        let plays = |l: &Leg| l.own.is_some_and(|(from, at)| from == before && lately(at));
        let named = self.legs.iter().any(|l| l.program == Some(before));
        if named || self.legs.iter().any(plays) {
            return;
        }
        for l in &mut self.legs {
            l.learned.take_if(|learned| *learned == before);
            l.learning.take_if(|run| run.from == before);
        }
    }

    /// Leg `leg` is joined for other sources: what was learned there is over.
    pub fn sources_followed(&mut self, leg: usize, filtered: bool) {
        self.legs[leg].filtered = filtered;
        let elsewhere = |(n, l): (usize, &Leg)| n != leg && l.learned.is_some();
        if filtered || self.legs.iter().enumerate().any(elsewhere) {
            self.legs[leg].learned = None;
        }
        self.legs[leg].learning = None;
        self.settled = self.settled.min(Rank::Described);
    }

    /// The address leg `leg`'s packets of the stream come from.
    pub fn playing(&self, leg: usize) -> Option<Ipv4Addr> {
        self.legs[leg].learned
    }

    /// The stranger on leg `leg` that sends most, from when it is said until it
    /// is gone.
    pub fn stranger(&self, leg: usize) -> Option<Stranger> {
        let strangers = self.legs[leg].strangers.iter().flatten();
        strangers
            .filter(|stranger| stranger.stands())
            .max_by_key(|stranger| (stranger.recent, stranger.packets))
            .copied()
    }

    fn rank(&self, leg: usize, from: Ipv4Addr) -> Rank {
        if self.legs.iter().any(|l| l.program == Some(from)) {
            Rank::Program
        } else if self.legs[leg].filtered || self.origin == Some(from) {
            Rank::Described
        } else if self.legs.iter().any(|l| l.learned == Some(from)) {
            Rank::Learned
        } else {
            Rank::Unknown
        }
    }

    /// Whether `from` is one of the stream's own addresses: learned, or named
    /// no worse than the one it is played from, or let through by the leg's
    /// source filter (but while a better one takes over).
    fn own(&self, leg: usize, from: Ipv4Addr) -> bool {
        self.legs.iter().any(|l| l.learned == Some(from))
            || (self.legs[leg].filtered && self.won_ns.is_none())
            || self.rank(leg, from) >= self.settled.max(Rank::Described)
    }

    /// Offers `packet`, which came from `source` on leg `leg`, to `merger`,
    /// or holds it back as a stranger's.
    pub fn offer(
        &mut self,
        merger: &mut Merger,
        leg: usize,
        packet: &[u8],
        source: Option<Ipv4Addr>,
        now_ns: i64,
    ) -> Offer {
        if let Some(from) = source {
            if !self.takes(merger, leg, packet, from, now_ns) {
                merger.count_stranger(leg);
                return Offer::HeldBack;
            }
        }
        let differing = merger.payload_differs(leg);
        let offer = merger.offer(leg, packet, now_ns);
        if matches!(offer, Offer::First | Offer::Copy) {
            self.played_ns = Some(now_ns);
            self.silence_said = false;
            self.legs.iter_mut().for_each(|l| l.crowd = None);
            if let Some(from) = source {
                self.brought(leg, from, merger.payload_differs(leg) == differing, now_ns);
            }
        }
        offer
    }

    fn takes(
        &mut self,
        merger: &Merger,
        leg: usize,
        packet: &[u8],
        from: Ipv4Addr,
        now_ns: i64,
    ) -> bool {
        let within = SILENT_AFTER_NS.max(WIN_WITHIN * merger.packet_ns());
        self.won_ns
            .take_if(|at| now_ns.saturating_sub(*at) > within);
        let own = self.own(leg, from);
        let rank = self.rank(leg, from);
        // Nothing opened the stream yet, or the usual case.
        let open = self.settled == Rank::Unknown;
        if open || (own && rank <= self.settled) {
            return true;
        }
        // One the receiver cannot use is counted there, whoever sent it.
        let Some((ssrc, carries_on)) = merger.carries_on(packet, now_ns) else {
            return true;
        };
        if rank > self.settled {
            if carries_on {
                // With all others silent the merger followed it before it had
                // won: it has now, and nobody else stays known.
                let run = self.legs[leg].winning.take();
                if run.is_some_and(|run| run.from == from && run.packets >= LEARN_AFTER) {
                    self.wins(leg, from, rank, now_ns);
                }
                return true;
            }
            let winning = &mut self.legs[leg].winning;
            winning.take_if(|run| now_ns.saturating_sub(run.since_ns) > within);
            let run = Run::more(winning, from, now_ns);
            if run.packets >= LEARN_AFTER && now_ns.saturating_sub(run.since_ns) >= WIN_AFTER_NS {
                self.wins(leg, from, rank, now_ns);
            }
            return own;
        }
        let near = merger.silent_ns();
        let brought = self.legs[leg].own.map(|own| own.1);
        let carries_on = carries_on && self.won_ns.is_none();
        if carries_on && brought.is_none_or(|at| now_ns.saturating_sub(at) > near) {
            return true;
        }
        self.refuse(leg, from, ssrc, now_ns);
        false
    }

    /// `from`, named better than the address played from, has brought
    /// another stream: the stream is its, and the others' a stranger's (unless
    /// it stops before it is played: they carry the stream on then).
    fn wins(&mut self, leg: usize, from: Ipv4Addr, rank: Rank, now_ns: i64) {
        for l in &mut self.legs {
            (l.learned, l.learning, l.winning, l.own) = (None, None, None, None);
        }
        self.legs[leg].learned = Some(from);
        self.settled = rank;
        self.won_ns = Some(now_ns);
    }

    /// `from` brought a packet of the stream on leg `leg`, `alike` the
    /// other leg's copy if there was one before it.
    fn brought(&mut self, leg: usize, from: Ipv4Addr, alike: bool, now_ns: i64) {
        let own = self.settled != Rank::Unknown && self.own(leg, from);
        if own {
            self.legs[leg].own = Some((from, now_ns));
            self.won_ns = None;
        }
        if self.legs[leg].learned == Some(from) && self.settled >= self.rank(leg, from) {
            return;
        }
        if !alike {
            self.legs[leg].learning = None;
            return;
        }
        let run = Run::more(&mut self.legs[leg].learning, from, now_ns);
        if run.packets >= LEARN_AFTER {
            let rank = self.rank(leg, from).max(Rank::Learned);
            self.legs[leg].learned = Some(from);
            self.legs[leg].learning = None;
            self.legs[leg].own = Some((from, now_ns));
            self.settled = self.settled.max(rank);
        }
    }

    fn refuse(&mut self, leg: usize, from: Ipv4Addr, ssrc: u32, now_ns: i64) {
        let crowd = self.legs[leg].crowd.map_or(0, |crowd| crowd.1);
        self.legs[leg].crowd = Some((from, crowd.saturating_add(1), now_ns));
        let strangers = &mut self.legs[leg].strangers;
        let place = strangers
            .iter()
            .position(|s| s.is_some_and(|s| s.from == from))
            .or_else(|| strangers.iter().position(Option::is_none))
            .or_else(|| {
                // The one that sends least gives way, unless it was said.
                (0..STRANGERS)
                    .filter(|&n| strangers[n].is_some_and(|s| !s.said))
                    .min_by_key(|&n| strangers[n].map(|s| (s.recent, s.last_ns)))
            });
        let Some(place) = place.map(|place| &mut strangers[place]) else {
            return;
        };
        place.take_if(|s| s.from != from);
        let stranger = place.get_or_insert(Stranger {
            from,
            ssrc,
            since_ns: now_ns,
            last_ns: now_ns,
            packets: 0,
            recent: 0,
            said: false,
        });
        stranger.ssrc = ssrc;
        stranger.last_ns = now_ns;
        stranger.packets = stranger.packets.saturating_add(1);
        stranger.recent = stranger.recent.saturating_add(1);
    }

    /// Told every few milliseconds: says of each stranger that it is there,
    /// once, and that it is gone; and once in a silence that only strangers
    /// are heard. Tells `merger` on which legs one stands.
    pub fn look(&mut self, merger: &mut Merger, now_ns: i64, mut say: impl FnMut(ReceiveEvent)) {
        let halve = now_ns.saturating_sub(self.halved_ns) >= SILENT_AFTER_NS;
        if halve {
            self.halved_ns = now_ns;
        }
        for leg in 0..merger.legs() {
            for n in 0..STRANGERS {
                let Some(mut stranger) = self.legs[leg].strangers[n] else {
                    continue;
                };
                if halve {
                    stranger.recent /= 2;
                }
                let address = stranger.from;
                let over = now_ns.saturating_sub(stranger.last_ns) > GONE_AFTER_NS;
                if over || self.own(leg, address) {
                    self.legs[leg].strangers[n] = None;
                    if stranger.said {
                        say(ReceiveEvent::StrangerGone { leg, address });
                    }
                    continue;
                }
                if stranger.stands() && !stranger.said {
                    stranger.said = true;
                    let ssrc = stranger.ssrc;
                    say(ReceiveEvent::StrangerRefused { leg, address, ssrc });
                }
                self.legs[leg].strangers[n] = Some(stranger);
            }
            merger.note_stranger(leg, self.stranger(leg).map(|stranger| stranger.last_ns));
        }
        let silent = self
            .played_ns
            .is_some_and(|at| now_ns.saturating_sub(at) > SILENT_AFTER_NS);
        if silent && !self.silence_said {
            let lately = |at: i64| now_ns.saturating_sub(at) < SILENT_AFTER_NS;
            let most = (0..MAX_LEGS)
                .filter_map(|leg| self.legs[leg].crowd.map(|crowd| (crowd.1, leg, crowd)))
                .filter(|(packets, _, crowd)| *packets >= LEARN_AFTER && lately(crowd.2))
                .max_by_key(|&(packets, leg, _)| (packets, std::cmp::Reverse(leg)));
            if let Some((_, leg, (last, ..))) = most {
                self.silence_said = true;
                let busiest = self.legs[leg].strangers.iter().flatten();
                let busiest = busiest.filter(|s| lately(s.last_ns));
                let several = busiest.clone().filter(|s| s.recent >= SEVERAL).count() > 1;
                let address = busiest
                    .max_by_key(|s| s.recent)
                    .map_or(last, |stranger| stranger.from);
                say(ReceiveEvent::OnlyStrangers {
                    leg,
                    address,
                    several,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{Disagreement, LegState, MergeConfig, ReceiverClass};
    use crate::sender::Packetizer;
    use anyway_stream_proto::pcm::Encoding;

    const MS: i64 = 1_000_000;
    const A: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
    const B: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 11);
    const OTHER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 99);
    const NOBODY: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 200);

    /// A leg's packet: from, SSRC, place in its sender's numbers.
    type Brings = Option<(Ipv4Addr, u32, i64)>;

    struct Pair {
        /// Of a packet.
        frames: i64,
        merger: Merger,
        senders: LegSenders,
        said: Vec<(i64, ReceiveEvent)>,
        /// Who was played, in each 100 ms.
        heard: Vec<Vec<Ipv4Addr>>,
    }

    fn merger(frames: i64) -> Merger {
        Merger::new(MergeConfig {
            legs: 2,
            class: ReceiverClass::A,
            hbr: false,
            sample_rate: 48_000,
            payload_type: 97,
            encoding: Encoding::L24,
            channels: 1,
            packet_frames: frames as u32,
            ring_frames: 32_768,
            on_disagreement: Disagreement::FirstWins,
        })
    }

    fn packet(frames: i64, ssrc: u32, place: i64) -> Vec<u8> {
        let mut out = Vec::new();
        Packetizer::new(97, Encoding::L24, 1, ssrc, place as u16).packet(
            (place * frames) as u32,
            &vec![0.25; frames as usize],
            &mut out,
        );
        out
    }

    impl Pair {
        fn new(origin: Ipv4Addr) -> Pair {
            Pair::of(48, origin)
        }

        fn of(frames: i64, origin: Ipv4Addr) -> Pair {
            Pair {
                frames,
                merger: merger(frames),
                senders: LegSenders::new(origin, []),
                said: Vec::new(),
                heard: Vec::new(),
            }
        }

        /// From packet `from` to `to`: for 48 frames, ms.
        fn run(&mut self, from: i64, to: i64, brings: impl Fn(i64) -> [Vec<Brings>; 2]) {
            for n in from..to {
                let now = n * self.frames * MS / 48;
                let ms = now / MS;
                self.heard.resize((ms / 100) as usize + 1, Vec::new());
                for (leg, packets) in brings(n).into_iter().enumerate() {
                    for (source, ssrc, place) in packets.into_iter().flatten() {
                        let at = now + leg as i64;
                        let packet = packet(self.frames, ssrc, place);
                        let (senders, merger) = (&mut self.senders, &mut self.merger);
                        let offer = senders.offer(merger, leg, &packet, Some(source), at);
                        let heard = &mut self.heard[(ms / 100) as usize];
                        if offer == Offer::First && !heard.contains(&source) {
                            heard.push(source);
                        }
                    }
                }
                let said = &mut self.said;
                self.senders
                    .look(&mut self.merger, now + 5, |event| said.push((ms, event)));
            }
        }

        fn only(&self, hundreds: std::ops::Range<usize>, who: &[Ipv4Addr]) -> bool {
            let mut heard = self.heard[hundreds].iter().flatten();
            heard.all(|from| who.contains(from))
        }

        fn silent(&self, hundreds: std::ops::Range<usize>) -> bool {
            self.heard[hundreds].iter().all(Vec::is_empty)
        }

        fn sounds(&self, hundreds: std::ops::Range<usize>) -> bool {
            self.heard[hundreds].iter().all(|heard| !heard.is_empty())
        }
    }

    /// The true sender, with a card on each path or on the first only, falls silent for 3 s beside a
    /// stranger, on the second path or on both; and comes back as it was or restarted.
    #[test]
    fn no_silence_lets_a_stranger_in() {
        for cards in [1, 2] {
            for on_both in [false, true] {
                for back in [7, 8] {
                    let mut pair = Pair::new(NOBODY);
                    pair.run(0, 9_000, |ms| {
                        let place = if ms < 5_000 {
                            ms
                        } else {
                            ms + i64::from(back - 7) * 999
                        };
                        let ssrc = if ms < 5_000 { 7 } else { back };
                        let there = !(2_000..5_000).contains(&ms);
                        let card =
                            |n: i32, from| (there && n <= cards).then_some((from, ssrc, place));
                        let other = |on: bool| (on && ms >= 200).then_some((OTHER, 9, ms + 5_000));
                        [
                            vec![card(1, A), other(on_both)],
                            vec![card(2, B), other(true)],
                        ]
                    });
                    let what = format!("{cards} cards, both {on_both}, back as {back}");
                    assert!(pair.only(0..90, &[A, B]), "{what}");
                    assert!(pair.sounds(0..20) && pair.silent(20..50), "{what}");
                    assert!(pair.sounds(51..90), "{what}");
                    let refused = |e: &&(i64, ReceiveEvent)| {
                        matches!(e.1, ReceiveEvent::StrangerRefused { .. })
                    };
                    let count = pair.said.iter().filter(refused).count();
                    assert_eq!(count, 1 + usize::from(on_both), "{what}: {:?}", pair.said);
                    let only = |e: &&(i64, ReceiveEvent)| {
                        matches!(e.1, ReceiveEvent::OnlyStrangers { address: OTHER, .. })
                    };
                    let said: Vec<_> = pair.said.iter().filter(only).collect();
                    assert!(
                        said.len() == 1 && (2_990..3_020).contains(&said[0].0),
                        "{said:?}"
                    );
                    assert_eq!(pair.senders.playing(0), Some(A));
                    let stranger = pair.senders.stranger(1).unwrap();
                    assert_eq!((stranger.from, stranger.ssrc), (OTHER, 9));
                    let state = pair.merger.leg_state(1, 9_000 * MS);
                    let alone = cards == 1;
                    assert_eq!(state == LegState::Disagrees, alone, "{what}: {state:?}");
                    assert!(pair.merger.leg_counts(1).strangers > 8_000);
                }
            }
        }
    }

    /// One with the stream's own SSRC and its own numbers, on the stream's path too.
    #[test]
    fn a_stranger_with_the_streams_ssrc_is_refused() {
        for leg in [0, 1] {
            let mut pair = Pair::new(NOBODY);
            pair.run(0, 6_000, |ms| {
                let there = !(2_000..4_000).contains(&ms);
                let mut legs = [vec![there.then_some((A, 7, ms))], vec![]];
                legs[leg].push((ms >= 500).then_some((OTHER, 7, ms + 31_000)));
                legs
            });
            assert!(pair.only(0..60, &[A]) && pair.silent(20..40) && pair.sounds(41..60));
        }
    }

    /// Senders that share one address (a gateway, a translator) are judged to the packet as the
    /// merger judges them alone, whatever comes; and so is one whose address is not known.
    #[test]
    fn behind_one_address_nothing_changes() {
        for source in [Some(A), None] {
            let mut seed = 11u64;
            let mut random = |below: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % below) as i64
            };
            let (mut alone, mut behind) = (merger(48), merger(48));
            let mut senders = LegSenders::new(NOBODY, []);
            let mut each = [(7u32, 0i64, true); 3];
            let mut kinds = [0u32; 2];
            for ms in 0..60_000i64 {
                for (n, one) in each.iter_mut().enumerate() {
                    match random(700) {
                        0 => one.2 = !one.2,
                        1 => *one = (7 + random(4) as u32, random(60_000), true),
                        2 => *one = (7, 0, true),
                        _ => {}
                    }
                    let (ssrc, base, there) = *one;
                    if there && random(50) > 0 {
                        let (packet, at) = (packet(48, ssrc, ms + base), ms * MS + n as i64);
                        let offer = alone.offer(n % 2, &packet, at);
                        let same = senders.offer(&mut behind, n % 2, &packet, source, at);
                        assert_eq!(offer, same, "{ms}");
                        kinds[usize::from(offer == Offer::First)] += 1;
                    }
                }
            }
            assert!(kinds.iter().all(|&count| count > 10_000), "{kinds:?}");
        }
    }

    /// A stranger heard first plays until the origin's address brings its own stream; an origin
    /// that never sends changes nothing.
    #[test]
    fn the_origin_wins_when_it_brings_the_stream_and_only_then() {
        let brings = |ms: i64| {
            let stranger = Some((OTHER, 9, ms + 5_000));
            [vec![(ms >= 2_000).then_some((A, 7, ms))], vec![stranger]]
        };
        let mut pair = Pair::new(A);
        pair.run(0, 5_000, brings);
        assert!(pair.only(0..20, &[OTHER]) && pair.sounds(0..20));
        assert!(pair.only(22..50, &[A]) && pair.sounds(22..50));
        let mut pair = Pair::new(NOBODY);
        pair.run(0, 5_000, brings);
        assert!(pair.only(0..50, &[OTHER]) && pair.sounds(0..50));
        // A gateway, that announces for the origin, with a card on each path.
        let mut pair = Pair::new(NOBODY);
        pair.run(0, 5_000, |ms| {
            let ssrc = if ms < 3_000 { 7 } else { 8 };
            let first = (ms < 2_000).then_some((A, ssrc, ms));
            [
                vec![first],
                vec![Some((B, ssrc, ms + i64::from(ssrc - 7) * 99))],
            ]
        });
        assert!(pair.sounds(1..50), "{:?}", pair.heard);
        // The origin brings something else for a moment: played, or gone before that.
        for brief in [60, 400] {
            let mut pair = Pair::new(A);
            pair.run(0, 6_000, |ms| {
                let origin = (2_000..2_000 + brief).contains(&ms);
                let first = origin.then_some((A, 7, ms));
                [vec![first], vec![Some((OTHER, 9, ms + 5_000))]]
            });
            let after = if brief < 100 { &[OTHER][..] } else { &[] };
            assert!(pair.only(32..60, after), "{brief}: {:?}", pair.heard);
            assert_eq!(pair.sounds(32..60), brief < 100, "{brief}");
        }
        // A stray or two from the origin win nothing.
        let mut pair = Pair::new(A);
        pair.run(0, 5_000, |ms| {
            let stray = (ms % 1_000 == 500).then_some((A, 7, ms));
            [vec![stray], vec![Some((OTHER, 9, ms + 5_000))]]
        });
        assert!(pair.only(0..50, &[OTHER]) && pair.sounds(0..50));
    }

    /// A device gets another address while its numbers run on: played on, and its restart after
    /// that is followed. Not when it restarts at the same time, until the program names it.
    #[test]
    fn a_device_whose_address_changes_plays_on() {
        let mut pair = Pair::new(A);
        pair.run(0, 8_000, |ms| {
            let from = if ms < 2_000 { A } else { B };
            let there = !(2_000..2_300).contains(&ms);
            let (ssrc, place) = if ms < 4_000 { (7, ms) } else { (8, ms + 777) };
            [vec![there.then_some((from, ssrc, place))], vec![]]
        });
        assert!(pair.sounds(0..20) && pair.sounds(23..40) && pair.sounds(41..80));
        assert_eq!(pair.senders.playing(0), Some(B));

        let restarted = |ms: i64| {
            let first = (ms < 2_000).then_some((A, 7, ms));
            [vec![first], vec![(ms >= 2_000).then_some((B, 8, ms + 777))]]
        };
        let mut pair = Pair::new(A);
        pair.run(0, 6_000, restarted);
        assert!(pair.silent(20..60));
        assert!(matches!(
            pair.said.last(),
            Some((
                2_990..3_020,
                ReceiveEvent::OnlyStrangers {
                    leg: 1,
                    address: B,
                    several: false
                }
            ))
        ));
        pair.senders.name(1, B);
        pair.run(6_000, 8_000, restarted);
        assert!(pair.sounds(61..80) && pair.only(61..80, &[B]));
        assert!(matches!(
            pair.said.last(),
            Some((_, ReceiveEvent::StrangerGone { leg: 1, address: B }))
        ));
    }

    /// A second card heard beside the first carries a restart alone, also seconds after the first
    /// path did; one never heard before does not.
    #[test]
    fn the_second_card_is_known_once_it_brought_the_stream() {
        for apart in [0, 100, 3_000] {
            let mut pair = Pair::new(NOBODY);
            pair.run(0, 10_000, |ms| {
                let sent = |at| if ms < at { (7, ms) } else { (8, ms + 777) };
                let (first, second) = (sent(4_000 + apart), sent(4_000));
                let first = (ms < 4_500).then_some((A, first.0, first.1));
                [vec![first], vec![Some((B, second.0, second.1))]]
            });
            assert!(pair.sounds(0..45) && pair.sounds(46..100), "{apart}");
        }
    }

    /// What the program names is taken whoever plays, and nobody else is let in by it.
    #[test]
    fn the_program_names_an_address_and_not_a_path() {
        let mut pair = Pair::new(A);
        pair.senders.name(1, B);
        pair.run(0, 9_000, |ms| {
            let second = match ms {
                0..2_000 => None,
                2_000..4_000 => Some((OTHER, 9, ms + 5_000)),
                4_000..6_000 => None,
                _ => Some((B, 8, ms + 777)),
            };
            [vec![Some((A, 7, ms))], vec![second]]
        });
        assert!(pair.only(0..60, &[A]) && pair.sounds(0..60));
        assert!(pair.only(62..90, &[B]) && pair.sounds(62..90));
        // The one it was played from is a stranger's now.
        assert_eq!(pair.senders.stranger(0).map(|s| s.from), Some(A));
    }

    /// A person names the wrong device and then the right one, on the same path or on both, while
    /// the wrong one goes on. A name that still stands on another path is not undone.
    #[test]
    fn the_last_name_wins() {
        const RIGHT: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 12);
        for paths in [&[1][..], &[0, 1]] {
            for leg in [0, 1] {
                let brings = |ms: i64| {
                    let mut legs = [vec![(ms < 1_000).then_some((A, 7, ms))], vec![]];
                    legs[1].push(Some((OTHER, 9, ms + 5_000)));
                    legs[leg].push((ms >= 2_000).then_some((RIGHT, 8, ms + 777)));
                    legs
                };
                let mut pair = Pair::new(NOBODY);
                pair.run(0, 1_500, brings);
                paths
                    .iter()
                    .for_each(|&path| pair.senders.name(path, OTHER));
                pair.run(1_500, 3_000, brings);
                assert!(pair.only(16..30, &[OTHER]) && pair.sounds(16..30));
                paths
                    .iter()
                    .for_each(|&path| pair.senders.name(path, RIGHT));
                pair.run(3_000, 6_000, brings);
                assert!(
                    pair.only(32..60, &[RIGHT]) && pair.sounds(32..60),
                    "{paths:?} {leg}"
                );
                // And back.
                paths
                    .iter()
                    .for_each(|&path| pair.senders.name(path, OTHER));
                pair.run(6_000, 8_000, brings);
                assert!(
                    pair.only(62..80, &[OTHER]) && pair.sounds(62..80),
                    "{paths:?} {leg}"
                );
            }
        }
        let brings = |ms: i64| {
            let right = (RIGHT, 8, ms + 777);
            [vec![Some(right)], vec![Some((OTHER, 9, ms + 5_000))]]
        };
        let mut pair = Pair::new(NOBODY);
        (0..2).for_each(|path| pair.senders.name(path, OTHER));
        pair.run(0, 2_000, brings);
        let first = pair.senders.playing(1);
        pair.senders.name(0, RIGHT);
        pair.run(2_000, 6_000, brings);
        assert_eq!(first, Some(OTHER));
        assert!(pair.only(22..60, &[OTHER]), "named on path 1 still");
    }

    /// The right device is back with another address, and others send there too: a packet now and
    /// then, one address after another, or a stream of their own. It is said after a second, and
    /// who sends most can be read.
    #[test]
    fn a_silence_is_said_whoever_else_sends() {
        for others in [
            "one now and then",
            "many now and then",
            "ever other ones",
            "steady",
        ] {
            let mut pair = Pair::new(A);
            pair.run(0, 20_000, |ms| {
                let true_one = match ms {
                    0..2_000 => Some((A, 7, ms)),
                    2_000..3_000 => None,
                    _ => Some((B, 8, ms + 777)),
                };
                let n = ms as u32;
                let other = match others {
                    "one now and then" => (ms % 2_500 == 0).then_some(OTHER),
                    "many now and then" => (ms % 2_500 == 0).then_some(Ipv4Addr::from(n)),
                    "ever other ones" => Some(Ipv4Addr::from(n)),
                    _ => (ms % 2 == 0).then_some(OTHER),
                };
                let other = other
                    .filter(|_| ms >= 1_900)
                    .map(|from| (from, 9, ms + 5_000));
                [vec![other, true_one], vec![other, true_one]]
            });
            let only: Vec<i64> = pair
                .said
                .iter()
                .filter(|(_, e)| matches!(e, ReceiveEvent::OnlyStrangers { .. }))
                .map(|(at, _)| *at)
                .collect();
            assert!(
                only.len() == 1 && (2_950..3_100).contains(&only[0]),
                "{others}: {:?}",
                &pair.said[..pair.said.len().min(8)]
            );
            for leg in [0, 1] {
                let busiest = pair.senders.stranger(leg).map(|s| (s.from, s.ssrc));
                assert_eq!(busiest, Some((B, 8)), "{others}, leg {leg}");
            }
            assert!(pair.silent(20..200), "{others}");
            assert!(pair.said.len() < 8, "{others}: {}", pair.said.len());
        }
    }

    /// A path that takes packets from its named sources only refuses none of them, whoever is
    /// named on the other path.
    #[test]
    fn a_filtered_path_takes_its_own_source() {
        let mut pair = Pair::new(NOBODY);
        pair.senders = LegSenders::new(NOBODY, [true, false]);
        pair.senders.name(1, B);
        pair.run(0, 9_000, |ms| {
            let first = (ms >= 6_000).then_some((A, 8, ms + 777));
            [vec![first], vec![(ms < 6_000).then_some((B, 7, ms))]]
        });
        assert!(pair.sounds(0..60) && pair.sounds(61..90), "{:?}", pair.said);
        // And gives way to a better name all the same.
        let mut pair = Pair::new(NOBODY);
        pair.senders = LegSenders::new(NOBODY, [true, false]);
        pair.senders.name(1, B);
        pair.run(0, 4_000, |ms| {
            let second = (ms >= 2_000).then_some((B, 8, ms + 777));
            [vec![Some((A, 7, ms))], vec![second]]
        });
        assert!(pair.only(22..40, &[B]) && pair.sounds(22..40));
    }

    /// Single packets of something else from the origin's address, however many in all.
    #[test]
    fn strays_from_the_origin_do_not_add_up() {
        for apart in [40, 400, 2_000] {
            let mut pair = Pair::new(A);
            pair.run(0, 60 * apart, |ms| {
                let stray = (ms % apart == 30).then_some((A, 9, ms + 5_000));
                [vec![stray], vec![Some((B, 7, ms))]]
            });
            let end = (60 * apart / 100) as usize;
            assert!(pair.only(0..end, &[B]) && pair.sounds(0..end), "{apart}");
        }
    }

    /// Another address from one packet to the next, the numbers running on: no other sender.
    #[test]
    fn a_change_of_address_is_not_called_another_sender() {
        for paths in [1, 2] {
            let mut pair = Pair::new(NOBODY);
            pair.run(0, 4_000, |ms| {
                let from = if ms < 2_000 { A } else { OTHER };
                [
                    vec![Some((from, 7, ms))],
                    vec![(paths == 2).then_some((B, 7, ms))],
                ]
            });
            assert!(
                pair.sounds(0..40) && pair.said.is_empty(),
                "{:?}",
                pair.said
            );
        }
    }

    /// Once, however it stutters; again after it was gone for ten seconds.
    #[test]
    fn a_stranger_is_said_once_until_it_is_gone() {
        let mut pair = Pair::new(A);
        pair.run(0, 60_000, |ms| {
            let there = match ms {
                1_000..20_000 => ms % 1_000 < 300,
                20_000..30_000 => ms % 150 == 0,
                _ => ms > 50_000,
            };
            let first = Some((A, 7, ms));
            [vec![first], vec![there.then_some((OTHER, 9, ms + 5_000))]]
        });
        let said: Vec<_> = pair.said.iter().map(|(at, e)| (at / 1_000, e)).collect();
        let refused = ReceiveEvent::StrangerRefused {
            leg: 1,
            address: OTHER,
            ssrc: 9,
        };
        let gone = ReceiveEvent::StrangerGone {
            leg: 1,
            address: OTHER,
        };
        assert_eq!(said, [(1, &refused), (39, &gone), (50, &refused)]);
    }

    /// With nothing else coming, the named address is followed before it has won. Who was played
    /// before it is a stranger then, on every path, and stays one when it is back.
    #[test]
    fn who_was_played_before_a_named_one_does_not_come_back() {
        let (one, two, both) = (&[0][..], &[1][..], &[0, 1][..]);
        for frames in [6, 48, 192] {
            let packets = |ms: i64| ms * 48 / frames;
            for (before, after) in [
                (both, one),
                (both, two),
                (both, both),
                (one, two),
                (two, two),
            ] {
                for named in [true, false] {
                    let mut pair = Pair::of(frames, if named { NOBODY } else { A });
                    let [stops, back, end] = [500, 1_000, 3_000].map(packets);
                    let brings = |n: i64| {
                        let mut legs = [vec![], vec![]];
                        for &leg in after {
                            legs[leg].push((n >= stops).then_some((A, 9, n + 9_000)));
                        }
                        for &leg in before {
                            legs[leg].push((n < stops || n >= back).then_some((OTHER, 8, n)));
                        }
                        legs
                    };
                    pair.run(0, stops, brings);
                    if named {
                        (0..2).for_each(|leg| pair.senders.name(leg, A));
                    }
                    pair.run(stops, end, brings);
                    assert!(
                        pair.only(10..30, &[A]) && pair.sounds(10..30),
                        "{frames} frames, {before:?} then {after:?}, named {named}: {:?}",
                        pair.heard
                    );
                }
            }
        }
    }

    /// Of long packets the merger needs longer than a second to follow the one that won.
    #[test]
    fn a_named_one_with_long_packets_wins_for_good() {
        for (frames, lost) in [(960, 0), (960, 3), (960, 5), (1_920, 0), (1_920, 3)] {
            let mut pair = Pair::of(frames, A);
            let packets = |ms: i64| ms * 48 / frames;
            let from = packets(1_000).max(60);
            pair.run(0, packets(20_000), |n| {
                let first = n >= from && n * 7 % 10 >= lost;
                [
                    vec![first.then_some((A, 7, n))],
                    vec![Some((OTHER, 9, n + 5_000))],
                ]
            });
            assert!(
                pair.only(120..200, &[A]) && pair.sounds(120..200),
                "{frames} frames, {lost} of 10 lost: {:?}",
                pair.heard
            );
        }
    }

    /// Named for one path and played there; then the other's name is given for both. The first is
    /// not let in again when the other pauses, but plays on until then if it is the one played.
    #[test]
    fn a_name_taken_back_is_forgotten() {
        let brings = |ms: i64| {
            let first = !(1_000..3_000).contains(&ms);
            let second = (1_000..4_000).contains(&ms) || ms >= 6_000;
            [
                vec![first.then_some((OTHER, 8, ms))],
                vec![second.then_some((A, 9, ms + 9_000))],
            ]
        };
        let mut pair = Pair::new(NOBODY);
        pair.senders.name(0, OTHER);
        pair.senders.name(1, A);
        pair.run(0, 2_000, brings);
        assert!(pair.only(0..10, &[OTHER]) && pair.sounds(0..10));
        pair.senders.name(0, A);
        pair.run(2_000, 9_000, brings);
        assert!(pair.only(11..90, &[A]), "{:?}", pair.heard);
        assert!(pair.sounds(11..40) && pair.silent(41..60) && pair.sounds(61..90));
        // The one played is named no more, and the one named is yet to come.
        let mut pair = Pair::new(NOBODY);
        (0..2).for_each(|leg| pair.senders.name(leg, OTHER));
        let brings = |ms: i64| {
            let ssrc = if ms < 2_000 { 8 } else { 18 };
            let there = !(1_950..2_000).contains(&ms);
            [
                vec![there.then_some((OTHER, ssrc, ms))],
                vec![(ms >= 4_000).then_some((A, 9, ms + 9_000))],
            ]
        };
        pair.run(0, 1_000, brings);
        (0..2).for_each(|leg| pair.senders.name(leg, A));
        pair.run(1_000, 6_000, brings);
        assert!(pair.only(0..40, &[OTHER]) && pair.sounds(0..40));
        assert!(pair.only(42..60, &[A]) && pair.sounds(42..60));
    }

    /// Four devices, on one path or both, that come and go, restart and are named at random; at the
    /// end one is named for both paths and sends on. Whether it alone is played then.
    fn the_one_named_last_plays(seed: u64) -> bool {
        const NAMED: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 12);
        let mut random = seed;
        let mut below = |n: u64| {
            random = random.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let z = (random ^ (random >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % n
        };
        let mut pair = Pair::new([NOBODY, A, OTHER][below(3) as usize]);
        let who = [A, B, OTHER, NAMED];
        let mut there = [true, false, false, false];
        let mut ssrc = [7u32, 8, 9, 10];
        let mut place = [0i64, 3_000, 9_000, 20_000];
        let on = [0; 4].map(|_| 1 + below(3));
        let end = (12_000 + below(4_000)) as i64;
        for ms in 0..end + 5_000 {
            if ms < end && below(700) == 0 {
                let i = below(4) as usize;
                there[i] = !there[i];
                if there[i] && below(2) == 0 {
                    ssrc[i] += 100;
                    place[i] += 1_000 * (1 + below(20)) as i64;
                }
            }
            if ms < end && below(2_000) == 0 {
                let leg = below(2) as usize;
                pair.senders.name(leg, who[below(4) as usize]);
            }
            if ms == end {
                there[3] = true;
                let first = below(2) as usize;
                pair.senders.name(first, NAMED);
                pair.senders.name(1 - first, NAMED);
            }
            pair.run(ms, ms + 1, |ms| {
                [0, 1].map(|leg| {
                    (0..4)
                        .filter(|&i| there[i] && on[i] >> leg & 1 == 1)
                        .map(|i| Some((who[i], ssrc[i], ms + place[i])))
                        .collect()
                })
            });
        }
        let after = (end as usize + 1_100) / 100 + 1..(end as usize + 5_000) / 100;
        pair.only(after.clone(), &[NAMED]) && pair.sounds(after)
    }

    /// The first three ended with an address that had been named before.
    #[test]
    fn whatever_was_before_the_one_named_last_plays() {
        for seed in [458, 656, 1_009, 0, 1, 2] {
            assert!(the_one_named_last_plays(seed), "{seed}");
        }
    }

    /// Long: `cargo test --release -p anyway-stream --lib -- --ignored in_3_000_random_histories`
    #[test]
    #[ignore]
    fn in_3_000_random_histories_the_one_named_last_plays() {
        let not: Vec<u64> = (0..3_000)
            .filter(|&seed| !the_one_named_last_plays(seed))
            .collect();
        assert_eq!(not, []);
    }

    /// With more of them than are remembered the right device may not be among those shown: the
    /// event says that several send.
    #[test]
    fn several_strangers_are_said_to_be_several() {
        for others in 0..7u8 {
            let mut pair = Pair::new(A);
            pair.run(0, 8_000, |ms| {
                let mut path = vec![(ms < 2_000).then_some((A, 7, ms))];
                for n in 0..others {
                    let from = Ipv4Addr::new(192, 0, 2, 100 + n);
                    path.push(Some((from, 20 + u32::from(n), ms + 999 * i64::from(n))));
                }
                // A stray now and then does not make one device several.
                path.push((ms % 400 == 50).then_some((NOBODY, 5, ms)));
                path.push((ms >= 2_500).then_some((B, 8, ms + 777)));
                [path.clone(), path]
            });
            let said = pair.said.iter().filter_map(|(at, event)| match event {
                ReceiveEvent::OnlyStrangers { several, .. } => Some((at / 100, *several)),
                _ => None,
            });
            let said: Vec<_> = said.collect();
            assert_eq!(said, [(29, others > 0)], "{others}");
        }
    }
}
