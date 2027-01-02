// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-bench listen`: waits for a peer on one address, and does
//! what it asks among the fixed steps, one peer at a time.
//!
//! What a peer can make this side do is only what [`Request`] holds:
//! start this side's PTP clock (following only, unless this side was
//! started with `--allow-serve`), stamp its PTP time, receive and check a
//! stream on a group the peer picked in 239.69.192.1 to 239.69.254.254,
//! or send the test signal to a group this side picks in that range, on
//! port 5004, one stream each way at a time, at most 64 in a session. A
//! stream is at most 15 min and a session at most 60 min without a
//! token; with one, a stream is at most 24 h and a session as long as
//! `--max-session` (25 h unless given). A session's time is counted from
//! its connection on this side's own clock: nothing the peer sends makes
//! it longer. Peers are taken from this side's subnet only, unless
//! `--allow-any-peer`. Requests are answered promptly (a RECV in up to
//! 3 s, while the receiver starts); any line that does not parse, or asks
//! for something out of turn, ends the session.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::clock::{self, Clock, PtpStarter};
use crate::control::{Channel, ReadError, FINISH_LINGER, HELLO_TIMEOUT, IDLE_TIMEOUT};
use crate::figures::{EventFigures, PtpFigures, RecvFigures, SendFigures};
use crate::heard::{self, Heard, PeerHeard};
use crate::stream::{self, PreparedSend, RecvJob, SendJob};
use crate::subnet::PeerRule;
use crate::wire::{
    tokens_match, JobState, Limits, Reply, Request, Side, WireError, HEARD_PER_LINE,
    MAX_REPORT_LINES, MAX_STREAM_SECONDS, OPEN_SESSION_MINUTES, OPEN_STREAM_SECONDS,
    PROTOCOL_VERSION,
};

/// How long the listener waits after a session before it takes the next.
pub const PAUSE: Duration = Duration::from_secs(5);

/// How `listen` runs.
#[derive(Clone)]
pub struct ListenConfig {
    pub interface: Ipv4Addr,
    pub port: u16,
    pub token: Option<String>,
    pub allow_serve: bool,
    pub starter: PtpStarter,
    pub stop: Arc<AtomicBool>,
    /// End after the first session.
    pub once: bool,
    /// The longest a session lasts, from its connection: at most
    /// [`OPEN_SESSION_MINUTES`] without a token (see [`session_limit`]).
    pub max_session: Duration,
    /// How long to wait after a session before taking the next ([`PAUSE`]).
    pub pause: Duration,
    /// Which peers are taken.
    pub peers: PeerRule,
    /// What this side has heard announced over SAP.
    pub heard: Heard,
    /// Where lines for the person at this machine go.
    pub say: Arc<dyn Fn(&str) + Send + Sync>,
    #[cfg(feature = "test-hooks")]
    pub faults: stream::Faults,
}

/// The session limit `--max-session` gives (in minutes, or none): with a
/// token, 25 h unless given, at most 50 h; without one, 60 min, and it
/// may only be lowered.
pub fn session_limit(minutes: Option<u32>, token: bool) -> Result<Duration, String> {
    let (default, most) = if token {
        (
            crate::wire::TOKEN_SESSION_MINUTES,
            crate::wire::MAX_SESSION_MINUTES,
        )
    } else {
        (OPEN_SESSION_MINUTES, OPEN_SESSION_MINUTES)
    };
    let minutes = minutes.unwrap_or(default);
    if minutes == 0 || minutes > most {
        return Err(if token {
            format!("--max-session is 1 to {most} minutes")
        } else {
            format!(
                "--max-session is 1 to {most} minutes without a --token (give one for longer \
                 sessions)"
            )
        });
    }
    Ok(Duration::from_secs(minutes as u64 * 60))
}

impl ListenConfig {
    /// What this listener allows a session.
    pub fn limits(&self) -> Limits {
        Limits {
            stream_s: if self.token.is_some() {
                MAX_STREAM_SECONDS
            } else {
                OPEN_STREAM_SECONDS
            },
            session_s: self.max_session.as_secs().max(60),
        }
    }
}

/// What a session came to, for `listen --once`'s exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEnd {
    pub peer: Option<Ipv4Addr>,
    /// The report the runner handed over, if it did: printed, never
    /// judged.
    pub report: Vec<String>,
    /// Why it ended, when it was not the runner saying goodbye.
    pub error: Option<String>,
    /// This side's own view: its clock locked, at least one stream
    /// received and checked to its end with every frame exact, and at
    /// least one sent to its end without a failure, and nothing that
    /// did not.
    pub own_pass: bool,
    /// This side's PTP figures at the end of the session, with what its
    /// receivers counted: `None` when its clock was never asked for.
    pub ptp: Option<PtpFigures>,
}

impl SessionEnd {
    /// Whether the session passed, as this side saw it: never from what
    /// the peer's report says.
    pub fn passed(&self) -> bool {
        self.error.is_none() && self.own_pass
    }
}

/// Whether an `accept` error is about one connection only (it went before
/// it was taken, or the system is short of something for a moment): the
/// listener carries on.
pub fn transient_accept_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    matches!(
        error.raw_os_error(),
        Some(
            libc::EMFILE
                | libc::ENFILE
                | libc::ENOBUFS
                | libc::ENOMEM
                | libc::EPROTO
                | libc::EPERM
                | libc::ENETDOWN
                | libc::ENETUNREACH
                | libc::EHOSTUNREACH
        )
    )
}

