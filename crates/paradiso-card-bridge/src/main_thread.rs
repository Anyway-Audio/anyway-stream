// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The main thread of a program that owns the card (`paradiso card` is one):
//! finds the mapping's streams,
//! starts and stops their receive sessions, gives the card a stream's own
//! clock or the PTP service's, takes over PTP when it locks late and opens
//! the sends again under it. It tells the real-time thread what to do
//! through [`ToEngine`] commands and drops what that thread hands back.
//! It prints nothing: what it has to say is kept, in order, as [`Told`]s for
//! the program to word ([`Main::take_told`]).
//!
//! What it uses of the network is behind [`Network`] and [`Session`], so that
//! its decisions run against fakes in the tests below; the program's own
//! are its to write.

use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::Arc;

use paradiso::clock::{ClockModel, ClockSource};
use paradiso::proto::sdp::StreamInfo;
use paradiso::receive_session::{ReceiveOptions, Timing};
use paradiso::receiver::ReceiverStats;

use crate::line::InputFeed;
use crate::rt::{Clock, Outbox, Returned, ToEngine};
use crate::rules::{
    may_hear, names_our_ptp, noisy, predict_timing, CardClock, Hearing, LateLock, LatePtp, Offer,
    Silence,
};
use crate::Span;

/// After a stream was started and dropped (the lock changed between asking
/// and starting), it is not asked again for this long.
pub const HOLD_OFF_NS: i64 = 2_000_000_000;
/// A receive with no packet for this long is dropped and joined again.
pub const QUIET_NS: i64 = 5_000_000_000;
/// How long the main thread waits for the old sends to come back from the
/// real-time thread after a takeover before it opens the new ones anyway.
pub const SENDS_BACK_NS: i64 = 2_000_000_000;
/// After a reopen of the sends failed, the wait before the next try: it
/// doubles with each failure, up to [`REOPEN_MOST_WAIT_NS`].
pub const REOPEN_FIRST_WAIT_NS: i64 = 1_000_000_000;
pub const REOPEN_MOST_WAIT_NS: i64 = 30_000_000_000;

/// What the main thread uses of the network: the PTP service (if there is
/// one), the streams found, and the sessions it starts.
pub trait Network {
    type Session: Session;
    /// One send, as the real-time thread drives it.
    type Send: Superseded;
    /// Whether there is a PTP service at all.
    fn has_ptp(&self) -> bool;
    /// The PTP service's model, while it is locked.
    fn ptp_model(&self) -> Option<ClockModel>;
    /// The PTP service's jitter now; 0 with no service.
    fn ptp_jitter_ns(&self) -> f64;
    /// The grandmaster the PTP service follows, as printed.
    fn ptp_grandmaster(&self) -> String;
    /// The PTP service as a clock for the card; none with no service.
    fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>>;
    /// The stream found for this name, if one is.
    fn find(&self, name: &str) -> Option<StreamInfo>;
    /// Starts receiving `stream`, timed by the PTP service if `with_ptp`.
    fn start(
        &mut self,
        stream: &StreamInfo,
        with_ptp: bool,
        options: ReceiveOptions,
    ) -> Result<Self::Session, String>;
    /// Opens the mapping's sends under the PTP service, on `model`.
    fn open_sends(&mut self, model: ClockModel) -> Result<Vec<Self::Send>, String>;
}

/// A receive session, as the main thread uses it.
pub trait Session {
    /// Whether it is timed by the PTP service (else by its own packets).
    fn timing_is_ptp(&self) -> bool;
    fn stats(&self) -> ReceiverStats;
    /// When its latest packet came (local nanoseconds), if one has.
    fn last_packet_ns(&self) -> Option<i64>;
    /// Its receiving thread has ended.
    fn stopped(&self) -> bool;
    /// Its own clock has settled.
    fn settled(&self) -> bool;
    /// Its own clock.
    fn clock(&self) -> Arc<dyn ClockSource>;
    /// Its place on the card, on channels `range`.
    fn feed(&self, range: Span) -> InputFeed;
}

/// A send that newer sends with the same session ids have replaced.
pub trait Superseded {
    /// Lets it go without withdrawing its announcement: the withdrawal
    /// carries the same session id as the newer announcement, and could
    /// make a receiver drop that.
    fn leave_announced(&mut self);
}

/// A stream refused, and what it was refused under.
pub struct Refusal {
    pub stream: StreamInfo,
    pub card: CardClock,
    /// The PTP lock was too noisy to time a stream by.
    pub noisy: bool,
}

/// Whether to ask again about a stream: not while held off, and not while
/// the stream, the card's clock and the lock's quality are those it was
/// refused under.
pub fn ask_again(
    refused: Option<&Refusal>,
    stream: &StreamInfo,
    card: CardClock,
    noisy: bool,
    hold_until: i64,
    now: i64,
) -> bool {
    if now < hold_until {
        return false;
    }
    refused.is_none_or(|r| r.stream != *stream || r.card != card || r.noisy != noisy)
}

/// Whether to stop waiting for the old sends, asked for back at `asked_ns`:
/// the real-time thread may be held up (waiting for the card, say). Opening
/// the new ones without them is safe: the real-time thread takes the
/// commands in order, so it has let go of the old sends (`ToEngine::Sends`
/// of none) before it drives the new.
pub fn stop_waiting_for_sends(asked_ns: i64, now_ns: i64) -> bool {
    now_ns - asked_ns >= SENDS_BACK_NS
}

