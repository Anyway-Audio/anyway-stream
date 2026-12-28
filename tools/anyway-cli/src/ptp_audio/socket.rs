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
//!
//! One who asks and does not take his answers gets no more than his share of
//! the room ([`super::askers`]). His next question is kept until he does, and
//! nobody else waits for it.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyway_stream::proto::ptp::management::{self, action, id, Management, Tlv};
use anyway_stream::proto::ptp::{ClockIdentity, Header, PortIdentity, MANAGEMENT};
use anyway_stream::ptp_service::{run_identity, PtpService, Standby};

use super::askers::{self, Ledger, Lent, Name};

/// Longer than any question.
const LONGEST: usize = 1500;

/// Questions kept for later: this many of one asker, of one user, and of all.
const KEPT_OF_ASKER: usize = 16;
const KEPT_OF_USER: usize = 64;
const KEPT: usize = 1024;
/// How often those are tried again, and how often the system is asked at most
/// who has taken what.
const AGAIN: Duration = Duration::from_millis(50);
const LOOK: Duration = Duration::from_millis(250);
/// A question that waits longer than this through no fault of the asker's:
/// the socket is of no use any more.
const TOO_LONG: Duration = Duration::from_secs(3);
/// How often it is said of one user that he does not take his answers.
const SAID: Duration = Duration::from_secs(600);

/// A clock that programs here can ask.
pub(super) trait Asked: Send + Sync {
    fn identity(&self) -> ClockIdentity;
    fn answer(&self, question: &[u8]) -> Option<Vec<u8>>;
}

impl Asked for PtpService {
    fn identity(&self) -> ClockIdentity {
        self.status().identity
    }

    fn answer(&self, question: &[u8]) -> Option<Vec<u8>> {
        self.answer_management_here(question)
    }
}