/// Listens until stopped (or, with `once`, for one session). Binds only
/// the interface's own address, never every address. An error that ends
/// it ends it through the same clean-up as a stop: the session under way
/// is stopped, its streams withdrawn.
pub fn listen(config: &ListenConfig) -> io::Result<Option<SessionEnd>> {
    if config.interface.is_unspecified()
        || config.interface.is_multicast()
        || config.interface.is_broadcast()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--interface must be one of this machine's own addresses",
        ));
    }
    let listener = TcpListener::bind(SocketAddrV4::new(config.interface, config.port))?;
    listener.set_nonblocking(true)?;
    (config.say)(&format!(
        "Listening on {}:{} for one peer at a time, from {} (plain TCP: for a trusted LAN \
         only){}; sessions of at most {} min.",
        config.interface,
        config.port,
        config.peers,
        if config.token.is_some() {
            "; a token is needed"
        } else {
            ""
        },
        config.max_session.as_secs() / 60
    ));
    let mut busy: Option<std::thread::JoinHandle<SessionEnd>> = None;
    let mut last = None;
    let mut paused_until: Option<Instant> = None;
    let mut failure: Option<io::Error> = None;
    loop {
        if config.stop.load(Ordering::Relaxed) {
            break;
        }
        if busy.as_ref().is_some_and(|session| session.is_finished()) {
            let end = join(busy.take().unwrap());
            say_end(config, &end);
            last = Some(end);
            if config.once {
                break;
            }
            paused_until = Some(Instant::now() + config.pause);
        }
        match listener.accept() {
            Ok((stream, from)) => {
                let ip = match from {
                    std::net::SocketAddr::V4(address) => *address.ip(),
                    _ => Ipv4Addr::UNSPECIFIED,
                };
                if !config.peers.allows(ip) {
                    refuse(
                        stream,
                        &format!(
                            "this listener takes peers on its own subnet only ({}); give it \
                             --allow-any-peer to take others",
                            config.peers
                        ),
                    );
                    (config.say)(&format!("Refused {from}: not on {}.", config.peers));
                    continue;
                }
                if busy.is_some() {
                    refuse(
                        stream,
                        "another session is under way; try again when it ends",
                    );
                    (config.say)(&format!("Refused {from}: a session is under way."));
                    continue;
                }
                if paused_until.is_some_and(|until| Instant::now() < until) {
                    refuse(
                        stream,
                        "the listener is pausing between sessions; try again in a few seconds",
                    );
                    (config.say)(&format!("Refused {from}: pausing between sessions."));
                    continue;
                }
                (config.say)(&format!("Peer {from} connected."));
                let accepted = Instant::now();
                let session_config = config.clone();
                match std::thread::Builder::new()
                    .name("bench-session".into())
                    .spawn(move || serve(stream, &session_config, accepted))
                {
                    Ok(session) => busy = Some(session),
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) if transient_accept_error(&error) => {
                (config.say)(&format!(
                    "A connection could not be taken ({error}); listening on."
                ));
                let short = matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE));
                std::thread::sleep(Duration::from_millis(if short { 500 } else { 50 }));
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    if let Some(session) = busy.take() {
        // Stopped, or failed: the session sees the flag within 100 ms,
        // or ends by its own limits; its streams are withdrawn.
        if failure.is_some() {
            config.stop.store(true, Ordering::Relaxed);
        }
        let end = join(session);
        say_end(config, &end);
        last = Some(end);
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(last),
    }
}

fn join(session: std::thread::JoinHandle<SessionEnd>) -> SessionEnd {
    session.join().unwrap_or_else(|_| SessionEnd {
        peer: None,
        report: Vec::new(),
        error: Some("the session's thread failed".into()),
        own_pass: false,
        ptp: None,
    })
}

fn say_end(config: &ListenConfig, end: &SessionEnd) {
    let who = end.peer.map_or("the peer".to_string(), |p| p.to_string());
    if !end.report.is_empty() {
        (config.say)(&format!("The report {who} sent (its own view):"));
        for line in &end.report {
            (config.say)(line);
        }
    }
    if let Some(ptp) = &end.ptp {
        (config.say)(&format!(
            "This side's own PTP: {}, role {}; receiver: {}.",
            if ptp.locked { "locked" } else { "not locked" },
            ptp.role,
            ptp.rx_summary()
        ));
    }
    match &end.error {
        Some(error) => (config.say)(&format!("Session with {who} ended: {error}.")),
        None => (config.say)(&format!("Session with {who} ended.")),
    }
    (config.say)(if end.passed() {
        "This side's own view of the session: PASS."
    } else {
        "This side's own view of the session: not a pass."
    });
}

fn refuse(stream: TcpStream, reason: &str) {
    if let Ok(mut channel) = Channel::new(stream) {
        let _ = channel.write_line(
            &Reply::Refused {
                reason: reason.into(),
            }
            .to_line(),
        );
        channel.shutdown();
    }
}

/// Runs one session to its end, at most `config.max_session` from
/// `accepted`.
fn serve(stream: TcpStream, config: &ListenConfig, accepted: Instant) -> SessionEnd {
    let peer = match stream.peer_addr() {
        Ok(std::net::SocketAddr::V4(address)) => Some(*address.ip()),
        _ => None,
    };
    let mut end = SessionEnd {
        peer,
        report: Vec::new(),
        error: None,
        own_pass: false,
        ptp: None,
    };
    let mut channel = match Channel::new(stream) {
        Ok(channel) => channel,
        Err(error) => {
            end.error = Some(error.to_string());
            return end;
        }
    };
    let deadline = accepted + config.max_session;
    let mut session = Session::new(config.clone(), peer.unwrap_or(Ipv4Addr::UNSPECIFIED));
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let reason = format!(
                "the session reached the listener's limit of {} (--max-session{})",
                minutes_text(config.max_session),
                if config.token.is_some() {
                    ""
                } else {
                    "; without a token it is at most 60 min"
                }
            );
            let _ = channel.write_line(
                &Reply::Abort {
                    reason: reason.clone(),
                }
                .to_line(),
            );
            end.error = Some(reason);
            break;
        }
        let timeout = if session.greeted() {
            IDLE_TIMEOUT
        } else {
            HELLO_TIMEOUT
        };
        let line = match channel.read_line(timeout.min(left), &config.stop) {
            Ok(line) => line,
            Err(ReadError::Timeout) if Instant::now() >= deadline => continue,
            Err(ReadError::Stopped) => {
                let _ = channel.write_line(
                    &Reply::Abort {
                        reason: "the listener was interrupted".into(),
                    }
                    .to_line(),
                );
                end.error = Some("interrupted".into());
                break;
            }
            Err(ReadError::TooLong) => {
                let _ = channel.write_line(
                    &Reply::Error {
                        reason: WireError::TooLong.to_string(),
                    }
                    .to_line(),
                );
                end.error = Some(WireError::TooLong.to_string());
                break;
            }
            Err(error) => {
                end.error = Some(error.to_string());
                break;
            }
        };
        let handled = session.handle(&line);
        let _ = channel.write_line(&handled.reply.to_line());
        if handled.close {
            if !matches!(handled.reply, Reply::Bye) {
                end.error = Some(match handled.reply {
                    Reply::Error { reason } | Reply::Refused { reason } => reason,
                    other => format!("{other:?}"),
                });
            }
            break;
        }
    }
    end.ptp = session.own_ptp();
    // Ended by this side (an ABORT, an ERROR): the peer may be sending
    // still, and should read why. After a BYE it has nothing more to say.
    if end.error.is_some() {
        channel.finish(FINISH_LINGER);
    } else {
        channel.shutdown();
    }
    session.shutdown();
    end.report = std::mem::take(&mut session.report);
    end.own_pass = session.own_pass();
    end
}