/// What the main thread has to tell, in the order it happened: the data
/// behind each line the program prints, not the words.
#[derive(Clone, Debug, PartialEq)]
pub enum Told {
    /// Receive `name` is silent on its channels `range`, and why; `found`
    /// is the stream found for it, if one was. Told once for each reason.
    Silent {
        name: String,
        found: Option<StreamInfo>,
        range: Span,
        silence: Silence,
    },
    /// A PTP lock heard after the start is too unsteady to follow; the
    /// card stays on `kept`. Told once.
    LateLockTooNoisy { jitter_ns: f64, kept: CardClock },
    /// PTP took the card's clock during the run (from `grandmaster`); the
    /// streams are joined again, and the sends, if there are, withdrawn to be
    /// announced again.
    TookPtp {
        grandmaster: String,
        has_sends: bool,
    },
    /// The old sends did not come back from the real-time thread within
    /// [`SENDS_BACK_NS`]: the new ones are opened anyway.
    SendsNotBack,
    /// The sends were opened again under PTP.
    SendsReopened,
    /// The sends just reopened are timed by a PTP lock noisier than
    /// receives accept.
    SendsOnNoisyLock { jitter_ns: f64 },
    /// The sends could not be opened again under PTP: tried again in
    /// `wait_ns`.
    ReopenFailed { error: String, wait_ns: i64 },
    /// `stream` is received onto `range`; `as_clock`: the card will follow
    /// its own clock once it settles.
    Receiving {
        stream: StreamInfo,
        range: Span,
        as_clock: bool,
    },
    /// Receive `name`'s packets arrive again.
    PacketsAgain { name: String },
    /// The card follows the own clock of receive `name`.
    FollowsStream { name: String },
}

/// Where the sends are in being reopened under PTP.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reopen {
    No,
    /// Asked the real-time thread for them back at this local time.
    Withdrawing {
        asked_ns: i64,
    },
    /// Withdrawn: open them again once PTP gives a model, not before
    /// `next_try_ns`; `wait_ns` after that if this try fails.
    Due {
        next_try_ns: i64,
        wait_ns: i64,
    },
}

impl Reopen {
    fn due_now(now: i64) -> Reopen {
        Reopen::Due {
            next_try_ns: now,
            wait_ns: REOPEN_FIRST_WAIT_NS,
        }
    }
}

/// One receive of the mapping.
pub struct Receive<S> {
    pub name: String,
    pub range: Span,
    pub running: Option<Running<S>>,
    pub silence: Silence,
    /// The stream last refused and what it was refused under: asked again
    /// only when one of them changes.
    pub refused: Option<Refusal>,
    /// Not asked again before this local time.
    pub hold_until: i64,
    /// The reason last told, so each is told once.
    pub told: Option<Silence>,
    /// Its packets stopped: it is joined again quietly until they return.
    pub rejoining: bool,
    pub last: ReceiverStats,
}

impl<S> Receive<S> {
    pub fn new(name: String, range: Span) -> Receive<S> {
        Receive {
            name,
            range,
            running: None,
            silence: Silence::NotFound,
            refused: None,
            hold_until: 0,
            told: None,
            rejoining: false,
            last: ReceiverStats::default(),
        }
    }

    /// Leaves the receive silent; gives why to tell, once for each reason.
    /// `found` is the stream found for it, if one was.
    #[must_use]
    fn silent(&mut self, silence: Silence, found: Option<&StreamInfo>) -> Option<Told> {
        let told = (self.told.as_ref() != Some(&silence)).then(|| {
            self.told = Some(silence.clone());
            Told::Silent {
                name: self.name.clone(),
                found: found.cloned(),
                range: self.range,
                silence: silence.clone(),
            }
        });
        self.silence = silence;
        told
    }
}

pub struct Running<S> {
    pub session: S,
    pub started_ns: i64,
    /// On the card.
    pub fed: bool,
    /// Its own clock is to time the card once settled.
    pub as_clock: bool,
}

/// What the main thread keeps.
pub struct Main<N: Network> {
    pub net: N,
    pub domain: u8,
    pub options: ReceiveOptions,
    pub clock: CardClock,
    /// The receive whose own clock times the card.
    pub clock_owner: Option<usize>,
    pub receives: Vec<Receive<N::Session>>,
    pub to_engine: SyncSender<ToEngine<N::Send>>,
    pub outbox: Outbox<N::Send>,
    pub has_sends: bool,
    pub reopen: Reopen,
    pub late_ptp: LatePtp,
    /// Old sends that came back after the new ones were opened: kept, not
    /// dropped, until the end of the run (see [`Main::let_go_superseded`]).
    pub superseded: Vec<N::Send>,
    /// What there is to tell, in order, until taken ([`Main::take_told`]).
    pub to_tell: Vec<Told>,
}

impl<N: Network> Main<N> {
    pub fn new(
        net: N,
        domain: u8,
        options: ReceiveOptions,
        clock: CardClock,
        receives: Vec<Receive<N::Session>>,
        to_engine: SyncSender<ToEngine<N::Send>>,
        has_sends: bool,
    ) -> Main<N> {
        Main {
            net,
            domain,
            options,
            clock,
            clock_owner: None,
            receives,
            to_engine,
            outbox: Outbox::new(),
            has_sends,
            reopen: Reopen::No,
            late_ptp: LatePtp::default(),
            superseded: Vec::new(),
            to_tell: Vec::new(),
        }
    }

    /// What there was to tell since last taken, in order; the program words
    /// and prints it after each call that may tell something
    /// ([`Main::housekeeping`], [`Main::look_after`] and the calls they make).
    pub fn take_told(&mut self) -> Vec<Told> {
        std::mem::take(&mut self.to_tell)
    }

    /// Hands a command to the real-time thread: now if the queue has room,
    /// else on a later pass, after those before it.
    pub fn tell(&mut self, command: ToEngine<N::Send>) {
        self.outbox.push(command);
        self.outbox.flush(&self.to_engine);
    }

    /// One pass's work before the receives are looked after: drops what
    /// the real-time thread handed back, judges a late PTP lock, reopens
    /// the sends when due, and sends what the outbox holds.
    pub fn housekeeping(&mut self, returned: &Receiver<Returned<N::Send>>, now: i64) {
        while let Ok(item) = returned.try_recv() {
            self.take_back(item);
        }
        self.watch_late_ptp(now);
        self.reopen_sends(now);
        self.outbox.flush(&self.to_engine);
    }

