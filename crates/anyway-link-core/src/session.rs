// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Calling, answering, keeping and ending a link.
//!
//! One end calls, the other listens; audio may then go either way. The
//! caller's hello is answered with a cookie to be given back, so that a
//! link is made only with someone who receives at the address they call
//! from. Both ends then send their state five times a second, each giving
//! back the other's newest token.
//!
//! **What stops a stranger.** These messages carry no keys yet, so a link
//! runs only on private and VPN addresses ([`crate::address`]), and:
//!
//! * The listening end names the addresses that may call it. A datagram
//!   from any other gets no answer at all, not even a refusal, and nothing
//!   is allocated for it.
//! * An answer is never larger than the hello that asked for it, and
//!   answers are limited to fifty a second. So nothing is amplified.
//! * Nothing but those answers is sent to an address before it gave back a
//!   number only sent there. That holds for the first address and for one
//!   the link moves to, which must also show that it knows the link's
//!   number; the check itself doesn't say it.
//! * Sending ends when the other end has not given back a token for 30 s
//!   (as RFC 7675 has it).
//! * There is one link at a time and one call waiting. Every size follows
//!   from this end's own settings.
//!
//! What is left without keys: someone who can read the packets between the
//! two ends, or who can send from an allowed address, can listen in and can
//! forge. On a VPN that is the other end itself or the VPN's owner.
//!
//! **A link is not an address.** It is known by a number of its own (the
//! caller's `link`, then the `session` both use), and its audio by its
//! source numbers. Where its packets come from is only its present path,
//! which may change while it runs: when a valid message comes from another
//! allowed address or port, that is checked, and then used. Nothing here
//! takes a packet's source to be the far engine itself. A relay, or two
//! ends that find each other through their routers, would be another path.

use alloc::vec::Vec;
use core::net::SocketAddr;

use crate::address::{Host, Refused};
use crate::proof::{Use, prove};
use crate::wire::{
    ClockState, Description, HELLO_BYTES, Message, Paused, Refusal, Report, State, clean_name,
};
use crate::{MS, SECOND};

/// From one state message to the next.
const STATE_EVERY_NS: i64 = 200 * MS;
/// Nothing is sent to an end that has not given back a token for this long.
pub const SILENT_NS: i64 = 30 * SECOND;
/// A caller that has heard nothing for this long calls again beside the
/// link it has, and a listener then takes another caller in its place.
const RECALL_NS: i64 = 2 * SECOND;
const CALL_EVERY_NS: i64 = SECOND;
/// After a minute of calling, or a goodbye or a refusal: less often.
const CALL_SLOWLY_NS: i64 = 5 * SECOND;
const CALLS_FAST: u32 = 60;
const COOKIE_FOR_NS: i64 = 10 * SECOND;
const ANSWER_EVERY_NS: i64 = 20 * MS;
/// From one check of a new address to the next.
const PATH_CHECK_EVERY_NS: i64 = 50 * MS;
/// The most addresses a listener allows.
pub const MAX_ALLOWED: usize = 16;

/// The most audio an end takes from the other. A call that offers more is
/// refused, so the memory to receive it follows from these and from this
/// end's longest delay, never from what the other end asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Takes {
    /// Channels.
    pub channels: u16,
    /// Samples a second, of all channels together.
    pub samples_per_second: u64,
}

impl Takes {
    /// `channels` of them at `sample_rate`, or fewer at a higher rate.
    pub fn new(channels: u16, sample_rate: u32) -> Takes {
        Takes {
            channels,
            samples_per_second: channels as u64 * sample_rate as u64,
        }
    }

    fn allows(&self, far: &Description) -> bool {
        far.sends.is_none_or(|format| {
            format.is_valid()
                && format.channels <= self.channels
                && format.samples_per_second() <= self.samples_per_second
        })
    }
}

/// What happened to the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// It is up: read [`Link::far`].
    Up,
    /// The other end's state came: read [`Link::far_state`].
    State,
    /// Its packets go to another address from now on: [`Link::path`].
    Moved,
    /// The other end refused the call.
    Refused(Refusal),
    /// The other end left.
    Goodbye,
    /// The other end has been silent for [`SILENT_NS`].
    Silent,
}