/// Who answers.
struct Behind {
    clock: Option<Arc<dyn Asked>>,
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
    /// Whether a question waits that should have been answered long ago.
    stuck: Arc<AtomicBool>,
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
        let room = room_for_answers(&socket);
        with_credentials(&socket)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
        let behind = Arc::new(Mutex::new(Behind {
            clock: None,
            standby: Standby::new(run_identity()),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let stuck = Arc::new(AtomicBool::new(false));
        let thread = {
            let desk = Desk::new(socket.try_clone()?, behind.clone(), room);
            let (stop, stuck) = (stop.clone(), stuck.clone());
            std::thread::Builder::new()
                .name("whom-we-follow".into())
                .spawn(move || desk.work(&stop, &stuck))?
        };
        let asks = UnixDatagram::unbound()?;
        with_a_name(&asks)?;
        asks.set_read_timeout(Some(Duration::from_secs(2)))?;
        // While others ask without end, it would wait for a place.
        asks.set_write_timeout(Some(Duration::from_secs(2)))?;
        Ok(Socket {
            behind,
            socket,
            path: path.to_path_buf(),
            stop,
            thread: Some(thread),
            asks,
            stuck,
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
    pub(super) fn set_clock(&self, clock: Option<Arc<dyn Asked>>) {
        let mut behind = lock(&self.behind);
        if let Some(clock) = &clock {
            behind.standby = Standby::new(clock.identity());
        }
        behind.clock = clock;
    }

    /// The identity this program goes by.
    pub(super) fn identity(&self) -> ClockIdentity {
        lock(&self.behind).standby.identity()
    }

    /// Asks a question as another program would: whether it is answered, and
    /// no other program's waits.
    pub(super) fn answers(&self) -> bool {
        if self.stuck.load(Ordering::Relaxed) {
            return false;
        }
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
    }
}

/// Where a question came from: the name, as the system gave it.
#[derive(Clone)]
struct From {
    address: libc::sockaddr_un,
    length: libc::socklen_t,
    user: u32,
    process: libc::pid_t,
}

impl From {
    /// The name's own octets; none: it cannot be answered.
    fn name(&self) -> Option<Name> {
        let family = std::mem::size_of::<libc::sa_family_t>();
        let length = (self.length as usize).checked_sub(family)?;
        let name = self.address.sun_path.iter().take(length);
        let name: Name = name.map(|octet| *octet as u8).collect();
        (!name.is_empty()).then_some(name)
    }
}

/// A question that is kept.
struct Kept {
    from: From,
    name: Name,
    question: Vec<u8>,
    since: Instant,
    /// Whether it waits for its asker's own sake.
    his_fault: bool,
}

/// What came of an answer.
enum Sent {
    Yes,
    /// Nobody is there any more, or it was no question.
    Never,
    /// The asker has more unread than he may, or his queue is full.
    NotTaken,
    /// The room is used up.
    NoRoom,
}

/// Who answers at the socket, and what is still to do.
struct Desk {
    socket: UnixDatagram,
    behind: Arc<Mutex<Behind>>,
    room: usize,
    ledger: Ledger,
    lent: Lent,
    kept: VecDeque<Kept>,
    looked: Option<Instant>,
    said: HashMap<u32, Instant>,
}

impl Desk {
    fn new(socket: UnixDatagram, behind: Arc<Mutex<Behind>>, room: usize) -> Desk {
        Desk {
            socket,
            behind,
            room,
            ledger: Ledger::new(room),
            lent: Lent::here(),
            kept: VecDeque::new(),
            looked: None,
            said: HashMap::new(),
        }
    }

    fn work(mut self, stop: &AtomicBool, stuck: &AtomicBool) {
        let mut again = Instant::now() + AGAIN;
        while !stop.load(Ordering::Relaxed) {
            let wait = match self.kept.is_empty() {
                true => Duration::from_millis(500),
                false => AGAIN,
            };
            if wait_for_one(&self.socket, wait) {
                self.take_one();
            }
            if !self.kept.is_empty() && Instant::now() >= again {
                self.try_kept();
                again = Instant::now() + AGAIN;
            }
            let long = |kept: &Kept| !kept.his_fault && kept.since.elapsed() > TOO_LONG;
            stuck.store(self.kept.iter().any(long), Ordering::Relaxed);
        }
        // No more questions are taken in now: the last ones, more than the
        // system lets wait.
        for _ in 0..10_000 {
            if !self.take_one() {
                break;
            }
        }
        self.try_kept();
    }

    /// Takes one question and answers it, or keeps it; false when there was
    /// none.
    fn take_one(&mut self) -> bool {
        let mut buf = [0; LONGEST];
        let Ok((length, from)) = receive(&self.socket, &mut buf) else {
            return false;
        };
        let Some(name) = from.name() else {
            // Nor is there anything more once the socket was shut.
            return length > 0;
        };
        let his_fault = match self.answer(&from, &name, &buf[..length]) {
            Sent::Yes | Sent::Never => return true,
            Sent::NotTaken => true,
            Sent::NoRoom => false,
        };
        let user = self.lent.whose(from.user);
        if his_fault {
            self.say(&from, user);
        }
        let of_user = |kept: &&Kept| self.lent.whose(kept.from.user) == user;
        let of_him = self.kept.iter().filter(|kept| kept.name == name);
        if of_him.count() >= KEPT_OF_ASKER
            || self.kept.iter().filter(of_user).count() >= KEPT_OF_USER
            || self.kept.len() >= KEPT
        {
            return true;
        }
        self.kept.push_back(Kept {
            from,
            name,
            question: buf[..length].to_vec(),
            since: Instant::now(),
            his_fault,
        });
        true
    }

    fn try_kept(&mut self) {
        for _ in 0..self.kept.len() {
            let Some(mut kept) = self.kept.pop_front() else {
                return;
            };
            match self.answer(&kept.from, &kept.name, &kept.question) {
                Sent::Yes | Sent::Never => continue,
                Sent::NotTaken => kept.his_fault = true,
                Sent::NoRoom => kept.his_fault = false,
            }
            self.kept.push_back(kept);
        }
    }

    fn answer(&mut self, from: &From, name: &Name, question: &[u8]) -> Sent {
        let user = self.lent.whose(from.user);
        let waiting = unread(&self.socket);
        if waiting == 0 {
            self.ledger.all_taken();
        }
        if !self.ledger.has_room(user, name) {
            self.look();
            if !self.ledger.has_room(user, name) {
                return Sent::NotTaken;
            }
        }
        let reply = {
            let behind = lock(&self.behind);
            match &behind.clock {
                Some(clock) => clock.answer(question),
                None => behind.standby.answer(question),
            }
        };
        let Some(reply) = reply else {
            return Sent::Never;
        };
        // From this very socket: a connected one takes nothing from another.
        match send(&self.socket, from, &reply) {
            Ok(()) => {
                let takes = askers::cost(reply.len());
                self.ledger.sent(user, name.clone(), takes);
                Sent::Yes
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // His own queue may be a short one.
                let full = waiting + 2 * askers::cost(reply.len()) >= self.room;
                if full {
                    Sent::NoRoom
                } else {
                    Sent::NotTaken
                }
            }
            Err(_) => Sent::Never,
        }
    }

    /// Asks the system who has taken his answers, if that was not just asked.
    fn look(&mut self) {
        if self.looked.is_some_and(|at| at.elapsed() < LOOK) {
            return;
        }
        if let Ok(queues) = askers::queues() {
            self.ledger.look(&queues);
        }
        self.looked = Some(Instant::now());
    }

    fn say(&mut self, from: &From, user: u32) {
        if self.said.get(&user).is_some_and(|at| at.elapsed() < SAID) || self.said.len() > 1000 {
            return;
        }
        self.said.insert(user, Instant::now());
        tell!(
            "Programs of user {} (process {}) ask whom the clock follows and do not take the \
             answers. They get no more until they do. Others are answered.",
            from.user,
            from.process
        );
    }
}

/// How much of the room is taken by answers that lie unread.
fn unread(socket: &UnixDatagram) -> usize {
    let mut octets: libc::c_int = 0;
    // SAFETY: the request writes one int.
    let asked = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &mut octets) };
    if asked == 0 {
        usize::try_from(octets).unwrap_or(0)
    } else {
        usize::MAX / 4
    }
}

/// Lets the system say with each question whose it is.
fn with_credentials(socket: &UnixDatagram) -> io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: the option takes one int, whose size is given.
    let set = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&raw const on).cast(),
            std::mem::size_of_val(&on) as libc::socklen_t,
        )
    };
    match set {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Takes one datagram, with who sent it.
fn receive(socket: &UnixDatagram, buf: &mut [u8]) -> io::Result<(usize, From)> {
    // Room for the sender's numbers, in units that are aligned as they must be.
    let mut control = [0_u64; 8];
    // SAFETY: all-zero is valid for each of these; the pointers are to what
    // lives until the call returns, with its lengths; and what the kernel
    // wrote is read only as far as it says.
    unsafe {
        let mut address: libc::sockaddr_un = std::mem::zeroed();
        let mut part = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_name = (&raw mut address).cast();
        message.msg_namelen = std::mem::size_of_val(&address) as libc::socklen_t;
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = std::mem::size_of_val(&control) as _;
        // Files that come with it are not kept open.
        let n = libc::recvmsg(
            socket.as_raw_fd(),
            &mut message,
            libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT,
        );
        let n = usize::try_from(n).map_err(|_| io::Error::last_os_error())?;
        // Nobody's, when the system does not say.
        let (mut user, mut process) = (u32::MAX, 0);
        let mut at = libc::CMSG_FIRSTHDR(&message);
        while !at.is_null() {
            let head = &*at;
            if head.cmsg_level == libc::SOL_SOCKET && head.cmsg_type == libc::SCM_CREDENTIALS {
                let who: libc::ucred = std::ptr::read_unaligned(libc::CMSG_DATA(at).cast());
                (user, process) = (who.uid, who.pid);
            } else if head.cmsg_level == libc::SOL_SOCKET && head.cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(at);
                let octets = head.cmsg_len as usize - (data as usize - at as usize);
                for n in 0..octets / std::mem::size_of::<libc::c_int>() {
                    libc::close(std::ptr::read_unaligned(data.cast::<libc::c_int>().add(n)));
                }
            }
            at = libc::CMSG_NXTHDR(&message, at);
        }
        let from = From {
            address,
            length: message.msg_namelen,
            user,
            process,
        };
        Ok((n, from))
    }
}