    /// Drops something the real-time thread let go of. Old sends that come
    /// back while the new ones are awaited are withdrawn as they drop; old
    /// sends that come back after the new ones were opened are kept, not
    /// withdrawn (their withdrawal could take the new announcement down),
    /// until the end of the run. The real-time thread hands sends back one
    /// by one, in slot order ([`Returned::Send`]); a list of them is taken
    /// in its order too.
    pub fn take_back(&mut self, item: Returned<N::Send>) {
        match item {
            Returned::Send(old) => self.take_back_send(old),
            Returned::Sends(old) => {
                for old in old {
                    self.take_back_send(old);
                }
            }
            Returned::Feed(_) | Returned::Clock(_) => {}
        }
    }

    fn take_back_send(&mut self, old: N::Send) {
        match self.reopen {
            Reopen::Withdrawing { .. } => self.reopen = Reopen::due_now(i64::MIN),
            Reopen::Due { .. } => {}
            Reopen::No => self.superseded.push(old),
        }
    }

    /// At the end of the run, once the real-time thread has dropped (and so
    /// withdrawn) the new sends: lets go of the old sends kept by
    /// [`Main::take_back`]. `announced(i)` says whether send `i`'s new
    /// session was announced. If it was, the old one is left announced: the
    /// new one's withdrawal, with the same session id, has taken the stream
    /// down. If it never was (the run ended before its first packet), the
    /// old one is withdrawn, or it would stay listed until each receiver's
    /// announcement timeout.
    pub fn let_go_superseded(&mut self, announced: impl Fn(usize) -> bool) {
        for (index, mut send) in self.superseded.drain(..).enumerate() {
            if announced(index) {
                send.leave_announced();
            }
        }
    }

    /// A PTP lock heard after the start takes the card's clock only once
    /// steady enough to follow; a noisy one is told of once.
    pub fn watch_late_ptp(&mut self, now: i64) {
        if self.clock == CardClock::Ptp || !self.net.has_ptp() {
            return;
        }
        let locked = self.net.ptp_model().is_some();
        match self.late_ptp.judge(locked, self.net.ptp_jitter_ns(), now) {
            LateLock::Take => self.take_ptp(now),
            LateLock::TooNoisy { jitter_ns } => self.to_tell.push(Told::LateLockTooNoisy {
                jitter_ns,
                kept: self.clock,
            }),
            LateLock::Wait => {}
        }
    }

    /// PTP locked during a run that started without it: the card moves to
    /// PTP and every receive is started again under it.
    pub fn take_ptp(&mut self, now: i64) {
        let Some(source) = self.net.ptp_clock() else {
            return;
        };
        let grandmaster = self.net.ptp_grandmaster();
        self.tell(ToEngine::Clock(Clock::Source(source)));
        if self.has_sends {
            self.tell(ToEngine::Sends(Vec::new()));
            self.reopen = Reopen::Withdrawing { asked_ns: now };
        }
        self.clock = CardClock::Ptp;
        self.clock_owner = None;
        for receive in &mut self.receives {
            receive.running = None;
            receive.refused = None;
            receive.hold_until = 0;
            receive.rejoining = false;
            receive.silence = Silence::NotFound;
        }
        self.to_tell.push(Told::TookPtp {
            grandmaster,
            has_sends: self.has_sends,
        });
    }

    /// Opens the sends again under PTP once the old ones are back (or were
    /// waited for long enough) and PTP gives a model. A failed open is told
    /// of and tried again later, waiting longer each time; the receives
    /// carry on meanwhile.
    pub fn reopen_sends(&mut self, now: i64) {
        if let Reopen::Withdrawing { asked_ns } = self.reopen {
            if stop_waiting_for_sends(asked_ns, now) {
                self.to_tell.push(Told::SendsNotBack);
                self.reopen = Reopen::due_now(now);
            }
        }
        let Reopen::Due {
            next_try_ns,
            wait_ns,
        } = self.reopen
        else {
            return;
        };
        if now < next_try_ns {
            return;
        }
        let Some(model) = self.net.ptp_model() else {
            return;
        };
        match self.net.open_sends(model) {
            Ok(sends) => {
                self.to_tell.push(Told::SendsReopened);
                let jitter_ns = self.net.ptp_jitter_ns();
                if noisy(jitter_ns) {
                    self.to_tell.push(Told::SendsOnNoisyLock { jitter_ns });
                }
                self.tell(ToEngine::Sends(sends));
                self.reopen = Reopen::No;
            }
            Err(error) => {
                self.to_tell.push(Told::ReopenFailed { error, wait_ns });
                self.reopen = Reopen::Due {
                    next_try_ns: now + wait_ns,
                    wait_ns: (wait_ns * 2).min(REOPEN_MOST_WAIT_NS),
                };
            }
        }
    }