#[derive(Debug)]
struct Up {
    link: u64,
    call: u64,
    session: u64,
    path: SocketAddr,
    /// Another address the link was heard from, and the number sent there.
    candidate: Option<(SocketAddr, u64, i64)>,
    far: Description,
    far_state: State,
    /// The newest token heard, and when.
    token: Option<(u64, i64)>,
    /// When the other end last gave back a token of ours.
    answered_ns: i64,
    number: u32,
    next_state_ns: i64,
}

#[derive(Debug)]
struct Caller {
    to: SocketAddr,
    link: u64,
    call: u64,
    cookie: u64,
    next_ns: i64,
    calls: u32,
    slowly: bool,
}

#[derive(Debug, Clone, Copy)]
struct Waiting {
    from: SocketAddr,
    call: u64,
    cookie: u64,
    since_ns: i64,
}

#[derive(Debug)]
enum Role {
    Caller(Caller),
    Listener(Option<Waiting>),
}

/// The round trip, smoothed (RFC 6298's way).
#[derive(Debug, Clone, Copy, Default)]
struct RoundTrip {
    smoothed: Option<i64>,
    varies: i64,
}

impl RoundTrip {
    fn note(&mut self, sample: i64) {
        match self.smoothed {
            None => {
                self.smoothed = Some(sample);
                self.varies = sample / 2;
            }
            Some(smoothed) => {
                self.varies += ((sample - smoothed).abs() - self.varies) / 4;
                self.smoothed = Some(smoothed + (sample - smoothed) / 8);
            }
        }
    }
}

/// One end of a link. See the module's text.
#[derive(Debug)]
pub struct Link {
    ours: Description,
    takes: Takes,
    allowed: Vec<Host>,
    role: Role,
    up: Option<Up>,
    round_trip: RoundTrip,
    /// Hides this end's clock in its tokens, so that they can't be guessed.
    secret: u64,
    reply: Option<(SocketAddr, Message)>,
    next_answer_ns: i64,
    paused: Paused,
    report: Report,
    strangers: u64,
}

impl Link {
    fn new(ours: Description, takes: Takes, allowed: Vec<Host>, role: Role) -> Link {
        Link {
            ours: Description {
                name: clean_name(&ours.name),
                ..ours
            },
            takes,
            allowed,
            role,
            up: None,
            round_trip: RoundTrip::default(),
            secret: 0,
            reply: None,
            next_answer_ns: i64::MIN,
            paused: Paused::No,
            report: Report::default(),
            strangers: 0,
        }
    }

    /// An end that calls `to`. `takes` is the most audio it receives; `random` gives numbers nobody can guess.
    pub fn call(
        to: SocketAddr,
        ours: Description,
        takes: Takes,
        random: &mut dyn FnMut() -> u64,
    ) -> Result<Link, Refused> {
        let allowed = [Host::of(to)?].into();
        let caller = Caller {
            to,
            link: random(),
            call: random(),
            cookie: 0,
            next_ns: i64::MIN,
            calls: 0,
            slowly: false,
        };
        let mut link = Link::new(ours, takes, allowed, Role::Caller(caller));
        link.secret = random();
        Ok(link)
    }

    /// An end that listens, and answers only calls from the addresses
    /// `from` (the first [`MAX_ALLOWED`] of them), whatever their ports.
    pub fn listen(
        from: &[SocketAddr],
        ours: Description,
        takes: Takes,
        random: &mut dyn FnMut() -> u64,
    ) -> Result<Link, Refused> {
        let mut allowed = Vec::with_capacity(from.len().min(MAX_ALLOWED));
        for &address in from.iter().take(MAX_ALLOWED) {
            allowed.push(Host::of(address)?);
        }
        let mut link = Link::new(ours, takes, allowed, Role::Listener(None));
        link.secret = random();
        Ok(link)
    }

    /// The other end, while the link is up.
    pub fn far(&self) -> Option<&Description> {
        self.up.as_ref().map(|up| &up.far)
    }

    /// The other end's newest state, while the link is up.
    pub fn far_state(&self) -> Option<&State> {
        self.up.as_ref().map(|up| &up.far_state)
    }

    /// Where the link's packets are sent now, and the only place audio is
    /// taken from.
    pub fn path(&self) -> Option<SocketAddr> {
        self.up.as_ref().map(|up| up.path)
    }

    /// How long the other end has been silent, while the link is up.
    pub fn silent_ns(&self, now_ns: i64) -> Option<i64> {
        self.up.as_ref().map(|up| (now_ns - up.answered_ns).max(0))
    }