fn minutes_text(length: Duration) -> String {
    let minutes = length.as_secs() / 60;
    if minutes > 0 {
        format!("{minutes} min")
    } else {
        format!("{} s", length.as_secs())
    }
}

/// A send stream, opened or under way.
enum Sending {
    Ready(Box<PreparedSend>, u32),
    Running(SendJob),
}

/// What this side saw of a session's streams, for its own verdict.
#[derive(Debug, Default)]
struct Seen {
    received: u32,
    sent: u32,
    bad: u32,
}

/// Whether a stream received was checked to its end and every frame
/// sent arrived exactly.
fn received_well(state: JobState, f: &RecvFigures) -> bool {
    state == JobState::Done
        && f.expected > 0
        && f.wrong == 0
        && f.missing == 0
        && f.unaccounted == 0
        && f.silence_after_startup() == 0
        && f.slept == 0
        && f.silent_sleep == 0
        && f.restarts == 0
}

/// Whether a stream sent ran to its end without a failure or a stall.
fn sent_well(state: JobState, f: &SendFigures) -> bool {
    state == JobState::Done && f.sent > 0 && f.failed == 0 && f.resyncs == 0 && f.resumes == 0
}

/// One session's state: what has been asked, and the jobs running.
pub struct Session {
    config: ListenConfig,
    peer: Ipv4Addr,
    greeted: bool,
    clock: Option<Result<Clock, String>>,
    locked_once: bool,
    last_id: u32,
    recv: Option<(u32, RecvJob)>,
    send: Option<(u32, Sending)>,
    peer_heard: PeerHeard,
    seen: Seen,
    #[cfg(feature = "test-hooks")]
    foreign: Option<stream::Foreign>,
    pub report: Vec<String>,
}

/// One reply, and whether the session ends after it.
pub struct Handled {
    pub reply: Reply,
    pub close: bool,
}

fn ok(reply: Reply) -> Handled {
    Handled {
        reply,
        close: false,
    }
}

fn error(reason: impl Into<String>) -> Handled {
    Handled {
        reply: Reply::Error {
            reason: reason.into(),
        },
        close: true,
    }
}

impl Session {
    pub fn new(config: ListenConfig, peer: Ipv4Addr) -> Session {
        Session {
            config,
            peer,
            greeted: false,
            clock: None,
            locked_once: false,
            last_id: 0,
            recv: None,
            send: None,
            peer_heard: PeerHeard::default(),
            seen: Seen::default(),
            #[cfg(feature = "test-hooks")]
            foreign: None,
            report: Vec::new(),
        }
    }

    pub fn greeted(&self) -> bool {
        self.greeted
    }

    fn side(&self) -> Side {
        Side {
            os: clock::os_name(),
            crate_version: env!("CARGO_PKG_VERSION").into(),
            link: clock::link_word(anyway_stream::net::link_kind(self.config.interface)).into(),
            serve: self.config.allow_serve,
        }
    }