fn send(socket: &UnixDatagram, to: &From, reply: &[u8]) -> io::Result<()> {
    // SAFETY: the reply and the address with their lengths; the address is the
    // system's own.
    let n = unsafe {
        libc::sendto(
            socket.as_raw_fd(),
            reply.as_ptr().cast(),
            reply.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            (&raw const to.address).cast(),
            to.length,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Room for the answers that some programs do not take: they are kept, with
/// some hundred bytes around each, until taken. Without the right to more, what the
/// system gives. How much it is.
fn room_for_answers(socket: &UnixDatagram) -> usize {
    let bytes: libc::c_int = 32 << 20;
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
    let mut given: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&given) as libc::socklen_t;
    // SAFETY: the option writes one int, whose size is given.
    unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw mut given).cast(),
            &mut size,
        );
    }
    usize::try_from(given).unwrap_or(0)
}

/// Waits so long at most for a question.
fn wait_for_one(socket: &UnixDatagram, limit: Duration) -> bool {
    let mut input = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd, as said, of a socket that is open.
    unsafe { libc::poll(&mut input, 1, limit.as_millis() as libc::c_int) > 0 }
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
pub(super) fn question() -> Vec<u8> {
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
pub(super) mod tests {
    use super::*;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("anyway-{name}-{}", std::process::id()))
    }

    /// PipeWire's way: connected, named by the system, and waiting.
    pub(in crate::ptp_audio) fn asker(path: &Path) -> UnixDatagram {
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

    /// The reviewer's: sockets that ask without end and never read. Others are
    /// answered at once, of the same user too. (Three fill the small room that
    /// a test may have, as 400 did the service's.)
    #[test]
    fn those_who_do_not_take_their_answers_hold_nobody_up() {
        let path = path("socket-full");
        let socket = Socket::open(&path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let hog = {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let lazy: Vec<UnixDatagram> = (0..3).map(|_| asker(&path)).collect();
                for one in &lazy {
                    one.set_nonblocking(true).unwrap();
                }
                while !stop.load(Ordering::Relaxed) {
                    for one in &lazy {
                        while one.send(&question()).is_ok() {}
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                lazy
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        let mut buf = [0; LONGEST];
        for n in 0..50 {
            let asker = asker(&path);
            asker.send(&question()).unwrap();
            assert!(asker.recv(&mut buf).is_ok(), "{n}");
        }
        assert!(socket.answers());
        stop.store(true, Ordering::Relaxed);
        let lazy = hog.join().unwrap();
        // One who takes his answers after all gets those to the questions that
        // were kept for him, and new ones.
        let one = &lazy[0];
        one.set_nonblocking(false).unwrap();
        for n in 0..askers::EACH as usize + KEPT_OF_ASKER {
            assert!(one.recv(&mut buf).is_ok(), "{n}");
        }
        one.send(&question()).unwrap();
        assert!(one.recv(&mut buf).is_ok());
    }

    /// Should the room be used up all the same, a question is kept, and the
    /// service knows that it does not answer.
    #[test]
    fn a_question_that_waits_too_long_is_noticed_and_answered_later() {
        let path = path("socket-stuck");
        let socket = Socket::open(&path).unwrap();
        let lazy: Vec<UnixDatagram> = (0..200).map(|_| asker(&path)).collect();
        for one in &lazy {
            let to = one.local_addr().unwrap();
            while socket.socket.send_to_addr(&[0; 100], &to).is_ok() {}
        }
        let asker = asker(&path);
        asker.send(&question()).unwrap();
        let start = Instant::now();
        while !socket.stuck.load(Ordering::Relaxed) {
            assert!(start.elapsed() < TOO_LONG * 5);
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!socket.answers());
        drop(lazy);
        assert!(asker.recv(&mut [0; LONGEST]).is_ok());
        while !socket.answers() {
            assert!(start.elapsed() < TOO_LONG * 10);
        }
    }
}