    /// The round trip, and how much it varies.
    pub fn round_trip_ns(&self) -> Option<(i64, i64)> {
        self.round_trip
            .smoothed
            .map(|smoothed| (smoothed, self.round_trip.varies))
    }

    /// Calls made with no answer since the last one, for an end that calls.
    pub fn calls(&self) -> Option<u32> {
        match &self.role {
            Role::Caller(caller) => Some(caller.calls),
            Role::Listener(_) => None,
        }
    }

    /// Datagrams from addresses that are not allowed, none of them
    /// answered.
    pub fn strangers(&self) -> u64 {
        self.strangers
    }

    /// What times this end's audio, for the other end. Counts the change if
    /// it is one.
    pub fn set_clock(&mut self, clock: ClockState) {
        let was = self.ours.clock;
        let changes = was.changes;
        if (ClockState { changes, ..clock }) != was {
            self.ours.clock = ClockState {
                changes: changes.wrapping_add(1),
                ..clock
            };
        }
    }

    /// What this end's next state messages say.
    pub fn set_state(&mut self, paused: Paused, report: Report) {
        self.paused = paused;
        self.report = report;
    }

    /// Whether a datagram from `from` may be looked at further. Counts it
    /// if not.
    pub fn allows(&mut self, from: SocketAddr) -> bool {
        let allowed = Host::of(from).is_ok_and(|host| self.allowed.contains(&host));
        self.strangers += !allowed as u64;
        allowed
    }

    fn answer(&mut self, now_ns: i64, to: SocketAddr, message: Message) {
        if now_ns >= self.next_answer_ns {
            self.next_answer_ns = now_ns + ANSWER_EVERY_NS;
            self.reply = Some((to, message));
        }
    }

    /// Takes one of the link's own messages ([`crate::wire::classify`]).
    pub fn receive(
        &mut self,
        now_ns: i64,
        from: SocketAddr,
        datagram: &[u8],
        random: &mut dyn FnMut() -> u64,
    ) -> Option<Event> {
        if !self.allows(from) {
            return None;
        }
        match Message::read(datagram)? {
            Message::Hello {
                link,
                call,
                cookie,
                from: far,
            } => self.hello(now_ns, from, link, call, cookie, far, random),
            Message::Challenge { call, cookie } => {
                if let Role::Caller(caller) = &mut self.role
                    && caller.call == call
                    && from == caller.to
                {
                    caller.cookie = cookie;
                    caller.next_ns = now_ns;
                }
                None
            }
            Message::Accept {
                call,
                session,
                from: far,
            } => {
                let Role::Caller(caller) = &mut self.role else {
                    return None;
                };
                if caller.call != call || caller.cookie == 0 || from != caller.to {
                    return None;
                }
                if self.up.as_ref().is_some_and(|up| up.call == call) {
                    return None;
                }
                if !self.takes.allows(&far) {
                    caller.slowly = true;
                    return Some(Event::Refused(Refusal::Format));
                }
                caller.calls = 0;
                caller.slowly = false;
                let link = caller.link;
                self.begin(now_ns, link, call, session, from, far);
                Some(Event::Up)
            }
            Message::Refuse { call, why } => {
                let Role::Caller(caller) = &mut self.role else {
                    return None;
                };
                if caller.call != call || from != caller.to {
                    return None;
                }
                caller.slowly = true;
                Some(Event::Refused(why))
            }
            Message::State { session, state } => self.state(now_ns, from, session, state, random),
            Message::Goodbye { session } => {
                let up = self.up.as_ref()?;
                if up.session != session || up.path != from {
                    return None;
                }
                self.up = None;
                self.call_again(random, true);
                Some(Event::Goodbye)
            }
            Message::PathCheck { probe, proof } => {
                let session = self.up.as_ref()?.session;
                if proof == prove(session, probe, Use::Check) {
                    let proof = prove(session, probe, Use::Answer);
                    self.answer(now_ns, from, Message::PathAnswer { probe, proof });
                }
                None
            }
            Message::PathAnswer { probe, proof } => {
                let up = self.up.as_mut()?;
                let (address, sent, _) = up.candidate?;
                if address != from
                    || sent != probe
                    || proof != prove(up.session, probe, Use::Answer)
                {
                    return None;
                }
                up.path = from;
                up.candidate = None;
                up.next_state_ns = now_ns;
                Some(Event::Moved)
            }
        }
    }

