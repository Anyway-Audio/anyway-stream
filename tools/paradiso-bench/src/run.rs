// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso-bench run`: connects to a listener and drives the plan,
//! step by step, then hands it the report.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::collections::BTreeSet;

use crate::clock::{self, Clock, PtpStarter};
use crate::control::{Channel, ReadError, REPLY_TIMEOUT};
use crate::figures::{EventFigures, PtpFigures, RecvFigures, SendFigures};
use crate::heard::{self, Heard, PeerHeard};
use crate::plan::{
    self, Agreement, Direction, PlanKind, PlanOptions, StepSpec, StreamSpec, PROGRESS_S,
};
use crate::report::{Figure, Outcome, Report, StepReport};
use crate::stream::{self, RecvJob};
use crate::subnet::PeerRule;
use crate::wire::{JobState, Reply, Request, Side, HEARD_PER_LINE, MAX_HEARD, PROTOCOL_VERSION};

/// How `run` runs.
#[derive(Clone)]
pub struct RunConfig {
    pub interface: Ipv4Addr,
    pub peer: SocketAddrV4,
    pub plan: PlanKind,
    pub options: PlanOptions,
    pub token: Option<String>,
    pub allow_serve: bool,
    pub starter: PtpStarter,
    pub stop: Arc<AtomicBool>,
    /// Which peers this side talks to.
    pub peers: PeerRule,
    /// What this side has heard announced over SAP.
    pub heard: Heard,
    /// How long both sides listen to SAP before the first stream's group
    /// is picked ([`heard::SAP_WAIT`]).
    pub sap_wait: Duration,
    /// Where progress lines go.
    pub say: Arc<dyn Fn(&str) + Send + Sync>,
    #[cfg(feature = "test-hooks")]
    pub faults: stream::Faults,
}

/// PTP times compared over the control channel, 50 ms apart.
const TIME_EXCHANGES: u32 = 20;
/// Once both are locked, this long for their fits to settle before the
/// comparison.
const SETTLE: Duration = Duration::from_secs(2);
/// How long after a stream's planned end the runner waits for the
/// receiving side to finish its check.
const FINISH_WAIT: Duration = Duration::from_secs(15);

/// Why a step could not go on.
enum Halt {
    /// The control channel failed, or the peer answered out of turn.
    Peer(String),
    /// This side was interrupted.
    Interrupted,
}

impl Halt {
    fn words(&self) -> String {
        match self {
            Halt::Peer(why) => why.clone(),
            Halt::Interrupted => "interrupted (Ctrl-C) on A".into(),
        }
    }
}

struct Runner<'a> {
    config: &'a RunConfig,
    specs: &'a [StepSpec],
    channel: Channel,
    clock: Option<Clock>,
    next_id: u32,
    /// What B said it heard announced.
    peer_heard: PeerHeard,
    /// What this side told B it heard.
    told: BTreeSet<std::net::Ipv4Addr>,
    /// Whether SAP has been listened to long enough on both sides.
    sap_ready: bool,
    /// How long both sides had listened to SAP (the shorter of the two)
    /// when the last stream's group was picked.
    sap_listened: Duration,
}

/// How often the runner speaks to B while it waits for SAP: well inside
/// B's idle timeout.
const KEEP_ALIVE: Duration = Duration::from_secs(5);