    /// Looks after receive `slot`: drops it when its packets stopped, gives
    /// the card its clock once settled, starts it when it is found.
    pub fn look_after(&mut self, slot: usize, now: i64) {
        if self.receives[slot].running.is_some() {
            self.check_running(slot, now);
            return;
        }
        let receive = &self.receives[slot];
        let Some(stream) = self.net.find(&receive.name) else {
            if receive.silence != Silence::Stopped {
                self.receives[slot].silence = Silence::NotFound;
            }
            return;
        };
        // Another stream's clock is about to time the card.
        let pending = self.receives.iter().any(|r| {
            r.running
                .as_ref()
                .is_some_and(|running| running.as_clock && !running.fed)
        });
        let card = match self.clock {
            CardClock::Waiting if pending => CardClock::Stream,
            clock => clock,
        };
        let locked = self.net.ptp_model().is_some();
        let jitter = self.net.ptp_jitter_ns();
        let noisy = locked && noisy(jitter);
        let receive = &self.receives[slot];
        if !ask_again(
            receive.refused.as_ref(),
            &stream,
            card,
            noisy,
            receive.hold_until,
            now,
        ) {
            return;
        }
        let timing = predict_timing(
            self.options.stream_clock,
            &stream.ref_clock,
            self.domain,
            locked,
            jitter,
        );
        let offer = Offer::new(stream.channels, stream.sample_rate, &stream.ref_clock);
        let range = self.receives[slot].range;
        let as_clock = match may_hear(range.size, offer, self.domain, card, &timing) {
            Hearing::Yes => false,
            Hearing::AsClock => true,
            Hearing::Later => return,
            Hearing::No(silence) => {
                let receive = &mut self.receives[slot];
                receive.refused = Some(Refusal {
                    stream: stream.clone(),
                    card,
                    noisy,
                });
                let told = receive.silent(silence, Some(&stream));
                self.to_tell.extend(told);
                return;
            }
        };
        let with_ptp = self.net.has_ptp() && names_our_ptp(&stream.ref_clock, self.domain);
        let session = match self.net.start(&stream, with_ptp, self.options) {
            Ok(session) => session,
            Err(error) => {
                let receive = &mut self.receives[slot];
                receive.refused = Some(Refusal {
                    stream: stream.clone(),
                    card,
                    noisy,
                });
                let told = receive.silent(Silence::Failed(error), Some(&stream));
                self.to_tell.extend(told);
                return;
            }
        };
        // The lock moved between asking and starting: drop it and ask again
        // after a while, so a lock flickering about the threshold does not
        // join and leave the stream every pass.
        if session.timing_is_ptp() != matches!(timing, Timing::Ptp) {
            self.receives[slot].hold_until = now + HOLD_OFF_NS;
            return;
        }
        let receive = &mut self.receives[slot];
        receive.last = session.stats();
        receive.refused = None;
        if !receive.rejoining {
            receive.told = None;
            self.to_tell.push(Told::Receiving {
                stream: stream.clone(),
                range,
                as_clock,
            });
        }
        let feed = (!as_clock).then(|| session.feed(range));
        receive.running = Some(Running {
            session,
            started_ns: now,
            fed: feed.is_some(),
            as_clock,
        });
        receive.silence = if as_clock {
            Silence::ClockSettling
        } else {
            Silence::NotFound
        };
        if let Some(feed) = feed {
            self.tell(ToEngine::Feed { slot, feed });
        }
    }