    fn begin(
        &mut self,
        now_ns: i64,
        link: u64,
        call: u64,
        session: u64,
        path: SocketAddr,
        far: Description,
    ) {
        let clock = far.clock;
        self.round_trip = RoundTrip::default();
        self.up = Some(Up {
            link,
            call,
            session,
            path,
            candidate: None,
            far,
            far_state: State {
                clock,
                ..State::default()
            },
            token: None,
            answered_ns: now_ns,
            number: 0,
            next_state_ns: now_ns,
        });
    }

    fn call_again(&mut self, random: &mut dyn FnMut() -> u64, slowly: bool) {
        if let Role::Caller(caller) = &mut self.role {
            caller.call = random();
            caller.cookie = 0;
            caller.calls = 0;
            caller.slowly = slowly;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn hello(
        &mut self,
        now_ns: i64,
        from: SocketAddr,
        link: u64,
        call: u64,
        cookie: u64,
        far: Description,
        random: &mut dyn FnMut() -> u64,
    ) -> Option<Event> {
        let Role::Listener(waiting) = &mut self.role else {
            return None;
        };
        if let Some(up) = &self.up {
            if up.call == call && up.path == from {
                // The answer was lost: the same again.
                let message = Message::Accept {
                    call,
                    session: up.session,
                    from: self.ours.clone(),
                };
                self.answer(now_ns, from, message);
                return None;
            }
            if up.link != link && now_ns - up.answered_ns < RECALL_NS {
                let why = Refusal::Busy;
                self.answer(now_ns, from, Message::Refuse { call, why });
                return None;
            }
        }
        let known = waiting
            .filter(|w| w.from == from && w.call == call && now_ns - w.since_ns < COOKIE_FOR_NS);
        match known {
            Some(known) if known.cookie == cookie => {
                if !self.takes.allows(&far) {
                    let why = Refusal::Format;
                    self.answer(now_ns, from, Message::Refuse { call, why });
                    return None;
                }
                *waiting = None;
                let session = random();
                let message = Message::Accept {
                    call,
                    session,
                    from: self.ours.clone(),
                };
                self.begin(now_ns, link, call, session, from, far);
                self.next_answer_ns = now_ns;
                self.answer(now_ns, from, message);
                Some(Event::Up)
            }
            _ => {
                let cookie = known.map_or_else(|| random().max(1), |known| known.cookie);
                if known.is_none() {
                    *waiting = Some(Waiting {
                        from,
                        call,
                        cookie,
                        since_ns: now_ns,
                    });
                }
                self.answer(now_ns, from, Message::Challenge { call, cookie });
                None
            }
        }
    }

    fn state(
        &mut self,
        now_ns: i64,
        from: SocketAddr,
        session: u64,
        state: State,
        random: &mut dyn FnMut() -> u64,
    ) -> Option<Event> {
        let secret = self.secret;
        let up = self.up.as_mut().filter(|up| up.session == session)?;
        let newer =
            up.token.is_none() || (state.number.wrapping_sub(up.far_state.number) as i32) > 0;
        if from != up.path {
            if newer {
                self.heard_elsewhere(now_ns, from, random);
            }
            return None;
        }
        if !newer {
            return None;
        }
        up.token = Some((state.token, now_ns));
        up.far_state = state;
        if let Some((token, held_us)) = state.echo {
            let gone = now_ns.wrapping_sub((token ^ secret) as i64);
            // Any other number was never a token of ours.
            if (0..SILENT_NS).contains(&gone) {
                up.answered_ns = now_ns;
                let trip = gone - held_us as i64 * 1000;
                if trip >= 0 {
                    self.round_trip.note(trip);
                }
            }
        }
        Some(Event::State)
    }

    /// Something of this link's (a state, or audio of its source) came from
    /// an allowed address that is not its path: asks whether the other end
    /// is there now. The path changes only when that is answered.
    pub fn heard_elsewhere(
        &mut self,
        now_ns: i64,
        from: SocketAddr,
        random: &mut dyn FnMut() -> u64,
    ) {
        let Some(up) = &mut self.up else {
            return;
        };
        let recent = up
            .candidate
            .is_some_and(|(_, _, asked)| now_ns - asked < PATH_CHECK_EVERY_NS);
        if from == up.path || recent {
            return;
        }
        let probe = random();
        let proof = prove(up.session, probe, Use::Check);
        up.candidate = Some((from, probe, now_ns));
        self.answer(now_ns, from, Message::PathCheck { probe, proof });
    }

    /// Ends the link if the other end has been silent for [`SILENT_NS`].
    pub fn tick(&mut self, now_ns: i64, random: &mut dyn FnMut() -> u64) -> Option<Event> {
        if self.silent_ns(now_ns)? < SILENT_NS {
            return None;
        }
        self.up = None;
        self.call_again(random, false);
        Some(Event::Silent)
    }

    /// The next datagram to send now, written into `out` (at least
    /// [`crate::wire::MAX_BYTES`]): its length and where to. Call it until
    /// it gives `None`.
    pub fn poll(
        &mut self,
        now_ns: i64,
        out: &mut [u8],
        random: &mut dyn FnMut() -> u64,
    ) -> Option<(usize, SocketAddr)> {
        if let Some((to, message)) = self.reply.take() {
            return Some((message.write(out), to));
        }
        if let Some(up) = &mut self.up
            && now_ns >= up.next_state_ns
        {
            up.next_state_ns = now_ns + STATE_EVERY_NS;
            up.number = up.number.wrapping_add(1);
            let state = State {
                number: up.number,
                token: now_ns as u64 ^ self.secret,
                echo: up
                    .token
                    .map(|(token, at)| (token, ((now_ns - at) / 1000).clamp(0, 60_000_000) as u32)),
                clock: self.ours.clock,
                paused: self.paused,
                report: self.report,
            };
            let message = Message::State {
                session: up.session,
                state,
            };
            return Some((message.write(out), up.path));
        }
        let heard_lately = self
            .silent_ns(now_ns)
            .is_some_and(|silent| silent < RECALL_NS);
        let up_call = self.up.as_ref().map(|up| up.call);
        let Role::Caller(caller) = &mut self.role else {
            return None;
        };
        if heard_lately {
            caller.calls = 0;
            return None;
        }
        if now_ns < caller.next_ns {
            return None;
        }
        if up_call == Some(caller.call) {
            caller.call = random();
            caller.cookie = 0;
        }
        let every = if caller.slowly || caller.calls >= CALLS_FAST {
            CALL_SLOWLY_NS
        } else {
            CALL_EVERY_NS
        };
        caller.next_ns = now_ns + every;
        caller.calls = caller.calls.saturating_add(1);
        let message = Message::Hello {
            link: caller.link,
            call: caller.call,
            cookie: caller.cookie,
            from: self.ours.clone(),
        };
        let length = message.write(out);
        debug_assert_eq!(length, HELLO_BYTES);
        Some((length, caller.to))
    }

    /// Leaves the link: the goodbye to send, if it is up.
    pub fn leave(&mut self, out: &mut [u8]) -> Option<(usize, SocketAddr)> {
        let up = self.up.take()?;
        let message = Message::Goodbye {
            session: up.session,
        };
        Some((message.write(out), up.path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{Format, MAX_BYTES, Pcm};
    use std::vec;

    const TAKES: Takes = Takes {
        channels: 8,
        samples_per_second: 8 * 48_000,
    };
    const A: &str = "127.0.0.1:4000";
    const B: &str = "127.0.1.2:5010";

    fn at(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    fn random(seed: u64) -> impl FnMut() -> u64 {
        let mut state = seed;
        move || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(99);
            state ^ state >> 31
        }
    }

    fn describe(name: &str, channels: u16) -> Description {
        Description {
            name: name.into(),
            sends: (channels > 0).then_some(Format {
                pcm: Pcm::L24,
                channels,
                sample_rate: 48_000,
                frames: 48,
                payload_type: 97,
                ssrc: channels as u32,
            }),
            clock: ClockState::default(),
        }
    }

    /// Two ends and a line between them.
    struct Pair {
        a: Link,
        b: Link,
        a_at: SocketAddr,
        now: i64,
        delay: i64,
        up: bool,
        wire: Vec<(i64, bool, SocketAddr, Vec<u8>)>,
        events: Vec<(char, Event)>,
        random: std::boxed::Box<dyn FnMut() -> u64>,
    }

    impl Pair {
        fn new() -> Pair {
            let mut random = random(7);
            Pair {
                a: Link::call(at(B), describe("A", 2), TAKES, &mut random).unwrap(),
                b: Link::listen(&[at(A)], describe("B", 1), TAKES, &mut random).unwrap(),
                a_at: at(A),
                now: 0,
                delay: 20 * MS,
                up: true,
                wire: Vec::new(),
                events: Vec::new(),
                random: std::boxed::Box::new(random),
            }
        }

        fn run(&mut self, ms: i64) {
            for _ in 0..ms {
                self.now += MS;
                let mut out = [0; MAX_BYTES];
                while let Some((length, to)) = self.a.poll(self.now, &mut out, &mut self.random) {
                    assert_eq!(to, at(B));
                    if self.up {
                        let due = self.now + self.delay;
                        self.wire.push((due, true, self.a_at, out[..length].into()));
                    }
                }
                while let Some((length, to)) = self.b.poll(self.now, &mut out, &mut self.random) {
                    if self.up && to == self.a_at {
                        let due = self.now + self.delay;
                        self.wire.push((due, false, at(B), out[..length].into()));
                    }
                }
                let now = self.now;
                let (due, later) = self.wire.drain(..).partition(|(due, ..)| *due <= now);
                self.wire = later;
                let due: Vec<_> = due;
                for (_, to_b, from, bytes) in due {
                    let (end, name) = match to_b {
                        true => (&mut self.b, 'b'),
                        false => (&mut self.a, 'a'),
                    };
                    if let Some(event) = end.receive(now, from, &bytes, &mut self.random)
                        && event != Event::State
                    {
                        self.events.push((name, event));
                    }
                }
                for (end, name) in [(&mut self.a, 'a'), (&mut self.b, 'b')] {
                    if let Some(event) = end.tick(now, &mut self.random) {
                        self.events.push((name, event));
                    }
                }
            }
        }

        fn take(&mut self) -> Vec<(char, Event)> {
            std::mem::take(&mut self.events)
        }
    }

    #[test]
    fn a_call_is_answered_and_each_end_knows_the_other() {
        let mut pair = Pair::new();
        pair.run(1000);
        assert_eq!(pair.take(), [('b', Event::Up), ('a', Event::Up)]);
        assert_eq!(pair.a.far().unwrap().name, "B");
        assert_eq!(pair.b.far().unwrap().sends.unwrap().channels, 2);
        let (trip, varies) = pair.a.round_trip_ns().unwrap();
        assert!((trip - 40 * MS).abs() <= 3 * MS, "{trip}");
        assert!(varies < 25 * MS);
        assert_eq!(pair.b.path(), Some(at(A)));
    }

    #[test]
    fn public_addresses_are_refused_both_ways() {
        let mut random = random(1);
        for public in [
            "8.8.8.8:5010",
            "[2606:4700::1]:5010",
            "[::ffff:8.8.8.8]:5010",
        ] {
            let public = at(public);
            assert!(Link::call(public, describe("A", 2), TAKES, &mut random).is_err());
            assert!(Link::listen(&[public], describe("A", 2), TAKES, &mut random).is_err());
        }
    }

    #[test]
    fn a_stranger_gets_no_answer_and_leaves_no_trace() {
        let mut random = random(1);
        let mut b = Link::listen(&[at(A)], describe("B", 1), TAKES, &mut random).unwrap();
        let mut hello = [0; MAX_BYTES];
        let mut out = [0; MAX_BYTES];
        for n in 0..1000u32 {
            let message = Message::Hello {
                link: n as u64,
                call: n as u64,
                cookie: 0,
                from: describe("X", 2),
            };
            let length = message.write(&mut hello);
            for stranger in ["127.0.0.2:4000", "8.8.8.8:4000"] {
                b.receive(n as i64 * MS, at(stranger), &hello[..length], &mut random);
                assert_eq!(b.poll(n as i64 * MS, &mut out, &mut random), None);
            }
        }
        assert_eq!(b.strangers(), 2000);
        assert!(matches!(b.role, Role::Listener(None)));
    }

    #[test]
    fn a_forged_source_makes_it_send_less_than_was_sent_and_no_audio() {
        let mut random = random(1);
        let mut b = Link::listen(&[at(A)], describe("B", 1), TAKES, &mut random).unwrap();
        let mut hello = [0; MAX_BYTES];
        let mut out = [0; MAX_BYTES];
        let (mut came, mut went) = (0, 0);
        // A minute of a thousand hellos a second, with cookies guessed.
        for n in 0..60_000u64 {
            let now = n as i64 * MS;
            let message = Message::Hello {
                link: 1,
                call: 1,
                cookie: n,
                from: describe("X", 2),
            };
            came += message.write(&mut hello);
            assert_eq!(b.receive(now, at(A), &hello, &mut random), None);
            while let Some((length, _)) = b.poll(now, &mut out, &mut random) {
                went += length;
            }
        }
        assert_eq!(b.path(), None, "so nothing else is sent");
        assert!(went * 50 < came, "{went} for {came}");
    }

    #[test]
    fn too_many_channels_are_refused() {
        let mut pair = Pair::new();
        pair.b.takes = Takes::new(1, 48_000);
        pair.run(3000);
        assert_eq!(pair.take()[0], ('a', Event::Refused(Refusal::Format)));
        assert!(pair.b.path().is_none());
    }

    #[test]
    fn a_rate_can_not_ask_for_more_than_the_channels_may() {
        let far = |channels, sample_rate| Description {
            sends: describe("", channels).sends.map(|format| Format {
                sample_rate,
                frames: (sample_rate / 1000) as u16,
                ..format
            }),
            ..Description::default()
        };
        assert!(TAKES.allows(&far(8, 48_000)));
        assert!(TAKES.allows(&far(4, 96_000)));
        assert!(TAKES.allows(&far(2, 192_000)));
        assert!(!TAKES.allows(&far(1, 50_000)));
        let two = Takes::new(2, 48_000);
        assert!(two.allows(&far(1, 96_000)));
        assert!(!two.allows(&far(2, 96_000)));
        assert!(!two.allows(&far(1, 192_000)));
    }

    #[test]
    fn a_second_caller_hears_busy_and_an_idle_link_gives_way() {
        let mut pair = Pair::new();
        pair.b.allowed.push(Host::of(at("127.0.0.9:1")).unwrap());
        pair.run(1000);
        let mut random = random(77);
        let mut c = Link::call(at(B), describe("C", 1), TAKES, &mut random).unwrap();
        let mut heard = Vec::new();
        let mut out = [0; MAX_BYTES];
        for step in 0..130 {
            if step == 20 {
                pair.up = false;
            }
            pair.run(100);
            while let Some((length, _)) = c.poll(pair.now, &mut out, &mut random) {
                pair.b.receive(
                    pair.now,
                    at("127.0.0.9:1"),
                    &out[..length],
                    &mut pair.random,
                );
                if let Some((length, to)) = pair.b.poll(pair.now, &mut out, &mut pair.random)
                    && to == at("127.0.0.9:1")
                    && let Some(event) = c.receive(pair.now, at(B), &out[..length], &mut random)
                {
                    heard.push(event);
                }
            }
        }
        assert_eq!(heard[0], Event::Refused(Refusal::Busy));
        assert!(heard.contains(&Event::Up));
        assert_eq!(pair.b.far().unwrap().name, "C");
    }

    #[test]
    fn a_cut_line_is_kept_and_a_long_one_is_called_again() {
        let mut pair = Pair::new();
        pair.run(1000);
        pair.take();
        pair.up = false;
        pair.run(20_000);
        assert!(pair.take().is_empty());
        pair.up = true;
        pair.run(1_500);
        assert!(pair.a.silent_ns(pair.now).unwrap() < 300 * MS);
        pair.take();

        pair.up = false;
        pair.run(40_000);
        let ended = pair.take();
        assert!(ended.contains(&('a', Event::Silent)) && ended.contains(&('b', Event::Silent)));
        assert_eq!(pair.a.path(), None);
        pair.up = true;
        pair.run(1_500);
        assert_eq!(pair.take(), [('b', Event::Up), ('a', Event::Up)]);
    }

    #[test]
    fn the_path_may_change_and_is_checked_before_it_is_used() {
        let mut pair = Pair::new();
        pair.run(1000);
        pair.take();
        let session = pair.b.up.as_ref().unwrap().session;
        // The same machine from another port, as a router's mapping gives.
        pair.a_at = at("127.0.0.1:4999");
        pair.run(500);
        assert_eq!(pair.take(), [('b', Event::Moved)]);
        assert_eq!(pair.b.path(), Some(at("127.0.0.1:4999")));
        assert_eq!(pair.b.up.as_ref().unwrap().session, session);
        // To another address only if that is allowed too.
        pair.a_at = at("127.0.0.7:4000");
        pair.run(500);
        assert!(pair.take().is_empty());
        pair.b.allowed.push(Host::of(at("127.0.0.7:4000")).unwrap());
        pair.run(500);
        assert_eq!(pair.take(), [('b', Event::Moved)]);
    }

    #[test]
    fn a_state_replayed_from_elsewhere_does_not_move_the_link() {
        let mut pair = Pair::new();
        pair.run(1000);
        let up = pair.b.up.as_ref().unwrap();
        let mut state = up.far_state;
        state.number += 100;
        let message = Message::State {
            session: up.session,
            state,
        };
        let mut out = [0; MAX_BYTES];
        let length = message.write(&mut out);
        pair.b.receive(
            pair.now,
            at("127.0.0.1:9"),
            &out[..length],
            &mut pair.random,
        );
        // The check goes to that port, where nobody answers it.
        pair.run(1000);
        assert_eq!(pair.b.path(), Some(at(A)));
    }

    #[test]
    fn a_path_check_does_not_tell_the_links_number() {
        let mut pair = Pair::new();
        pair.run(1000);
        let session = pair.b.up.as_ref().unwrap().session;
        // Someone at an allowed address who knows only the audio's source
        // number draws a check, and can neither read the number in it nor
        // answer it.
        let elsewhere = at("127.0.0.1:9");
        let mut out = [0; MAX_BYTES];
        pair.b
            .heard_elsewhere(pair.now, elsewhere, &mut pair.random);
        let (length, to) = pair.b.poll(pair.now, &mut out, &mut pair.random).unwrap();
        assert_eq!(to, elsewhere);
        assert!(!out[..length].windows(8).any(|w| w == session.to_be_bytes()));
        let Some(Message::PathCheck { probe, proof }) = Message::read(&out[..length]) else {
            panic!("no check");
        };
        for guess in [proof, 0, session ^ 1] {
            let proof = guess;
            let length = Message::PathAnswer { probe, proof }.write(&mut out);
            let event = pair
                .b
                .receive(pair.now, elsewhere, &out[..length], &mut pair.random);
            assert_eq!(event, None);
        }
        assert_eq!(pair.b.path(), Some(at(A)));
    }

    #[test]
    fn a_goodbye_ends_it_and_the_caller_calls_slowly() {
        let mut pair = Pair::new();
        pair.run(1000);
        pair.take();
        let mut out = [0; MAX_BYTES];
        let (length, to) = pair.b.leave(&mut out).unwrap();
        assert_eq!(to, at(A));
        let event = pair
            .a
            .receive(pair.now, at(B), &out[..length], &mut pair.random);
        assert_eq!(event, Some(Event::Goodbye));
        assert_eq!(pair.a.path(), None);
        assert_eq!(pair.b.leave(&mut out), None);
    }

    #[test]
    fn a_clock_change_is_counted_once_and_told() {
        let mut pair = Pair::new();
        pair.run(1000);
        let clock = ClockState {
            ptp: true,
            traceable: true,
            ..ClockState::default()
        };
        pair.a.set_clock(clock);
        pair.a.set_clock(clock);
        pair.run(500);
        let far = pair.b.far_state().unwrap().clock;
        assert!(far.traceable);
        assert_eq!(far.changes, 1);
    }

    #[test]
    fn a_token_nobody_was_given_does_not_keep_the_link_up() {
        let mut pair = Pair::new();
        pair.run(1000);
        pair.up = false;
        let up = pair.b.up.as_ref().unwrap();
        let (session, mut state) = (up.session, up.far_state);
        let mut out = [0; MAX_BYTES];
        for _ in 0..400 {
            state.number += 1;
            state.echo = Some((12_345, 0));
            let length = Message::State { session, state }.write(&mut out);
            pair.b
                .receive(pair.now, at(A), &out[..length], &mut pair.random);
            pair.run(100);
        }
        assert_eq!(pair.b.path(), None, "consent ran out");
    }

    #[test]
    fn many_allowed_addresses_are_cut() {
        let many = vec![at(A); 100];
        let link = Link::listen(&many, describe("B", 0), TAKES, &mut random(3)).unwrap();
        assert_eq!(link.allowed.len(), MAX_ALLOWED);
    }
}