/// Runs the plan against the listener at `config.peer`, and gives the
/// report. Ctrl-C (`config.stop`) ends it at once: streams are stopped
/// and withdrawn and the listener is told.
pub fn run(config: &RunConfig) -> Report {
    let specs = plan::steps(config.plan, &config.options);
    let mut report = Report {
        plan: config.plan.word().into(),
        this: config.interface.to_string(),
        peer: config.peer.to_string(),
        steps: Vec::new(),
    };
    let not_run = |spec: &StepSpec| StepReport::new(spec.name(), spec.key());
    let stop_before = |report: &mut Report, why: String| {
        for (n, spec) in specs.iter().enumerate() {
            let mut step = not_run(spec);
            if n == 0 {
                step.outcome = Outcome::Stopped;
                step.reasons.push(why.clone());
            }
            report.steps.push(step);
        }
    };
    // What can be known before connecting is said before connecting.
    if !config.peers.allows(*config.peer.ip()) {
        stop_before(
            &mut report,
            format!(
                "the peer {} is not on this side's subnet ({}): give --allow-any-peer to reach \
                 a peer elsewhere",
                config.peer.ip(),
                config.peers
            ),
        );
        return report;
    }
    if config.token.is_none() {
        if let Some(why) = plan::open_limits_problem(&specs) {
            stop_before(&mut report, why);
            return report;
        }
    }
    let channel = match Channel::connect(config.interface, config.peer) {
        Ok(channel) => channel,
        Err(error) => {
            stop_before(
                &mut report,
                format!(
                    "could not connect to {} from {}: {error}. Is `paradiso-bench listen` \
                     running there, and does its firewall let TCP port {} in?",
                    config.peer,
                    config.interface,
                    config.peer.port()
                ),
            );
            return report;
        }
    };
    let mut runner = Runner {
        config,
        specs: &specs,
        channel,
        clock: None,
        next_id: 1,
        peer_heard: PeerHeard::default(),
        told: BTreeSet::new(),
        sap_ready: false,
        sap_listened: Duration::ZERO,
    };
    let mut going = true;
    let mut interrupted = false;
    for spec in &specs {
        if !going {
            report.steps.push(not_run(spec));
            continue;
        }
        (config.say)(&format!("Step: {}", spec.name()));
        let step = match spec {
            StepSpec::Hello => runner.hello(),
            StepSpec::Ptp => runner.ptp(),
            StepSpec::Stream(stream) => runner.stream(spec, stream),
        };
        (config.say)(&format!("  {}", step.outcome.word()));
        going = plan::go_on(spec, step.outcome);
        interrupted |= config.stop.load(Ordering::Relaxed);
        report.steps.push(step);
    }
    // Hand over the report, and say goodbye: both best effort.
    let text = report.text();
    let quiet = AtomicBool::new(false);
    let mut send = |request: Request| -> bool { runner.ask(&request, &quiet).is_ok() };
    let mut sent = true;
    for line in text.lines() {
        sent = sent && send(Request::Report { line: line.into() });
    }
    if sent {
        send(Request::ReportEnd);
    }
    send(Request::Bye {
        reason: if interrupted { "interrupted" } else { "done" }.into(),
    });
    runner.channel.shutdown();
    report
}