    fn check_running(&mut self, slot: usize, now: i64) {
        let Some(running) = &self.receives[slot].running else {
            return;
        };
        let since = running
            .session
            .last_packet_ns()
            .unwrap_or(running.started_ns)
            .max(running.started_ns);
        if running.session.stopped() || now - since > QUIET_NS {
            if running.fed {
                self.tell(ToEngine::Unfeed(slot));
            }
            if self.clock_owner == Some(slot) {
                self.tell(ToEngine::Clock(Clock::Held));
                self.clock = CardClock::Waiting;
                self.clock_owner = None;
            }
            let receive = &mut self.receives[slot];
            receive.running = None;
            receive.rejoining = true;
            let told = receive.silent(Silence::Stopped, None);
            self.to_tell.extend(told);
            return;
        }
        if self.receives[slot].rejoining && running.session.last_packet_ns().is_some() {
            let receive = &mut self.receives[slot];
            receive.rejoining = false;
            receive.told = None;
            self.to_tell.push(Told::PacketsAgain {
                name: receive.name.clone(),
            });
        }
        let Some(running) = &self.receives[slot].running else {
            return;
        };
        if running.as_clock && !running.fed {
            let clock = running.session.clock();
            if running.session.settled()
                && clock.clock().is_some()
                && self.clock == CardClock::Waiting
            {
                let feed = running.session.feed(self.receives[slot].range);
                self.tell(ToEngine::Clock(Clock::Source(clock)));
                self.tell(ToEngine::Feed { slot, feed });
                self.clock = CardClock::Stream;
                self.clock_owner = Some(slot);
                if let Some(running) = &mut self.receives[slot].running {
                    running.fed = true;
                }
                self.to_tell.push(Told::FollowsStream {
                    name: self.receives[slot].name.clone(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::net::Ipv4Addr;
    use std::rc::Rc;
    use std::sync::mpsc::sync_channel;

    use paradiso::clock::MediaClock;
    use paradiso::proto::pcm::Encoding;
    use paradiso::proto::sdp::RefClock;
    use paradiso::ring::ring;

    const S: i64 = 1_000_000_000;
    const T0: i64 = 100 * S;

    /// A clock that always gives the same model.
    struct Fixed(ClockModel);

    impl ClockSource for Fixed {
        fn clock(&self) -> Option<ClockModel> {
            Some(self.0)
        }
        fn try_clock(&self) -> Option<Option<ClockModel>> {
            Some(Some(self.0))
        }
    }

    fn model() -> ClockModel {
        ClockModel::fixed(0, 0)
    }

    /// What a fake session does, as the test sets it.
    #[derive(Default)]
    struct SessionState {
        last_packet_ns: Option<i64>,
        stopped: bool,
        settled: bool,
    }

    struct FakeSession {
        ptp: bool,
        state: Rc<RefCell<SessionState>>,
        clock: Arc<dyn ClockSource>,
    }

    impl Session for FakeSession {
        fn timing_is_ptp(&self) -> bool {
            self.ptp
        }
        fn stats(&self) -> ReceiverStats {
            ReceiverStats::default()
        }
        fn last_packet_ns(&self) -> Option<i64> {
            self.state.borrow().last_packet_ns
        }
        fn stopped(&self) -> bool {
            self.state.borrow().stopped
        }
        fn settled(&self) -> bool {
            self.state.borrow().settled
        }
        fn clock(&self) -> Arc<dyn ClockSource> {
            self.clock.clone()
        }
        fn feed(&self, range: Span) -> InputFeed {
            InputFeed::span(
                (range.first - 1) as usize,
                range.size as usize,
                ring(range.size as usize, 4_800).1,
                MediaClock {
                    sample_rate: 48_000,
                    offset: 0,
                },
                480,
            )
        }
    }

    /// A send; says whether it was let go without a withdrawal, and whether
    /// it was withdrawn (dropped without being let go).
    struct FakeSend {
        left_announced: Rc<Cell<bool>>,
        withdrawn: Rc<Cell<bool>>,
    }

    impl Superseded for FakeSend {
        fn leave_announced(&mut self) {
            self.left_announced.set(true);
        }
    }

    impl Drop for FakeSend {
        fn drop(&mut self) {
            if !self.left_announced.get() {
                self.withdrawn.set(true);
            }
        }
    }

    struct FakePtp {
        locked: bool,
        jitter_ns: f64,
        clock: Arc<dyn ClockSource>,
    }

    #[derive(Default)]
    struct FakeNet {
        ptp: Option<FakePtp>,
        streams: Vec<StreamInfo>,
        /// Each session started: (stream name, timed by the PTP service).
        starts: Vec<(String, bool)>,
        /// Each session's state, in the order started.
        sessions: Vec<Rc<RefCell<SessionState>>>,
        /// The clock of each stream-timed session, in the order started.
        clocks: Vec<Arc<dyn ClockSource>>,
        /// Sessions start timed otherwise than predicted (the lock moved).
        timing_flips: bool,
        /// Opens of the sends tried.
        opens: usize,
        /// Opens to fail before one succeeds.
        failing_opens: usize,
    }

    impl Network for FakeNet {
        type Session = FakeSession;
        type Send = FakeSend;
        fn has_ptp(&self) -> bool {
            self.ptp.is_some()
        }
        fn ptp_model(&self) -> Option<ClockModel> {
            self.ptp.as_ref().filter(|p| p.locked).map(|_| model())
        }
        fn ptp_jitter_ns(&self) -> f64 {
            self.ptp.as_ref().map_or(0.0, |p| p.jitter_ns)
        }
        fn ptp_grandmaster(&self) -> String {
            "00-00-00-ff-fe-00-00-01".into()
        }
        fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>> {
            self.ptp.as_ref().map(|p| p.clock.clone())
        }
        fn find(&self, name: &str) -> Option<StreamInfo> {
            self.streams.iter().find(|s| s.name == name).cloned()
        }
        fn start(
            &mut self,
            stream: &StreamInfo,
            with_ptp: bool,
            options: ReceiveOptions,
        ) -> Result<FakeSession, String> {
            let locked = self.ptp_model().is_some();
            let predicted = predict_timing(
                options.stream_clock,
                &stream.ref_clock,
                0,
                locked,
                self.ptp_jitter_ns(),
            );
            let ptp = matches!(predicted, Timing::Ptp) != self.timing_flips;
            let state = Rc::new(RefCell::new(SessionState::default()));
            let clock: Arc<dyn ClockSource> = Arc::new(Fixed(model()));
            self.starts.push((stream.name.clone(), with_ptp));
            self.sessions.push(state.clone());
            self.clocks.push(clock.clone());
            Ok(FakeSession { ptp, state, clock })
        }
        fn open_sends(&mut self, _: ClockModel) -> Result<Vec<FakeSend>, String> {
            self.opens += 1;
            if self.failing_opens > 0 {
                self.failing_opens -= 1;
                return Err("no route to the group".into());
            }
            Ok(vec![FakeSend {
                left_announced: Rc::default(),
                withdrawn: Rc::default(),
            }])
        }
    }

    fn stream(name: &str, channels: u16, version: u64, ref_clock: RefClock) -> StreamInfo {
        StreamInfo {
            name: name.into(),
            origin: Ipv4Addr::new(192, 0, 2, 1),
            session_id: 1,
            session_version: version,
            destination: Ipv4Addr::new(239, 69, 0, 1),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: 48_000,
            channels,
            frames_per_packet: 48,
            ref_clock,
            media_clock_offset: Some(0),
            source: None,
        }
    }

    fn ptp(locked: bool, jitter_ns: f64) -> Option<FakePtp> {
        Some(FakePtp {
            locked,
            jitter_ns,
            clock: Arc::new(Fixed(model())),
        })
    }

    struct Bench {
        main: Main<FakeNet>,
        commands: Receiver<ToEngine<FakeSend>>,
        back: SyncSender<Returned<FakeSend>>,
        returned: Receiver<Returned<FakeSend>>,
    }

    /// The receives are 2 channels each, on inputs 1-2, 3-4...
    fn bench(net: FakeNet, clock: CardClock, names: &[&str], has_sends: bool) -> Bench {
        let (to_engine, commands) = sync_channel(64);
        let (back, returned) = sync_channel(64);
        let receives = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let first = 2 * i as u32 + 1;
                Receive::new(name.to_string(), Span { first, size: 2 })
            })
            .collect();
        let main = Main::new(
            net,
            0,
            ReceiveOptions::default(),
            clock,
            receives,
            to_engine,
            has_sends,
        );
        Bench {
            main,
            commands,
            back,
            returned,
        }
    }

    impl Bench {
        /// One pass of the main loop at `now`.
        fn pass(&mut self, now: i64) {
            self.main.housekeeping(&self.returned, now);
            for slot in 0..self.main.receives.len() {
                self.main.look_after(slot, now);
            }
        }

        /// The commands sent since last asked, in words.
        fn sent(&self) -> Vec<String> {
            let mut said = Vec::new();
            while let Ok(command) = self.commands.try_recv() {
                said.push(match command {
                    ToEngine::Feed { slot, .. } => format!("feed {slot}"),
                    ToEngine::Unfeed(slot) => format!("unfeed {slot}"),
                    ToEngine::Clock(Clock::Source(_)) => "clock".into(),
                    ToEngine::Clock(Clock::Held) => "hold".into(),
                    ToEngine::Clock(_) => "other clock".into(),
                    ToEngine::Sends(sends) => format!("sends {}", sends.len()),
                    ToEngine::Send { slot, .. } => format!("send {slot}"),
                    ToEngine::Unsend(slot) => format!("unsend {slot}"),
                });
            }
            said
        }

        fn starts(&self) -> usize {
            self.main.net.starts.len()
        }
    }

    #[test]
    fn a_stream_that_cannot_be_heard_is_refused_once_with_the_reason() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 4, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        let want = Silence::Channels {
            stream: 4,
            range: 2,
        };
        let receive = &b.main.receives[0];
        assert_eq!(receive.silence, want);
        assert_eq!(receive.told, Some(want.clone()));
        assert!(receive.refused.is_some());
        assert_eq!(
            b.main.take_told(),
            [Told::Silent {
                name: "A".into(),
                found: Some(stream("A", 4, 1, RefClock::PtpTraceable)),
                range: Span { first: 1, size: 2 },
                silence: want.clone(),
            }]
        );
        // Asked about again and again, it is neither started nor told again.
        for s in 1..10 {
            b.pass(T0 + s * S);
        }
        assert_eq!(b.starts(), 0);
        assert_eq!(b.main.receives[0].told, Some(want));
        assert!(b.main.take_told().is_empty());
        assert!(b.sent().is_empty());
    }

    #[test]
    fn a_refused_stream_is_asked_again_when_its_description_or_the_lock_changes() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 4, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.starts(), 0);
        // A new version of the description, with the range's two channels.
        b.main.net.streams = vec![stream("A", 2, 2, RefClock::PtpTraceable)];
        b.pass(T0 + S);
        assert_eq!(b.starts(), 1);
        assert_eq!(b.sent(), ["feed 0"]);

        // Refused for a noisy lock; asked again once the lock is steady.
        let net = FakeNet {
            ptp: ptp(true, 2_000_000.0),
            streams: vec![stream("B", 2, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["B"], false);
        b.pass(T0);
        assert!(matches!(
            b.main.receives[0].silence,
            Silence::OffClock { .. }
        ));
        b.pass(T0 + S);
        assert_eq!(b.starts(), 0);
        b.main.net.ptp = ptp(true, 1_000.0);
        b.pass(T0 + 2 * S);
        assert_eq!(b.main.net.starts, [("B".to_string(), true)]);
        assert!(b.main.receives[0].running.is_some());
    }

    #[test]
    fn a_stream_started_on_a_lock_that_moved_is_held_off_before_it_is_asked_again() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            timing_flips: true,
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.starts(), 1);
        assert!(b.main.receives[0].running.is_none());
        // Not joined and left again each pass (50 ms) while held off.
        for ms in (50..2_000).step_by(50) {
            b.pass(T0 + ms * 1_000_000);
        }
        assert_eq!(b.starts(), 1);
        b.main.net.timing_flips = false;
        b.pass(T0 + HOLD_OFF_NS);
        assert_eq!(b.starts(), 2);
        assert!(b.main.receives[0].running.is_some());
        assert_eq!(b.sent(), ["feed 0"]);
    }

    #[test]
    fn a_stream_whose_packets_stop_is_joined_again_quietly_until_they_return() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], false);
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(T0 + S);
        b.pass(T0 + S + QUIET_NS);
        assert!(b.sent().is_empty());
        // No packet for longer than QUIET_NS: off the card, joined again.
        b.pass(T0 + S + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0"]);
        let receive = &b.main.receives[0];
        assert!(receive.running.is_none() && receive.rejoining);
        assert_eq!(receive.silence, Silence::Stopped);
        assert_eq!(receive.told, Some(Silence::Stopped));
        let later = T0 + S + QUIET_NS + 2;
        b.pass(later);
        assert_eq!(b.starts(), 2);
        assert_eq!(b.sent(), ["feed 0"]);
        // Quietly: what was told stays told while rejoining.
        assert!(b.main.receives[0].rejoining);
        assert_eq!(b.main.receives[0].told, Some(Silence::Stopped));
        // Still nothing, and again after QUIET_NS: one rejoin each time.
        b.pass(later + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0"]);
        b.pass(later + QUIET_NS + 2);
        assert_eq!(b.starts(), 3);
        b.main.net.sessions[2].borrow_mut().last_packet_ns = Some(later + QUIET_NS + 3);
        b.pass(later + QUIET_NS + 4);
        assert!(!b.main.receives[0].rejoining);
        assert_eq!(b.main.receives[0].told, None);
        assert_eq!(b.sent(), ["feed 0"]);
    }

    #[test]
    fn a_stream_clock_is_handed_to_the_engine_once_settled_and_held_when_it_stops() {
        // No PTP: the first stream's own clock times the card.
        let net = FakeNet {
            streams: vec![
                stream("A", 2, 1, RefClock::Local),
                stream("B", 2, 1, RefClock::Local),
            ],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Waiting, &["A", "B"], false);
        b.pass(T0);
        // A is started as the clock (not fed yet); B, a second stream
        // clock, is refused.
        assert_eq!(b.main.net.starts, [("A".to_string(), false)]);
        assert_eq!(b.main.receives[0].silence, Silence::ClockSettling);
        assert_eq!(b.main.receives[1].silence, Silence::SecondStreamClock);
        assert!(b.sent().is_empty());
        let a = b.main.net.sessions[0].clone();
        a.borrow_mut().last_packet_ns = Some(T0 + S);
        b.pass(T0 + S);
        assert!(b.sent().is_empty());
        a.borrow_mut().settled = true;
        b.main.receives[0].running.as_ref().unwrap();
        let (to_engine, commands) = sync_channel(8);
        let old = std::mem::replace(&mut b.main.to_engine, to_engine);
        b.pass(T0 + 2 * S);
        let mut got = Vec::new();
        while let Ok(command) = commands.try_recv() {
            got.push(command);
        }
        assert_eq!(got.len(), 2);
        match &got[0] {
            ToEngine::Clock(Clock::Source(clock)) => {
                assert!(Arc::ptr_eq(clock, &b.main.net.clocks[0]))
            }
            _ => panic!("the stream's clock first"),
        }
        assert!(matches!(got[1], ToEngine::Feed { slot: 0, .. }));
        b.main.to_engine = old;
        assert_eq!(b.main.clock, CardClock::Stream);
        assert_eq!(b.main.clock_owner, Some(0));
        // Its packets stop: off the card, and the card holds its last model.
        b.pass(T0 + S + QUIET_NS + 1);
        assert_eq!(b.sent(), ["unfeed 0", "hold"]);
        assert_eq!(b.main.clock, CardClock::Waiting);
        assert_eq!(b.main.clock_owner, None);
    }

    #[test]
    fn a_late_steady_lock_takes_over_and_restarts_every_receive_once() {
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            streams: vec![
                stream("A", 2, 1, RefClock::PtpTraceable),
                stream("B", 2, 1, RefClock::PtpTraceable),
            ],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Waiting, &["A", "B"], false);
        b.pass(T0);
        // No lock: A times the card by its own packets, B is refused.
        assert_eq!(b.main.net.starts, [("A".to_string(), true)]);
        assert_eq!(b.main.receives[1].silence, Silence::SecondStreamClock);
        b.main.net.sessions[0].borrow_mut().settled = true;
        b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(T0);
        b.pass(T0 + 1);
        assert_eq!(b.sent(), ["clock", "feed 0"]);
        // PTP locks: not taken until steady for the hold.
        b.main.net.ptp = ptp(true, 1_000.0);
        let locked = T0 + S;
        b.pass(locked);
        b.pass(locked + 2 * S);
        assert_eq!(b.main.clock, CardClock::Stream);
        assert!(b.sent().is_empty());
        let (to_engine, commands) = sync_channel(8);
        let old = std::mem::replace(&mut b.main.to_engine, to_engine);
        b.pass(locked + 3 * S);
        let first = commands.try_recv().expect("a clock");
        match first {
            ToEngine::Clock(Clock::Source(clock)) => {
                assert!(Arc::ptr_eq(&clock, &b.main.net.ptp.as_ref().unwrap().clock))
            }
            _ => panic!("the PTP clock first"),
        }
        b.main.to_engine = old;
        let rest: Vec<_> = std::iter::from_fn(|| commands.try_recv().ok())
            .map(|c| matches!(c, ToEngine::Feed { .. }))
            .collect();
        // The same pass restarts both under PTP and puts them on the card.
        assert_eq!(rest, [true, true]);
        assert_eq!(b.main.clock, CardClock::Ptp);
        assert_eq!(b.main.clock_owner, None);
        assert_eq!(
            b.main.net.starts,
            [
                ("A".to_string(), true),
                ("A".to_string(), true),
                ("B".to_string(), true)
            ]
        );
        for slot in 0..2 {
            b.main.net.sessions[slot + 1].borrow_mut().last_packet_ns = Some(locked + 3 * S);
        }
        // Exactly once: later passes start nothing more.
        for s in 4..8 {
            b.pass(locked + s * S);
        }
        assert_eq!(b.starts(), 3);
        assert!(b.sent().is_empty());
    }

    #[test]
    fn a_noisy_late_lock_leaves_everything_alone() {
        let net = FakeNet {
            ptp: ptp(false, 0.0),
            streams: vec![stream("A", 2, 1, RefClock::Local)],
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Waiting, &["A"], true);
        b.pass(T0);
        b.main.net.sessions[0].borrow_mut().settled = true;
        b.pass(T0 + 1);
        assert_eq!(b.sent(), ["clock", "feed 0"]);
        b.main.net.ptp = ptp(true, 3_000_000.0);
        for ms in (0..10_000).step_by(50) {
            let now = T0 + S + ms * 1_000_000;
            b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(now);
            b.pass(now);
        }
        assert!(b.sent().is_empty());
        assert_eq!(b.main.clock, CardClock::Stream);
        assert_eq!(b.main.reopen, Reopen::No);
        assert_eq!(b.starts(), 1);
        assert_eq!(b.main.net.opens, 0);
    }

    #[test]
    fn the_sends_are_reopened_once_after_the_old_ones_come_back() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Mac, &[], true);
        b.main.take_ptp(T0);
        assert_eq!(b.sent(), ["clock", "sends 0"]);
        // Not while the old ones are on the card's thread.
        b.pass(T0 + S);
        assert_eq!(b.main.net.opens, 0);
        let left = Rc::new(Cell::new(false));
        let old = FakeSend {
            left_announced: left.clone(),
            withdrawn: Rc::default(),
        };
        b.back.try_send(Returned::Sends(vec![old])).ok().unwrap();
        b.pass(T0 + S + 1);
        assert_eq!(b.main.net.opens, 1);
        assert_eq!(b.sent(), ["sends 1"]);
        // Back before the new were opened: withdrawn as it dropped.
        assert!(!left.get());
        // The new ones' giving back of none changes nothing.
        b.back.try_send(Returned::Sends(Vec::new())).ok().unwrap();
        for s in 2..10 {
            b.pass(T0 + s * S);
        }
        assert_eq!(b.main.net.opens, 1);
        assert_eq!(b.main.reopen, Reopen::No);
        assert!(b.sent().is_empty());
    }

    #[test]
    fn old_sends_back_after_the_deadline_are_let_go_without_a_withdrawal() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Mac, &[], true);
        b.main.take_ptp(T0);
        assert_eq!(b.sent(), ["clock", "sends 0"]);
        b.pass(T0 + SENDS_BACK_NS - 1);
        assert_eq!(b.main.net.opens, 0);
        b.pass(T0 + SENDS_BACK_NS);
        assert_eq!(b.main.net.opens, 1);
        // Taken in order: the old ones' withdrawal before the new ones.
        assert_eq!(b.sent(), ["sends 1"]);
        let left = Rc::new(Cell::new(false));
        let old = FakeSend {
            left_announced: left.clone(),
            withdrawn: Rc::default(),
        };
        b.back.try_send(Returned::Sends(vec![old])).ok().unwrap();
        b.pass(T0 + SENDS_BACK_NS + 1);
        // Kept: neither withdrawn (that could take the new announcement
        // down) nor yet let go.
        assert!(!left.get());
        assert_eq!(b.main.superseded.len(), 1);
        assert_eq!(b.main.net.opens, 1);
        // The new one was announced: at the end the old one is left
        // announced, the new one's withdrawal taking the stream down.
        b.main.let_go_superseded(|_| true);
        assert!(
            left.get(),
            "a late withdrawal would take the new announcement down"
        );
        assert!(b.main.superseded.is_empty());
    }

    #[test]
    fn old_sends_whose_new_ones_never_announced_are_withdrawn_at_the_end() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Mac, &[], true);
        b.main.take_ptp(T0);
        b.pass(T0 + SENDS_BACK_NS);
        assert_eq!(b.sent(), ["clock", "sends 0", "sends 1"]);
        let (left, withdrawn) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        let old = FakeSend {
            left_announced: left.clone(),
            withdrawn: withdrawn.clone(),
        };
        b.back.try_send(Returned::Sends(vec![old])).ok().unwrap();
        b.pass(T0 + SENDS_BACK_NS + 1);
        assert!(!withdrawn.get());
        // The run ends before the new send's first packet.
        b.main.let_go_superseded(|_| false);
        assert!(!left.get());
        assert!(
            withdrawn.get(),
            "it would stay listed until receivers time it out"
        );
    }

    #[test]
    fn a_failed_reopen_is_tried_again_waiting_longer_while_the_receives_carry_on() {
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            streams: vec![stream("A", 2, 1, RefClock::PtpTraceable)],
            failing_opens: 3,
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &["A"], true);
        b.pass(T0);
        assert_eq!(b.sent(), ["feed 0"]);
        b.main.reopen = Reopen::Withdrawing { asked_ns: T0 };
        b.back
            .try_send(Returned::Sends(vec![FakeSend {
                left_announced: Rc::default(),
                withdrawn: Rc::default(),
            }]))
            .ok()
            .unwrap();
        let mut tries = Vec::new();
        for ms in (0..20_000).step_by(50) {
            let now = T0 + 1 + ms * 1_000_000;
            b.main.net.sessions[0].borrow_mut().last_packet_ns = Some(now);
            let before = b.main.net.opens;
            b.pass(now);
            if b.main.net.opens > before {
                tries.push(ms);
            }
        }
        // At once, then 1 s, 2 s and 4 s after each failure.
        assert_eq!(tries, [0, 1_000, 3_000, 7_000]);
        assert_eq!(b.main.reopen, Reopen::No);
        assert_eq!(b.sent(), ["sends 1"]);
        // The receive ran on throughout.
        assert_eq!(b.starts(), 1);
        assert!(b.main.receives[0].running.is_some());
    }

    #[test]
    fn the_wait_between_reopens_stops_growing() {
        let mut reopen = Reopen::due_now(0);
        let net = FakeNet {
            ptp: ptp(true, 1_000.0),
            failing_opens: usize::MAX,
            ..FakeNet::default()
        };
        let mut b = bench(net, CardClock::Ptp, &[], true);
        let mut waits = Vec::new();
        for _ in 0..8 {
            b.main.reopen = reopen;
            let Reopen::Due { next_try_ns, .. } = reopen else {
                panic!()
            };
            b.main.reopen_sends(next_try_ns);
            reopen = b.main.reopen;
            let Reopen::Due {
                next_try_ns: next, ..
            } = reopen
            else {
                panic!()
            };
            waits.push((next - next_try_ns) / S);
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn a_refused_stream_is_asked_again_only_when_what_refused_it_changes() {
        let refused = Refusal {
            stream: stream("A", 2, 1, RefClock::Local),
            card: CardClock::Ptp,
            noisy: true,
        };
        let a = |v| stream("A", 2, v, RefClock::Local);
        let ask =
            |s: &StreamInfo, card, noisy, now| ask_again(Some(&refused), s, card, noisy, 0, now);
        assert!(!ask(&a(1), CardClock::Ptp, true, 10));
        // A new description, another clock, or the lock's quality changing side.
        assert!(ask(&a(2), CardClock::Ptp, true, 10));
        assert!(ask(&a(1), CardClock::Waiting, true, 10));
        assert!(ask(&a(1), CardClock::Ptp, false, 10));
        // Never refused: asked, unless held off.
        assert!(ask_again(None, &a(1), CardClock::Ptp, false, 0, 10));
        assert!(!ask_again(None, &a(1), CardClock::Ptp, false, 20, 10));
        assert!(ask_again(None, &a(1), CardClock::Ptp, false, 20, 20));
    }

    #[test]
    fn the_sends_are_reopened_after_a_deadline_without_the_old_ones() {
        let asked = 7_000_000_000;
        assert!(!stop_waiting_for_sends(asked, asked));
        assert!(!stop_waiting_for_sends(asked, asked + SENDS_BACK_NS - 1));
        assert!(stop_waiting_for_sends(asked, asked + SENDS_BACK_NS));
    }
}
