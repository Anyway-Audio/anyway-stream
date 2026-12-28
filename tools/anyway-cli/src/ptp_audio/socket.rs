// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The local socket on which PipeWire asks whom the card's clock follows
//! (its setting `ptp.management-socket`): a PTP management question in a
//! UNIX datagram, answered by [`PtpService::answer_management_here`].
//!
//! Whoever asks may wait for the answer for ever, as PipeWire 1.6 does. So
//! the socket answers from the service's start to its end, also while no
//! clock runs; and before it closes it takes no more questions and answers
//! those that wait. Only a kill can leave one without an answer.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use anyway_stream::proto::ptp::management::{self, action, id, Management, Tlv};
use anyway_stream::proto::ptp::{ClockIdentity, Header, PortIdentity, MANAGEMENT};
use anyway_stream::ptp_service::{run_identity, PtpService, Standby};

/// Longer than any question.
const LONGEST: usize = 1500;

/// Who answers.
struct Behind {
    clock: Option<Arc<PtpService>>,
    /// While no clock runs: under the last one's identity, or one made up for
    /// this run.
    standby: Standby,
}

/// The socket, with the thread that answers on it.
pub(super) struct Socket {
    behind: Arc<Mutex<Behind>>,
    socket: UnixDatagram,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    asks: UnixDatagram,
    closed: bool,
}

fn lock(behind: &Mutex<Behind>) -> MutexGuard<'_, Behind> {
    behind.lock().unwrap_or_else(|p| p.into_inner())
}

impl Socket {
    /// Opens it at `path`, for every program on this computer to ask.
    pub(super) fn open(path: &Path) -> io::Result<Socket> {
        // One that a killed run left.
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let socket = UnixDatagram::bind(path)?;
        // Neither a question nor an answer is waited for in the call itself:
        // one who does not take his answer holds nobody up.
        socket.set_nonblocking(true)?;
        room_for_answers(&socket);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
        let behind = Arc::new(Mutex::new(Behind {
            clock: None,
            standby: Standby::new(run_identity()),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (behind, socket, stop) = (behind.clone(), socket.try_clone()?, stop.clone());
            std::thread::Builder::new()
                .name("whom-we-follow".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if wait_for_one(&socket) {
                            answer_one(&socket, &behind);
                        }
                    }
                })?
        };
        let asks = UnixDatagram::unbound()?;
        with_a_name(&asks)?;
        asks.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok(Socket {
            behind,
            socket,
            path: path.to_path_buf(),
            stop,
            thread: Some(thread),
            asks,
            closed: false,
        })
    }

    /// Closes it and opens it anew. An answer that is not taken stays on this
    /// socket's account, whoever it is for: a program here that asks and asks
    /// and never listens can use that up, and closing clears it.
    pub(super) fn again(&mut self) -> io::Result<()> {
        self.close();
        let fresh = Socket::open(&self.path)?;
        std::mem::swap(&mut *lock(&fresh.behind), &mut *lock(&self.behind));
        *self = fresh;
        Ok(())
    }

    /// The clock that runs from now on, or none.
    pub(super) fn set_clock(&self, clock: Option<Arc<PtpService>>) {
        let mut behind = lock(&self.behind);
        if let Some(clock) = &clock {
            behind.standby = Standby::new(clock.status().identity);
        }
        behind.clock = clock;
    }

    /// The identity this program goes by.
    pub(super) fn identity(&self) -> ClockIdentity {
        lock(&self.behind).standby.identity()
    }

    /// Asks a question as another program would: whether it is answered.
    pub(super) fn answers(&self) -> bool {
        let mut buf = [0; LONGEST];
        // An answer that came too late for the last question.
        let _ = self.asks.set_nonblocking(true);
        while self.asks.recv(&mut buf).is_ok() {}
        let _ = self.asks.set_nonblocking(false);
        self.asks.send_to(&question(), &self.path).is_ok()
            && self.asks.recv(&mut buf).is_ok_and(|n| n > 0)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.close();
    }
}

impl Socket {
    fn close(&mut self) {
        if std::mem::replace(&mut self.closed, true) {
            return;
        }
        let _ = std::fs::remove_file(&self.path);
        self.stop.store(true, Ordering::Relaxed);
        // From here on whoever is still connected gets an error for a
        // question, and not silence.
        let _ = self.socket.shutdown(std::net::Shutdown::Read);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // More than the system lets wait.
        for _ in 0..10_000 {
            if !answer_one(&self.socket, &self.behind) {
                break;
            }
        }
    }
}

/// Room for the answers that some programs do not take: they are kept, with
/// some hundred bytes around each, until taken. Without the right to more, what the
/// system gives.
fn room_for_answers(socket: &UnixDatagram) {
    let bytes: libc::c_int = 16 << 20;
    for option in [libc::SO_SNDBUF, libc::SO_SNDBUFFORCE] {
        // SAFETY: the option takes one int, whose size is given.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const bytes).cast(),
                std::mem::size_of_val(&bytes) as libc::socklen_t,
            );
        }
    }
}