impl Runner<'_> {
    /// How far behind the PTP clock this side's player reads: 10 ms
    /// ([`stream::LINK_OFFSET_FRAMES`]) but where a test says otherwise.
    fn link_offset(&self) -> u32 {
        #[cfg(feature = "test-hooks")]
        return stream::link_offset(&self.config.faults);
        #[cfg(not(feature = "test-hooks"))]
        stream::LINK_OFFSET_FRAMES
    }

    /// Sends one request and reads its reply. An ERROR or ABORT from the
    /// peer, or no reply in time, halts.
    fn ask(&mut self, request: &Request, stop: &AtomicBool) -> Result<Reply, Halt> {
        self.channel
            .write_line(&request.to_line())
            .map_err(|e| Halt::Peer(format!("the connection to B failed: {e}")))?;
        let line = match self.channel.read_line(REPLY_TIMEOUT, stop) {
            Ok(line) => line,
            Err(ReadError::Stopped) => return Err(Halt::Interrupted),
            Err(ReadError::Timeout) => {
                return Err(Halt::Peer(format!(
                    "B did not answer within {} s",
                    REPLY_TIMEOUT.as_secs()
                )))
            }
            Err(error) => return Err(Halt::Peer(format!("B: {error}"))),
        };
        match Reply::parse(&line) {
            Ok(Reply::Error { reason }) => Err(Halt::Peer(format!("B refused: {reason}"))),
            Ok(Reply::Abort { reason }) => Err(Halt::Peer(format!("B stopped: {reason}"))),
            Ok(reply) => Ok(reply),
            Err(why) => Err(Halt::Peer(format!("B sent {why}"))),
        }
    }

    fn side(&self) -> Side {
        Side {
            os: clock::os_name(),
            crate_version: env!("CARGO_PKG_VERSION").into(),
            link: clock::link_word(paradiso::net::link_kind(self.config.interface)).into(),
            serve: self.config.allow_serve,
        }
    }

    fn hello(&mut self) -> StepReport {
        let this = self.side();
        let request = Request::Hello {
            version: PROTOCOL_VERSION,
            side: this.clone(),
            token: self.config.token.clone(),
        };
        let stop = self.config.stop.clone();
        let mut step = StepReport::new("hello", "hello");
        match self.ask(&request, &stop) {
            Ok(Reply::Welcome { side, limits, .. }) => {
                let mut step = plan::hello_step(&this, &side);
                if let Some(why) = plan::limits_problem(self.specs, &limits) {
                    step.outcome = Outcome::Stopped;
                    step.reasons.push(format!(
                        "{why}: nothing was started (give B a longer --max-session, or a \
                         shorter plan)"
                    ));
                }
                step
            }
            Ok(Reply::Refused { reason }) => {
                step.outcome = Outcome::Fail;
                step.reasons.push(format!("B refused this side: {reason}"));
                step
            }
            Ok(other) => {
                step.outcome = Outcome::Stopped;
                step.reasons
                    .push(format!("B answered HELLO with {}", other.to_line()));
                step
            }
            Err(halt) => {
                step.outcome = Outcome::Stopped;
                step.reasons.push(halt.words());
                step
            }
        }
    }

    fn ptp(&mut self) -> StepReport {
        let stop = self.config.stop.clone();
        let mut ours = match Clock::start(
            &self.config.starter,
            self.config.interface,
            self.config.allow_serve,
        ) {
            Ok(clock) => Some(clock),
            Err(error) => {
                let mut theirs = PtpFigures::default();
                if let Ok(Reply::PtpState(figures)) = self.ask(&Request::Ptp, &stop) {
                    theirs = figures;
                }
                return plan::ptp_step(&clock::failed_figures(&error), &theirs, None);
            }
        };
        let clock = ours.as_ref().unwrap();
        let began = Instant::now();
        let limit = Duration::from_secs(plan::PTP_LOCK_S);
        let mut theirs;
        let mut said = Instant::now();
        loop {
            theirs = match self.ask(&Request::Ptp, &stop) {
                Ok(Reply::PtpState(figures)) => figures,
                Ok(other) => {
                    return halted_ptp(clock, format!("B answered PTP with {}", other.to_line()))
                }
                Err(halt) => return halted_ptp(clock, halt.words()),
            };
            let both = clock.locked() && theirs.locked;
            if both || theirs.error.is_some() || began.elapsed() >= limit {
                break;
            }
            if said.elapsed() >= Duration::from_secs(5) {
                said = Instant::now();
                (self.config.say)(&format!(
                    "  waiting for PTP: A {}, B {}",
                    if clock.locked() {
                        "locked"
                    } else {
                        "not locked"
                    },
                    if theirs.locked {
                        "locked"
                    } else {
                        "not locked"
                    }
                ));
            }
            if !sleep(Duration::from_millis(100), &stop) {
                return halted_ptp(clock, Halt::Interrupted.words());
            }
        }
        let mut agreement = None;
        if clock.locked() && theirs.locked {
            if !sleep(SETTLE, &stop) {
                return halted_ptp(clock, Halt::Interrupted.words());
            }
            let mut exchanges = Vec::new();
            for _ in 0..TIME_EXCHANGES {
                let Some(t1) = clock.now() else { break };
                match self.ask(&Request::Time { t1 }, &stop) {
                    Ok(Reply::Time {
                        t1: back,
                        t2: Some(t2),
                    }) if back == t1 => {
                        if let Some(t3) = clock.now() {
                            exchanges.push((t1, t2, t3));
                        }
                    }
                    Ok(_) => {}
                    Err(halt) => return halted_ptp(clock, halt.words()),
                }
                sleep(Duration::from_millis(50), &stop);
            }
            agreement = Agreement::from_exchanges(&exchanges);
            if let Ok(Reply::PtpState(figures)) = self.ask(&Request::Ptp, &stop) {
                theirs = figures;
            }
        }
        let mut step = plan::ptp_step(&clock.figures(), &theirs, agreement);
        let own = clock.events();
        if let Ok(Reply::Events(peer)) = self.ask(&Request::Events, &stop) {
            plan::add_events(&mut step, &own, &peer, false);
        }
        if step.outcome != Outcome::Pass {
            ours = None;
        }
        self.clock = ours;
        step
    }

    fn take_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn stream(&mut self, spec: &StepSpec, stream: &StreamSpec) -> StepReport {
        let Some(ptp) = self.clock.as_ref().map(|c| c.service.clone()) else {
            let mut step = StepReport::new(spec.name(), spec.key());
            step.outcome = Outcome::Stopped;
            step.reasons.push("this side has no PTP clock".into());
            return step;
        };
        if let Err(halt) = self.groups_heard() {
            let mut step = StepReport::new(spec.name(), spec.key());
            step.outcome = Outcome::Stopped;
            step.reasons.push(halt.words());
            return step;
        }
        // Events from now on are this step's.
        let quiet = AtomicBool::new(false);
        let _ = self.own_events();
        let peer_before = self.ask(&Request::Events, &quiet);
        let (send, recv, stopped) = match stream.direction {
            Direction::AToB => self.a_to_b(&ptp, spec, stream),
            Direction::BToA => self.b_to_a(&ptp, spec, stream),
        };
        let mut step = plan::stream_step(spec, &send, &recv, stopped);
        step.figures.push(Figure::new(
            "sap_listened_s",
            "SAP listened to before the group was picked (both sides)",
            format!("{:.1}", self.sap_listened.as_secs_f64()),
            "s",
        ));
        if step.outcome != Outcome::Stopped && peer_before.is_ok() {
            let own = self.own_events();
            if let Ok(Reply::Events(peer)) = self.ask(&Request::Events, &quiet) {
                plan::add_events(&mut step, &own, &peer, true);
            }
        }
        step
    }

    fn own_events(&self) -> EventFigures {
        self.clock.as_ref().map(Clock::events).unwrap_or_default()
    }

    /// Before a stream: tells B what this side heard announced and learns
    /// what B heard, so that neither sends to a group either heard. Before
    /// the first, waits until both have listened to SAP for
    /// `config.sap_wait`, speaking to B meanwhile.
    fn groups_heard(&mut self) -> Result<(), Halt> {
        let stop = self.config.stop.clone();
        let mut peer_listening = self.exchange_heard(&stop)?;
        if !self.sap_ready {
            let need = self.config.sap_wait;
            let wait = move |own: Duration, peer: Duration| {
                need.saturating_sub(own).max(need.saturating_sub(peer))
            };
            let left = wait(self.config.heard.listening_for(), peer_listening);
            if !left.is_zero() {
                (self.config.say)(&format!(
                    "  Waiting {} s for SAP announcements before picking a stream group: they \
                     can be 30 s apart, and no group heard announced is used.",
                    left.as_secs_f64().ceil()
                ));
            }
            loop {
                let left = wait(self.config.heard.listening_for(), peer_listening);
                if left.is_zero() {
                    break;
                }
                if !sleep(left.min(KEEP_ALIVE), &stop) {
                    return Err(Halt::Interrupted);
                }
                peer_listening = self.exchange_heard(&stop)?;
            }
            self.sap_ready = true;
        }
        self.sap_listened = self.config.heard.listening_for().min(peer_listening);
        Ok(())
    }

    /// Tells B the groups heard here it was not told yet (up to
    /// [`MAX_HEARD`] in a session), and reads all B heard; gives how long
    /// B has listened to SAP.
    fn exchange_heard(&mut self, stop: &AtomicBool) -> Result<Duration, Halt> {
        let fresh: Vec<_> = self
            .config
            .heard
            .groups()
            .into_iter()
            .filter(|g| !self.told.contains(g))
            .take(MAX_HEARD - self.told.len())
            .collect();
        for chunk in fresh.chunks(HEARD_PER_LINE) {
            self.ask(
                &Request::Heard {
                    groups: chunk.to_vec(),
                },
                stop,
            )?;
            self.told.extend(chunk);
        }
        let mut from = 0;
        loop {
            match self.ask(&Request::HeardList { from }, stop)? {
                Reply::Heard {
                    groups,
                    next,
                    listening_ms,
                } => {
                    let listening = Duration::from_millis(listening_ms);
                    self.peer_heard
                        .add(&groups)
                        .map_err(|why| Halt::Peer(format!("B said it heard {why}")))?;
                    match next {
                        Some(n) if n > from => from = n,
                        Some(_) => {
                            return Err(Halt::Peer("B listed its groups out of turn".into()))
                        }
                        None => return Ok(listening),
                    }
                }
                other => {
                    return Err(Halt::Peer(format!(
                        "B answered HEARD_LIST with {}",
                        other.to_line()
                    )))
                }
            }
        }
    }

    /// A progress line, once a minute, for streams that long.
    fn progress(
        &self,
        spec: &StepSpec,
        stream: &StreamSpec,
        began: Instant,
        last: &mut u64,
        recv: &RecvFigures,
    ) {
        if stream.seconds < PROGRESS_S {
            return;
        }
        let minutes = began.elapsed().as_secs() / 60;
        if minutes > *last {
            *last = minutes;
            (self.config.say)(&format!(
                "  {}: {minutes} of {} min; {} frames checked, {} wrong, {} missing; {} packets \
                 lost",
                spec.name(),
                stream.seconds.div_ceil(60),
                recv.checked,
                recv.wrong,
                recv.missing,
                recv.lost
            ));
        }
    }

    /// A sends, B receives and checks.
    fn a_to_b(
        &mut self,
        ptp: &Arc<paradiso::ptp_service::PtpService>,
        spec: &StepSpec,
        stream: &StreamSpec,
    ) -> (SendFigures, RecvFigures, Option<String>) {
        let stop = self.config.stop.clone();
        let id = self.take_id();
        let mut recv = RecvFigures::default();
        let Some(group) = heard::pick_group(&mut stream::random_u64, |g| {
            self.config.heard.contains(g) || self.peer_heard.contains(g)
        }) else {
            return (
                SendFigures::default(),
                recv,
                Some("every group A could send to has been heard announced".into()),
            );
        };
        let seed = stream::random_u64();
        let request = Request::Recv {
            id,
            group,
            channels: stream.channels,
            seed,
            seconds: stream.seconds,
        };
        match self.ask(&request, &stop) {
            Ok(Reply::Ready { id: ready }) if ready == id => {}
            Ok(other) => {
                return (
                    SendFigures::default(),
                    recv,
                    Some(format!("B answered RECV with {}", other.to_line())),
                )
            }
            Err(halt) => return (SendFigures::default(), recv, Some(halt.words())),
        }
        let prepared = match stream::open_send(
            self.config.interface,
            ptp,
            &format!("paradiso-bench A {id}"),
            group,
            stream.channels,
            seed,
            #[cfg(feature = "test-hooks")]
            self.config.faults,
        ) {
            Ok(prepared) => prepared,
            Err(why) => {
                let _ = self.ask(&Request::Stop { id }, &stop);
                return (
                    SendFigures::default(),
                    recv,
                    Some(format!("A could not send: {why}")),
                );
            }
        };
        let mut job = match prepared.start(stream.seconds, stop.clone()) {
            Ok(job) => job,
            Err(why) => {
                let _ = self.ask(&Request::Stop { id }, &stop);
                return (
                    SendFigures::default(),
                    recv,
                    Some(format!("A could not send: {why}")),
                );
            }
        };
        (self.config.say)(&format!("  {}: under way, to {group}", spec.name()));
        let began = Instant::now();
        let mut minutes = 0;
        // While A sends, ask B how its check goes, once a second.
        let mut asked = Instant::now();
        while !job.finished() {
            if !sleep(Duration::from_millis(50), &stop) {
                break;
            }
            if asked.elapsed() < Duration::from_secs(1) {
                continue;
            }
            asked = Instant::now();
            match self.ask(&Request::Status { id }, &stop) {
                Ok(Reply::RecvStatus { figures, .. }) => recv = *figures,
                Ok(other) => {
                    job.stop();
                    return (
                        job.figures().1,
                        recv,
                        Some(format!("B answered STATUS with {}", other.to_line())),
                    );
                }
                Err(halt) => {
                    job.stop();
                    return (job.figures().1, recv, Some(halt.words()));
                }
            }
            self.progress(spec, stream, began, &mut minutes, &recv);
        }
        job.join();
        let (state, send) = job.figures();
        if state != JobState::Done || stop.load(Ordering::Relaxed) {
            let quiet = AtomicBool::new(false);
            let _ = self.ask(&Request::Stop { id }, &quiet);
            if let Ok(Reply::RecvStatus { figures, .. }) = self.ask(&Request::Status { id }, &quiet)
            {
                recv = *figures;
            }
            return (send, recv, Some(Halt::Interrupted.words()));
        }
        let (Some(first), Some(end)) = (send.first, send.end) else {
            return (send, recv, Some("A sent nothing".into()));
        };
        if let Err(halt) = self.ask(&Request::RecvEnd { id, first, end }, &stop) {
            return (send, recv, Some(halt.words()));
        }
        let until = Instant::now() + FINISH_WAIT;
        loop {
            match self.ask(&Request::Status { id }, &stop) {
                Ok(Reply::RecvStatus { state, figures, .. }) => {
                    recv = *figures;
                    match state {
                        JobState::Done => return (send, recv, None),
                        JobState::Stopped => {
                            return (send, recv, Some("B's check stopped early".into()))
                        }
                        JobState::Running => {}
                    }
                }
                Ok(other) => {
                    return (
                        send,
                        recv,
                        Some(format!("B answered STATUS with {}", other.to_line())),
                    )
                }
                Err(halt) => return (send, recv, Some(halt.words())),
            }
            if Instant::now() >= until {
                return (send, recv, Some("B's check did not finish in time".into()));
            }
            if !sleep(Duration::from_millis(200), &stop) {
                return (send, recv, Some(Halt::Interrupted.words()));
            }
        }
    }

    /// B sends, A receives and checks.
    fn b_to_a(
        &mut self,
        ptp: &Arc<paradiso::ptp_service::PtpService>,
        spec: &StepSpec,
        stream: &StreamSpec,
    ) -> (SendFigures, RecvFigures, Option<String>) {
        let stop = self.config.stop.clone();
        let id = self.take_id();
        let mut send = SendFigures::default();
        let request = Request::Send {
            id,
            channels: stream.channels,
            seconds: stream.seconds,
        };
        let (group, seed) = match self.ask(&request, &stop) {
            Ok(Reply::SendReady {
                id: ready,
                group,
                seed,
            }) if ready == id => (group, seed),
            Ok(other) => {
                return (
                    send,
                    RecvFigures::default(),
                    Some(format!("B answered SEND with {}", other.to_line())),
                )
            }
            Err(halt) => return (send, RecvFigures::default(), Some(halt.words())),
        };
        let mut job = match stream::start_recv(
            self.config.interface,
            ptp,
            *self.config.peer.ip(),
            group,
            stream.channels,
            seed,
            stream.seconds,
            self.link_offset(),
            stop.clone(),
        ) {
            Ok(job) => job,
            Err(why) => {
                let _ = self.ask(&Request::Stop { id }, &stop);
                return (
                    send,
                    RecvFigures::default(),
                    Some(format!("A could not receive: {why}")),
                );
            }
        };
        let fail = |job: &mut RecvJob, send: SendFigures, why: String| {
            job.stop();
            let (_, recv) = job.figures();
            (send, recv, Some(why))
        };
        if let Err(halt) = self.ask(&Request::Go { id }, &stop) {
            return fail(&mut job, send, halt.words());
        }
        (self.config.say)(&format!("  {}: under way, from {group}", spec.name()));
        let began = Instant::now();
        let limit = Duration::from_secs(stream.seconds as u64) + FINISH_WAIT;
        let mut minutes = 0;
        loop {
            if !sleep(Duration::from_secs(1), &stop) {
                let quiet = AtomicBool::new(false);
                let _ = self.ask(&Request::Stop { id }, &quiet);
                if let Ok(Reply::SendStatus { figures, .. }) =
                    self.ask(&Request::Status { id }, &quiet)
                {
                    send = figures;
                }
                return fail(&mut job, send, Halt::Interrupted.words());
            }
            match self.ask(&Request::Status { id }, &stop) {
                Ok(Reply::SendStatus { state, figures, .. }) => {
                    send = figures;
                    match state {
                        JobState::Running => {}
                        JobState::Done => break,
                        JobState::Stopped => {
                            return fail(&mut job, send, "B's sending stopped early".into())
                        }
                    }
                }
                Ok(other) => {
                    return fail(
                        &mut job,
                        send,
                        format!("B answered STATUS with {}", other.to_line()),
                    )
                }
                Err(halt) => return fail(&mut job, send, halt.words()),
            }
            self.progress(spec, stream, began, &mut minutes, &job.figures().1);
            if began.elapsed() > limit {
                return fail(&mut job, send, "B's sending did not end in time".into());
            }
        }
        let (Some(first), Some(end)) = (send.first, send.end) else {
            return fail(&mut job, send, "B sent nothing".into());
        };
        job.tell_end(first, end);
        stream::wait_for(FINISH_WAIT, &stop, || job.finished());
        let finished = job.finished();
        job.stop();
        let (state, recv) = job.figures();
        let stopped = match (finished, state) {
            (true, JobState::Done) => None,
            _ if stop.load(Ordering::Relaxed) => Some(Halt::Interrupted.words()),
            _ => Some("A's check did not finish in time".into()),
        };
        (send, recv, stopped)
    }
}

fn halted_ptp(clock: &Clock, why: String) -> StepReport {
    let mut step = plan::ptp_step(&clock.figures(), &PtpFigures::default(), None);
    step.outcome = Outcome::Stopped;
    step.reasons = vec![why];
    step
}

/// Sleeps `length` unless stopped first; false if stopped.
fn sleep(length: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + length;
    while Instant::now() < until {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep((until - Instant::now()).min(Duration::from_millis(50)));
    }
    !stop.load(Ordering::Relaxed)
}