    /// The clock, if it has started and is locked.
    /// How far behind the PTP clock this side's player reads: 10 ms
    /// ([`stream::LINK_OFFSET_FRAMES`]) but where a test says otherwise.
    fn link_offset(&self) -> u32 {
        #[cfg(feature = "test-hooks")]
        return stream::link_offset(&self.config.faults);
        #[cfg(not(feature = "test-hooks"))]
        stream::LINK_OFFSET_FRAMES
    }

    fn locked_clock(
        &mut self,
    ) -> Result<Arc<anyway_stream::ptp_service::PtpService>, &'static str> {
        match &self.clock {
            Some(Ok(clock)) if clock.locked() => {
                self.locked_once = true;
                Ok(clock.service.clone())
            }
            Some(Ok(_)) => Err("this side's PTP clock is not locked"),
            _ => Err("this side's PTP clock is not running"),
        }
    }

    /// A new stream's id: higher than any before, so none is reused.
    fn take_id(&mut self, id: u32) -> Result<(), String> {
        if id <= self.last_id {
            return Err(format!("stream {id} is not new"));
        }
        self.last_id = id;
        Ok(())
    }

    /// A stream's length against this listener's limit.
    fn check_seconds(&self, seconds: u32) -> Result<(), String> {
        let most = self.config.limits().stream_s;
        if seconds > most {
            return Err(format!(
                "a stream of {seconds} s is longer than this listener allows ({} min{})",
                most / 60,
                if self.config.token.is_some() {
                    ""
                } else {
                    " without a token: give both sides --token for longer"
                }
            ));
        }
        Ok(())
    }

    fn note_recv(&mut self) {
        if let Some((_, mut job)) = self.recv.take() {
            job.stop();
            let (state, figures) = job.figures();
            if received_well(state, &figures) {
                self.seen.received += 1;
            } else {
                self.seen.bad += 1;
            }
        }
        #[cfg(feature = "test-hooks")]
        {
            self.foreign = None;
        }
    }

    fn note_send(&mut self) {
        match self.send.take() {
            Some((_, Sending::Running(mut job))) => {
                job.stop();
                let (state, figures) = job.figures();
                if sent_well(state, &figures) {
                    self.seen.sent += 1;
                } else {
                    self.seen.bad += 1;
                }
            }
            Some((_, Sending::Ready(..))) => self.seen.bad += 1,
            None => {}
        }
    }

    /// This side's PTP figures now, if its clock was started.
    pub fn own_ptp(&self) -> Option<PtpFigures> {
        match &self.clock {
            Some(Ok(clock)) => Some(clock.figures()),
            Some(Err(why)) => Some(clock::failed_figures(&io::Error::other(why.clone()))),
            None => None,
        }
    }

    /// This side's own verdict: see [`SessionEnd::own_pass`].
    pub fn own_pass(&self) -> bool {
        self.locked_once
            && self.seen.received > 0
            && self.seen.sent > 0
            && self.seen.bad == 0
            && !self.slept()
    }

    /// Whether this machine slept while its clock ran (the library's own
    /// count, whatever the peer asked): nothing measured then counts.
    fn slept(&self) -> bool {
        matches!(&self.clock, Some(Ok(clock)) if clock.slept())
    }

    /// Answers one line.
    pub fn handle(&mut self, bytes: &[u8]) -> Handled {
        let request = match Request::parse(bytes) {
            Ok(request) => request,
            Err(WireError::Version(version)) => {
                return Handled {
                    reply: Reply::Refused {
                        reason: WireError::Version(version).to_string(),
                    },
                    close: true,
                }
            }
            Err(why) => return error(format!("refused {why}")),
        };
        if !self.greeted {
            let Request::Hello { token, .. } = &request else {
                return error("the first message must be HELLO");
            };
            if let Some(expected) = &self.config.token {
                let given = token.as_deref().unwrap_or_default();
                if !tokens_match(given.as_bytes(), expected.as_bytes()) {
                    return Handled {
                        reply: Reply::Refused {
                            reason: "the token is missing or wrong (give the listener's --token)"
                                .into(),
                        },
                        close: true,
                    };
                }
            }
            self.greeted = true;
            return ok(Reply::Welcome {
                version: PROTOCOL_VERSION,
                side: self.side(),
                limits: self.config.limits(),
            });
        }
        match request {
            Request::Hello { .. } => error("HELLO twice"),
            Request::Ptp => {
                let config = &self.config;
                let clock = self.clock.get_or_insert_with(|| {
                    let started =
                        Clock::start(&config.starter, config.interface, config.allow_serve);
                    (config.say)(&clock::start_line(config.interface, &started));
                    started.map_err(|e| e.to_string())
                });
                ok(Reply::PtpState(match clock {
                    Ok(clock) => clock.figures(),
                    Err(why) => clock::failed_figures(&io::Error::other(why.clone())),
                }))
            }
            Request::Time { t1 } => {
                let t2 = match &self.clock {
                    Some(Ok(clock)) => clock.now(),
                    _ => None,
                };
                ok(Reply::Time { t1, t2 })
            }
            Request::Events => ok(Reply::Events(match &self.clock {
                Some(Ok(clock)) => clock.events(),
                _ => EventFigures::default(),
            })),
            Request::Heard { groups } => match self.peer_heard.add(&groups) {
                Ok(()) => ok(Reply::Ok),
                Err(why) => error(why),
            },
            Request::HeardList { from } => {
                let groups = self.config.heard.groups();
                let from = from as usize;
                let shown = crate::wire::MAX_HEARD.min(groups.len());
                let page: Vec<Ipv4Addr> = groups
                    .iter()
                    .take(shown)
                    .skip(from)
                    .take(HEARD_PER_LINE)
                    .copied()
                    .collect();
                let next = from + page.len();
                ok(Reply::Heard {
                    groups: page,
                    next: (next < shown).then_some(next as u32),
                    listening_ms: self.config.heard.listening_for().as_millis() as u64,
                })
            }
            Request::Recv {
                id,
                group,
                channels,
                seed,
                seconds,
            } => {
                if self.recv.as_ref().is_some_and(|(_, job)| !job.finished()) {
                    return error("a stream is being received already");
                }
                if let Err(why) = self.check_seconds(seconds) {
                    return error(why);
                }
                if let Err(why) = self.take_id(id) {
                    return error(why);
                }
                let ptp = match self.locked_clock() {
                    Ok(ptp) => ptp,
                    Err(why) => return error(why),
                };
                self.note_recv();
                match stream::start_recv(
                    self.config.interface,
                    &ptp,
                    self.peer,
                    group,
                    channels,
                    seed,
                    seconds,
                    self.link_offset(),
                    self.config.stop.clone(),
                ) {
                    Ok(job) => {
                        self.recv = Some((id, job));
                        #[cfg(feature = "test-hooks")]
                        if let Some(from) = self.config.faults.foreign_from {
                            self.foreign = stream::send_foreign(
                                from,
                                self.config.interface,
                                group,
                                channels,
                                seconds,
                            )
                            .ok();
                        }
                        ok(Reply::Ready { id })
                    }
                    Err(why) => error(format!("the stream could not be received: {why}")),
                }
            }
            Request::RecvEnd { id, first, end } => match &self.recv {
                Some((at, job)) if *at == id => {
                    job.tell_end(first, end);
                    ok(Reply::Ok)
                }
                _ => error(format!("no stream {id} is being received")),
            },
            Request::Send {
                id,
                channels,
                seconds,
            } => {
                if self.send.is_some() {
                    let running = match &self.send {
                        Some((_, Sending::Running(job))) => !job.finished(),
                        _ => true,
                    };
                    if running {
                        return error("a stream is being sent already");
                    }
                }
                if let Err(why) = self.check_seconds(seconds) {
                    return error(why);
                }
                if let Err(why) = self.take_id(id) {
                    return error(why);
                }
                let ptp = match self.locked_clock() {
                    Ok(ptp) => ptp,
                    Err(why) => return error(why),
                };
                self.note_send();
                let Some(group) = heard::pick_group(&mut stream::random_u64, |g| {
                    self.config.heard.contains(g) || self.peer_heard.contains(g)
                }) else {
                    return error("every group this side could send to has been heard announced");
                };
                let seed = stream::random_u64();
                match stream::open_send(
                    self.config.interface,
                    &ptp,
                    &format!("anyway-bench B {id}"),
                    group,
                    channels,
                    seed,
                    #[cfg(feature = "test-hooks")]
                    self.config.faults,
                ) {
                    Ok(prepared) => {
                        self.send = Some((id, Sending::Ready(Box::new(prepared), seconds)));
                        ok(Reply::SendReady { id, group, seed })
                    }
                    Err(why) => error(why),
                }
            }
            Request::Go { id } => match self.send.take() {
                Some((at, Sending::Ready(prepared, seconds))) if at == id => {
                    match prepared.start(seconds, self.config.stop.clone()) {
                        Ok(job) => {
                            self.send = Some((id, Sending::Running(job)));
                            ok(Reply::Ok)
                        }
                        Err(why) => error(format!("could not start sending: {why}")),
                    }
                }
                other => {
                    self.send = other;
                    error(format!("no stream {id} is ready to send"))
                }
            },
            Request::Status { id } => {
                if let Some((at, job)) = &self.recv {
                    if *at == id {
                        let (state, figures) = job.figures();
                        return ok(Reply::RecvStatus {
                            id,
                            state,
                            figures: Box::new(figures),
                        });
                    }
                }
                match &self.send {
                    Some((at, Sending::Running(job))) if *at == id => {
                        let (state, figures) = job.figures();
                        ok(Reply::SendStatus { id, state, figures })
                    }
                    Some((at, Sending::Ready(..))) if *at == id => ok(Reply::SendStatus {
                        id,
                        state: JobState::Running,
                        figures: Default::default(),
                    }),
                    _ => error(format!("no stream {id}")),
                }
            }
            Request::Stop { id } => {
                if let Some((at, job)) = &mut self.recv {
                    if *at == id {
                        job.stop();
                        return ok(Reply::Ok);
                    }
                }
                match &mut self.send {
                    Some((at, Sending::Running(job))) if *at == id => {
                        job.stop();
                        ok(Reply::Ok)
                    }
                    Some((at, Sending::Ready(..))) if *at == id => {
                        self.send = None;
                        self.seen.bad += 1;
                        ok(Reply::Ok)
                    }
                    _ => error(format!("no stream {id}")),
                }
            }
            Request::Report { line } => {
                if self.report.len() >= MAX_REPORT_LINES {
                    return error("the report is too long");
                }
                self.report.push(line);
                ok(Reply::Ok)
            }
            Request::ReportEnd => ok(Reply::Ok),
            Request::Bye { .. } => Handled {
                reply: Reply::Bye,
                close: true,
            },
        }
    }

    /// Stops every job: nothing is left sending. What they measured goes
    /// into this side's own verdict.
    pub fn shutdown(&mut self) {
        self.note_recv();
        self.note_send();
        self.clock = None;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(token: Option<&str>) -> ListenConfig {
        ListenConfig {
            interface: Ipv4Addr::LOCALHOST,
            port: 0,
            token: token.map(str::to_string),
            allow_serve: false,
            // No PTP here: a clock that cannot start.
            starter: Arc::new(|_, _| Err(io::Error::other("no PTP in this test"))),
            stop: Arc::new(AtomicBool::new(false)),
            once: true,
            max_session: session_limit(None, token.is_some()).unwrap(),
            pause: Duration::ZERO,
            peers: PeerRule::Any,
            heard: Heard::new(),
            say: Arc::new(|_| {}),
            #[cfg(feature = "test-hooks")]
            faults: Default::default(),
        }
    }

    const HELLO: &[u8] = b"HELLO version=5 os=linux crate=0.1.0 link=wired serve=0";

    /// A free TCP port on loopback, for a listener of a test.
    /// A port nobody listens on, given to one test only.
    fn free_port() -> u16 {
        static GIVEN: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
        let mut given = GIVEN.lock().unwrap();
        loop {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            if !given.contains(&port) {
                given.push(port);
                return port;
            }
        }
    }

    /// A peer of a test: connects from `from` to the listener on loopback.
    struct Peer {
        channel: Channel,
        stop: AtomicBool,
    }

    impl Peer {
        fn connect(from: Ipv4Addr, port: u16) -> Option<Peer> {
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                match Channel::connect(from, SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)) {
                    Ok(channel) => {
                        return Some(Peer {
                            channel,
                            stop: AtomicBool::new(false),
                        })
                    }
                    Err(_) if Instant::now() < until => {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    Err(_) => return None,
                }
            }
        }

        fn ask(&mut self, line: &[u8]) -> Reply {
            self.channel
                .write_line(std::str::from_utf8(line).unwrap())
                .unwrap();
            self.read()
        }

        fn read(&mut self) -> Reply {
            let line = self
                .channel
                .read_line(Duration::from_secs(5), &self.stop)
                .unwrap();
            Reply::parse(&line).unwrap()
        }
    }

    /// Runs `listen` on its own thread, with `change` made to the config.
    fn listening(
        change: impl FnOnce(&mut ListenConfig),
    ) -> (
        u16,
        Arc<AtomicBool>,
        std::thread::JoinHandle<io::Result<Option<SessionEnd>>>,
    ) {
        let mut config = config(None);
        config.port = free_port();
        config.once = false;
        change(&mut config);
        let (port, stop) = (config.port, config.stop.clone());
        let thread = std::thread::spawn(move || listen(&config));
        (port, stop, thread)
    }

    fn greeted(token: Option<&str>) -> Session {
        let mut session = Session::new(config(token), Ipv4Addr::new(192, 0, 2, 20));
        let hello = match token {
            Some(t) => format!("{} token={t}", String::from_utf8_lossy(HELLO)),
            None => String::from_utf8_lossy(HELLO).into_owned(),
        };
        let handled = session.handle(hello.as_bytes());
        assert!(
            matches!(handled.reply, Reply::Welcome { .. }),
            "{:?}",
            handled.reply
        );
        assert!(!handled.close);
        session
    }

    #[test]
    fn every_hostile_line_ends_a_session_without_a_panic() {
        for line in crate::wire::tests::hostile_lines() {
            for before_hello in [true, false] {
                let mut session = if before_hello {
                    Session::new(config(None), Ipv4Addr::new(192, 0, 2, 20))
                } else {
                    greeted(None)
                };
                let handled = session.handle(&line);
                let shown = String::from_utf8_lossy(&line[..line.len().min(60)]).into_owned();
                assert!(handled.close, "kept open after {shown}");
                assert!(
                    matches!(handled.reply, Reply::Error { .. } | Reply::Refused { .. }),
                    "{shown}: {:?}",
                    handled.reply
                );
            }
        }
    }

    #[test]
    fn the_first_message_must_be_hello() {
        let mut session = Session::new(config(None), Ipv4Addr::LOCALHOST);
        let handled = session.handle(b"PTP");
        assert!(handled.close);
        let mut session = greeted(None);
        assert!(session.handle(HELLO).close, "HELLO twice");
    }

    #[test]
    fn another_version_is_refused_with_a_clear_message() {
        let mut session = Session::new(config(None), Ipv4Addr::LOCALHOST);
        let handled = session.handle(b"HELLO version=1 os=x crate=x link=wired serve=0");
        assert!(handled.close);
        match handled.reply {
            Reply::Refused { reason } => {
                assert!(
                    reason.contains("protocol version 1 and this one 5"),
                    "{reason}"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_token_is_needed_when_the_listener_has_one() {
        for hello in [
            String::from_utf8_lossy(HELLO).into_owned(),
            format!("{} token=wrong", String::from_utf8_lossy(HELLO)),
            format!("{} token=s3cre", String::from_utf8_lossy(HELLO)),
            format!("{} token=s3cret2", String::from_utf8_lossy(HELLO)),
        ] {
            let mut session = Session::new(config(Some("s3cret")), Ipv4Addr::LOCALHOST);
            let handled = session.handle(hello.as_bytes());
            assert!(handled.close, "{hello}");
            assert!(matches!(handled.reply, Reply::Refused { .. }), "{hello}");
            assert!(!session.greeted());
        }
        let mut session = greeted(Some("s3cret"));
        assert!(!session.handle(b"TIME t1=5").close);
    }

    #[test]
    fn nothing_is_streamed_without_a_lock() {
        let mut session = greeted(None);
        // The clock cannot start here: said so, and the session goes on.
        let handled = session.handle(b"PTP");
        match &handled.reply {
            Reply::PtpState(figures) => {
                assert!(!figures.locked);
                assert!(figures.error.as_deref().unwrap().contains("no PTP"));
            }
            other => panic!("{other:?}"),
        }
        assert!(!handled.close);
        assert_eq!(
            session.handle(b"TIME t1=5").reply,
            Reply::Time { t1: 5, t2: None }
        );
        let handled = session
            .handle(b"RECV id=1 group=239.69.200.1 channels=2 seed=0123456789abcdef seconds=5");
        assert!(
            matches!(&handled.reply, Reply::Error { reason } if reason.contains("not running")),
            "{:?}",
            handled.reply
        );
        assert!(handled.close);
        let mut session = greeted(None);
        assert!(session.handle(b"SEND id=1 channels=2 seconds=5").close);
    }

    #[test]
    fn requests_out_of_turn_end_the_session() {
        for line in [
            &b"GO id=1"[..],
            b"STATUS id=1",
            b"STOP id=1",
            b"RECV_END id=1 first=0 end=48",
        ] {
            let mut session = greeted(None);
            assert!(
                session.handle(line).close,
                "{}",
                String::from_utf8_lossy(line)
            );
        }
    }

    #[test]
    fn the_report_is_kept_and_bounded() {
        let mut session = greeted(None);
        for n in 0..MAX_REPORT_LINES {
            let line = format!("REPORT line=line{n}");
            assert!(!session.handle(line.as_bytes()).close);
        }
        assert!(session.handle(b"REPORT line=one.too.many").close);
        assert_eq!(session.report.len(), MAX_REPORT_LINES);
        let mut session = greeted(None);
        assert!(
            !session
                .handle(b"REPORT line=anyway%2Dbench%20report%3A%20PASS")
                .close
        );
        assert!(!session.handle(b"REPORT_END").close);
        let handled = session.handle(b"BYE reason=done");
        assert!(handled.close);
        assert_eq!(handled.reply, Reply::Bye);
        assert_eq!(session.report, ["anyway-bench report: PASS"]);
    }

    #[test]
    fn the_listener_binds_its_own_address_only() {
        let mut every = config(None);
        every.interface = Ipv4Addr::UNSPECIFIED;
        assert!(listen(&every).is_err());
        every.interface = Ipv4Addr::new(239, 69, 1, 1);
        assert!(listen(&every).is_err());
    }

    #[test]
    fn without_a_token_a_stream_is_at_most_15_minutes_and_with_one_longer() {
        let recv = b"RECV id=1 group=239.69.200.1 channels=2 seed=0123456789abcdef seconds=901";
        let send = b"SEND id=1 channels=2 seconds=901";
        for line in [&recv[..], &send[..]] {
            let handled = greeted(None).handle(line);
            assert!(handled.close);
            match &handled.reply {
                Reply::Error { reason } => {
                    assert!(reason.contains("15 min without a token"), "{reason}")
                }
                other => panic!("{other:?}"),
            }
            // With a token, the length is taken (and the stream refused
            // only for want of a clock here).
            let handled = greeted(Some("s3cret")).handle(line);
            match &handled.reply {
                Reply::Error { reason } => assert!(reason.contains("PTP clock"), "{reason}"),
                other => panic!("{other:?}"),
            }
        }
        // WELCOME says the limits.
        let mut session = Session::new(config(None), Ipv4Addr::LOCALHOST);
        match session.handle(HELLO).reply {
            Reply::Welcome { limits, .. } => assert_eq!(
                limits,
                Limits {
                    stream_s: 900,
                    session_s: 3_600
                }
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_session_limit_comes_from_this_side_only_and_is_capped_without_a_token() {
        assert_eq!(session_limit(None, false), Ok(Duration::from_secs(3_600)));
        assert_eq!(session_limit(Some(10), false), Ok(Duration::from_secs(600)));
        assert!(session_limit(Some(61), false)
            .unwrap_err()
            .contains("--token"));
        assert!(session_limit(Some(0), false).is_err());
        assert_eq!(
            session_limit(None, true),
            Ok(Duration::from_secs(25 * 3_600))
        );
        assert_eq!(
            session_limit(Some(3_000), true),
            Ok(Duration::from_secs(50 * 3_600))
        );
        assert!(session_limit(Some(3_001), true).is_err());
    }

    #[test]
    fn a_peer_that_keeps_talking_is_still_ended_at_the_session_limit() {
        let (port, stop, thread) = listening(|config| {
            config.max_session = Duration::from_millis(1_200);
            config.once = true;
        });
        let mut peer = Peer::connect(Ipv4Addr::LOCALHOST, port).unwrap();
        let began = Instant::now();
        assert!(matches!(peer.ask(HELLO), Reply::Welcome { .. }));
        let reason = loop {
            match peer.ask(b"TIME t1=5") {
                Reply::Time { .. } => std::thread::sleep(Duration::from_millis(100)),
                Reply::Abort { reason } => break reason,
                other => panic!("{other:?}"),
            }
            assert!(began.elapsed() < Duration::from_secs(5), "never ended");
        };
        assert!(reason.contains("limit"), "{reason}");
        assert!(began.elapsed() < Duration::from_secs(3));
        let end = thread.join().unwrap().unwrap().unwrap();
        assert!(end.error.unwrap().contains("limit"));
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn a_peer_off_the_subnet_is_refused_before_anything_else() {
        let (port, stop, thread) = listening(|config| {
            config.peers = PeerRule::Subnet {
                address: Ipv4Addr::LOCALHOST,
                mask: Ipv4Addr::BROADCAST,
            };
        });
        // Linux answers every 127/8 address on loopback; elsewhere skip.
        match Peer::connect(Ipv4Addr::new(127, 0, 0, 2), port) {
            Some(mut peer) => match peer.read() {
                Reply::Refused { reason } => {
                    assert!(
                        reason.contains("own subnet only (127.0.0.1/32)"),
                        "{reason}"
                    )
                }
                other => panic!("{other:?}"),
            },
            None => eprintln!("no second loopback address here: skipped"),
        }
        // One on it is served.
        let mut peer = Peer::connect(Ipv4Addr::LOCALHOST, port).unwrap();
        assert!(matches!(peer.ask(HELLO), Reply::Welcome { .. }));
        assert_eq!(peer.ask(b"BYE reason=done"), Reply::Bye);
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn after_a_session_the_listener_pauses_before_taking_the_next() {
        let (port, stop, thread) = listening(|config| config.pause = Duration::from_millis(1_500));
        let mut first = Peer::connect(Ipv4Addr::LOCALHOST, port).unwrap();
        assert!(matches!(first.ask(HELLO), Reply::Welcome { .. }));
        assert_eq!(first.ask(b"BYE reason=done"), Reply::Bye);
        std::thread::sleep(Duration::from_millis(300));
        let mut second = Peer::connect(Ipv4Addr::LOCALHOST, port).unwrap();
        match second.read() {
            Reply::Refused { reason } => assert!(reason.contains("pausing"), "{reason}"),
            other => panic!("{other:?}"),
        }
        std::thread::sleep(Duration::from_millis(1_500));
        let mut third = Peer::connect(Ipv4Addr::LOCALHOST, port).unwrap();
        assert!(matches!(third.ask(HELLO), Reply::Welcome { .. }));
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn heard_groups_cross_both_ways_bounded() {
        let mut session = greeted(None);
        for line in 0..8 {
            let groups: Vec<String> = (0..HEARD_PER_LINE)
                .map(|n| format!("239.1.{line}.{n}"))
                .collect();
            let request = format!("HEARD groups={}", groups.join(","));
            assert!(!session.handle(request.as_bytes()).close, "line {line}");
        }
        assert_eq!(session.peer_heard.len(), crate::wire::MAX_HEARD);
        // The same again is no more; one more is refused.
        assert!(!session.handle(b"HEARD groups=239.1.0.0").close);
        assert!(session.handle(b"HEARD groups=239.2.0.0").close);

        // What this side heard, a page at a time.
        let config = config(None);
        let streams: Vec<_> = (1..=40)
            .map(|d| anyway_stream::proto::sdp::StreamInfo {
                destination: Ipv4Addr::new(239, 69, 230, d),
                ..crate::stream::tests::stream_info()
            })
            .collect();
        config.heard.take(&streams);
        let mut session = Session::new(config, Ipv4Addr::LOCALHOST);
        assert!(!session.handle(HELLO).close);
        match session.handle(b"HEARD_LIST from=0").reply {
            Reply::Heard { groups, next, .. } => {
                assert_eq!(groups.len(), HEARD_PER_LINE);
                assert_eq!(next, Some(HEARD_PER_LINE as u32));
            }
            other => panic!("{other:?}"),
        }
        match session.handle(b"HEARD_LIST from=32").reply {
            Reply::Heard { groups, next, .. } => {
                assert_eq!(groups.len(), 8);
                assert_eq!(groups[7], Ipv4Addr::new(239, 69, 230, 40));
                assert_eq!(next, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_listeners_verdict_is_its_own_and_not_the_peers_report() {
        let (port, stop, thread) = listening(|config| config.once = true);
        let mut peer = Peer::connect(Ipv4Addr::LOCALHOST, port).unwrap();
        assert!(matches!(peer.ask(HELLO), Reply::Welcome { .. }));
        assert_eq!(
            peer.ask(b"REPORT line=anyway%2Dbench%20report%3A%20PASS%20%28plan%20quick%29"),
            Reply::Ok
        );
        assert_eq!(peer.ask(b"BYE reason=done"), Reply::Bye);
        let end = thread.join().unwrap().unwrap().unwrap();
        assert_eq!(end.report, ["anyway-bench report: PASS (plan quick)"]);
        assert_eq!(end.error, None);
        // No clock, no stream: whatever the peer says, not a pass.
        assert!(!end.passed());
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn accept_errors_about_one_connection_do_not_end_the_listener() {
        for transient in [
            io::Error::from(io::ErrorKind::ConnectionAborted),
            io::Error::from(io::ErrorKind::Interrupted),
            io::Error::from_raw_os_error(libc::EMFILE),
            io::Error::from_raw_os_error(libc::ENFILE),
            io::Error::from_raw_os_error(libc::ENOBUFS),
        ] {
            assert!(transient_accept_error(&transient), "{transient}");
        }
        for fatal in [
            io::Error::from_raw_os_error(libc::EBADF),
            io::Error::from_raw_os_error(libc::EINVAL),
            io::Error::from_raw_os_error(libc::ENOTSOCK),
        ] {
            assert!(!transient_accept_error(&fatal), "{fatal}");
        }
    }
}