/// Waits half a second at most for a question.
fn wait_for_one(socket: &UnixDatagram) -> bool {
    let mut input = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd, as said, of a socket that is open.
    unsafe { libc::poll(&mut input, 1, 500) > 0 }
}

/// Takes one question and answers it; false when there was none.
fn answer_one(socket: &UnixDatagram, behind: &Mutex<Behind>) -> bool {
    let mut buf = [0; LONGEST];
    let Ok((length, from)) = socket.recv_from(&mut buf) else {
        return false;
    };
    let asked = &buf[..length];
    let reply = {
        let behind = lock(behind);
        match &behind.clock {
            Some(clock) => clock.answer_management_here(asked),
            None => behind.standby.answer(asked),
        }
    };
    // From this very socket: a connected one takes nothing from another. One
    // without a name cannot be answered.
    if let Some(reply) = reply.filter(|_| !from.is_unnamed()) {
        let _ = socket.send_to_addr(&reply, &from);
    }
    true
}

/// Gives a socket a name of the system's choosing, so that it can be
/// answered, as `SO_PASSCRED` does for PipeWire.
fn with_a_name(socket: &UnixDatagram) -> io::Result<()> {
    let family = libc::AF_UNIX as libc::sa_family_t;
    // SAFETY: a family alone, two octets, is what asks Linux for a name
    // (unix(7), autobind).
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&raw const family).cast(),
            std::mem::size_of_val(&family) as libc::socklen_t,
        )
    };
    match bound {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// "Who is your parent?", as PipeWire asks it: in domain 0, whatever is
/// followed.
fn question() -> Vec<u8> {
    management::write(&Management {
        header: Header {
            message_type: MANAGEMENT,
            domain: 0,
            flags: 0,
            correction: 0,
            source: PortIdentity {
                clock: ClockIdentity([0; 8]),
                port: std::process::id() as u16,
            },
            sequence_id: 0,
            log_interval: management::LOG_INTERVAL_NONE,
        },
        target: PortIdentity::ALL,
        starting_boundary_hops: 1,
        boundary_hops: 1,
        action: action::GET,
        tlv: Tlv::Management {
            id: id::PARENT_DATA_SET,
            data: &[],
        },
    })
    .expect("a question can be written")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("anyway-{name}-{}", std::process::id()))
    }

    /// PipeWire's way: connected, named by the system, and waiting.
    fn asker(path: &Path) -> UnixDatagram {
        let asker = UnixDatagram::unbound().unwrap();
        with_a_name(&asker).unwrap();
        asker.connect(path).unwrap();
        asker
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        asker
    }

    #[test]
    fn every_question_is_answered_without_a_clock_and_names_nobody_else() {
        let path = path("socket");
        let socket = Socket::open(&path).unwrap();
        assert!(socket.answers());
        let asker = asker(&path);
        let mut buf = [0; LONGEST];
        for _ in 0..100 {
            asker.send(&question()).unwrap();
            let n = asker.recv(&mut buf).unwrap();
            let reply = management::parse(&buf[..n]).unwrap();
            let Tlv::Management { data, .. } = reply.tlv else {
                panic!("{reply:?}");
            };
            let parent = management::ParentDs::parse(data).unwrap();
            assert_eq!(parent.grandmaster, socket.identity());
            assert_eq!(reply.header.source.clock, socket.identity());
        }
        // Nonsense is passed over, and holds nothing up.
        asker.send(b"hello").unwrap();
        asker.send(&[]).unwrap();
        assert!(socket.answers());
    }

    /// Whoever asked before the end has his answer, and whoever asks after it
    /// an error: nobody waits for ever.
    #[test]
    fn at_the_end_nobody_is_left_waiting() {
        let path = path("socket-end");
        for _ in 0..20 {
            let socket = Socket::open(&path).unwrap();
            let asker = asker(&path);
            let waits = std::thread::spawn(move || {
                let (mut asked, mut buf) = (0, [0; LONGEST]);
                loop {
                    if asker.send(&question()).is_err() {
                        return asked;
                    }
                    asker.recv(&mut buf).expect("an answer to what was taken");
                    asked += 1;
                }
            });
            std::thread::sleep(Duration::from_millis(5));
            drop(socket);
            waits.join().unwrap();
            assert!(!path.exists());
        }
    }

    #[test]
    fn one_who_does_not_take_his_answers_holds_nobody_up() {
        let path = path("socket-full");
        let mut socket = Socket::open(&path).unwrap();
        let identity = socket.identity();
        let lazy: Vec<UnixDatagram> = (0..4).map(|_| asker(&path)).collect();
        for one in &lazy {
            for _ in 0..500 {
                one.send(&question()).unwrap();
            }
        }
        if !socket.answers() {
            // More than an unprivileged test's room: it is cleared.
            socket.again().unwrap();
            assert!(socket.answers());
        }
        assert_eq!(socket.identity(), identity);
    }
}
