// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso-bench listen`: waits for a peer on one address, and does
//! what it asks among the fixed steps, one peer at a time.
//!
//! What a peer can make this side do is only what [`Request`] holds:
//! start this side's PTP clock (following only, unless this side was
//! started with `--allow-serve`), stamp its PTP time, receive and check a
//! stream on a group in 239.69.0.0/16, or send the test signal to a group
//! this side picks (in 239.69.192.0 to 239.69.254.255), on port 5004, for
//! at most 24 hours, one stream each way at a time, and at most 64 in a
//! session. Every request is answered at once; any line that does not
//! parse, or asks for something out of turn, ends the session.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::clock::{self, Clock, PtpStarter};
use crate::control::{Channel, ReadError, HELLO_TIMEOUT, IDLE_TIMEOUT};
use crate::stream::{self, PreparedSend, RecvJob, SendJob};
use crate::wire::{
    tokens_match, JobState, Reply, Request, Side, WireError, MAX_REPORT_LINES, PROTOCOL_VERSION,
};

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
    /// Where lines for the person at this machine go.
    pub say: Arc<dyn Fn(&str) + Send + Sync>,
    #[cfg(feature = "test-hooks")]
    pub faults: stream::Faults,
}

/// What a session came to, for `listen --once`'s exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEnd {
    pub peer: Option<Ipv4Addr>,
    /// The report the runner handed over, if it did.
    pub report: Vec<String>,
    /// Why it ended, when it was not the runner saying goodbye.
    pub error: Option<String>,
}

impl SessionEnd {
    /// Whether the report the runner sent says every step passed.
    pub fn passed(&self) -> bool {
        self.error.is_none()
            && self
                .report
                .first()
                .is_some_and(|line| line.starts_with("paradiso-bench report: PASS"))
    }
}

/// Listens until stopped (or, with `once`, for one session). Binds only
/// the interface's own address, never every address.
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
        "Listening on {}:{} for one peer at a time (plain TCP: for a trusted LAN only){}.",
        config.interface,
        config.port,
        if config.token.is_some() {
            "; a token is needed"
        } else {
            ""
        }
    ));
    let mut busy: Option<std::thread::JoinHandle<SessionEnd>> = None;
    let mut last = None;
    loop {
        if config.stop.load(Ordering::Relaxed) {
            break;
        }
        if busy.as_ref().is_some_and(|session| session.is_finished()) {
            let end = busy.take().unwrap().join().unwrap_or_else(|_| SessionEnd {
                peer: None,
                report: Vec::new(),
                error: Some("the session's thread failed".into()),
            });
            say_end(config, &end);
            last = Some(end);
            if config.once {
                break;
            }
        }
        match listener.accept() {
            Ok((stream, from)) => {
                if busy.is_some() {
                    refuse_busy(stream);
                    (config.say)(&format!("Refused {from}: a session is under way."));
                    continue;
                }
                (config.say)(&format!("Peer {from} connected."));
                let config = config.clone();
                busy = Some(
                    std::thread::Builder::new()
                        .name("bench-session".into())
                        .spawn(move || serve(stream, &config))?,
                );
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(session) = busy.take() {
        // Stopped: the session sees the flag within 100 ms.
        if let Ok(end) = session.join() {
            say_end(config, &end);
            last = Some(end);
        }
    }
    Ok(last)
}

fn say_end(config: &ListenConfig, end: &SessionEnd) {
    let who = end.peer.map_or("the peer".to_string(), |p| p.to_string());
    if !end.report.is_empty() {
        (config.say)(&format!("The report {who} sent:"));
        for line in &end.report {
            (config.say)(line);
        }
    }
    match &end.error {
        Some(error) => (config.say)(&format!("Session with {who} ended: {error}.")),
        None => (config.say)(&format!("Session with {who} ended.")),
    }
}

fn refuse_busy(stream: TcpStream) {
    if let Ok(mut channel) = Channel::new(stream) {
        let _ = channel.write_line(
            &Reply::Refused {
                reason: "another session is under way; try again when it ends".into(),
            }
            .to_line(),
        );
        channel.shutdown();
    }
}

/// Runs one session to its end.
fn serve(stream: TcpStream, config: &ListenConfig) -> SessionEnd {
    let peer = match stream.peer_addr() {
        Ok(std::net::SocketAddr::V4(address)) => Some(*address.ip()),
        _ => None,
    };
    let mut end = SessionEnd {
        peer,
        report: Vec::new(),
        error: None,
    };
    let mut channel = match Channel::new(stream) {
        Ok(channel) => channel,
        Err(error) => {
            end.error = Some(error.to_string());
            return end;
        }
    };
    let mut session = Session::new(config.clone(), peer.unwrap_or(Ipv4Addr::UNSPECIFIED));
    loop {
        let timeout = if session.greeted() {
            IDLE_TIMEOUT
        } else {
            HELLO_TIMEOUT
        };
        let line = match channel.read_line(timeout, &config.stop) {
            Ok(line) => line,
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
    channel.shutdown();
    session.shutdown();
    end.report = std::mem::take(&mut session.report);
    end
}

/// A send stream, opened or under way.
enum Sending {
    Ready(Box<PreparedSend>, u32),
    Running(SendJob),
}

/// One session's state: what has been asked, and the jobs running.
pub struct Session {
    config: ListenConfig,
    peer: Ipv4Addr,
    greeted: bool,
    clock: Option<Result<Clock, String>>,
    last_id: u32,
    recv: Option<(u32, RecvJob)>,
    send: Option<(u32, Sending)>,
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
            last_id: 0,
            recv: None,
            send: None,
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
            link: clock::link_word(paradiso::net::link_kind(self.config.interface)).into(),
            serve: self.config.allow_serve,
        }
    }

    /// The clock, if it has started and is locked.
    fn locked_clock(&self) -> Result<&Clock, &'static str> {
        match &self.clock {
            Some(Ok(clock)) if clock.locked() => Ok(clock),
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
            });
        }
        match request {
            Request::Hello { .. } => error("HELLO twice"),
            Request::Ptp => {
                let clock = self.clock.get_or_insert_with(|| {
                    Clock::start(
                        &self.config.starter,
                        self.config.interface,
                        self.config.allow_serve,
                    )
                    .map_err(|e| e.to_string())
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
                if let Err(why) = self.take_id(id) {
                    return error(why);
                }
                let ptp = match self.locked_clock() {
                    Ok(clock) => clock.service.clone(),
                    Err(why) => return error(why),
                };
                match stream::start_recv(
                    self.config.interface,
                    &ptp,
                    self.peer,
                    group,
                    channels,
                    seed,
                    seconds,
                    self.config.stop.clone(),
                ) {
                    Ok(job) => {
                        self.recv = Some((id, job));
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
                if let Err(why) = self.take_id(id) {
                    return error(why);
                }
                let ptp = match self.locked_clock() {
                    Ok(clock) => clock.service.clone(),
                    Err(why) => return error(why),
                };
                let (group, seed) = (stream::pick_group(), stream::random_u64());
                match stream::open_send(
                    self.config.interface,
                    &ptp,
                    &format!("paradiso-bench B {id}"),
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

    /// Stops every job: nothing is left sending.
    pub fn shutdown(&mut self) {
        if let Some((_, mut job)) = self.recv.take() {
            job.stop();
        }
        match self.send.take() {
            Some((_, Sending::Running(mut job))) => job.stop(),
            Some((_, Sending::Ready(prepared, _))) => drop(prepared),
            None => {}
        }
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
            say: Arc::new(|_| {}),
            #[cfg(feature = "test-hooks")]
            faults: Default::default(),
        }
    }

    const HELLO: &[u8] = b"HELLO version=1 os=linux crate=0.1.0 link=wired serve=0";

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
        let handled = session.handle(b"HELLO version=2 os=x crate=x link=wired serve=0");
        assert!(handled.close);
        match handled.reply {
            Reply::Refused { reason } => {
                assert!(
                    reason.contains("protocol version 2 and this one 1"),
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
                .handle(b"REPORT line=paradiso%2Dbench%20report%3A%20PASS")
                .close
        );
        assert!(!session.handle(b"REPORT_END").close);
        let handled = session.handle(b"BYE reason=done");
        assert!(handled.close);
        assert_eq!(handled.reply, Reply::Bye);
        assert_eq!(session.report, ["paradiso-bench report: PASS"]);
    }

    #[test]
    fn the_listener_binds_its_own_address_only() {
        let mut every = config(None);
        every.interface = Ipv4Addr::UNSPECIFIED;
        assert!(listen(&every).is_err());
        every.interface = Ipv4Addr::new(239, 69, 1, 1);
        assert!(listen(&every).is_err());
    }
}
