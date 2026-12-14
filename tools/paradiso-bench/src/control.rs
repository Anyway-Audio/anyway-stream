// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The control channel: one TCP connection, lines of at most
//! [`crate::wire::MAX_LINE`] bytes, every read bounded in time.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::wire::MAX_LINE;

/// The control channel's port when none is given.
pub const DEFAULT_CONTROL_PORT: u16 = 47067;
/// The port every stream is sent to: AES67's.
pub const MEDIA_PORT: u16 = 5004;
/// How long the runner waits to connect.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the listener waits for a new peer's HELLO.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the listener waits for the next request. The runner asks at
/// least once a second while a step runs.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the runner waits for each reply. Every request is answered
/// at once: nothing the listener does for one takes longer.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a write may block.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a waiting read looks at the stop flag.
const POLL: Duration = Duration::from_millis(100);

/// Why no line came.
#[derive(Debug)]
pub enum ReadError {
    /// Nothing whole within the time allowed.
    Timeout,
    /// The peer closed the connection.
    Closed,
    /// The line went past [`MAX_LINE`] bytes.
    TooLong,
    /// This side was asked to stop.
    Stopped,
    Io(io::Error),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Timeout => f.write_str("the peer said nothing in time"),
            ReadError::Closed => f.write_str("the peer closed the connection"),
            ReadError::TooLong => write!(f, "the peer sent a line longer than {MAX_LINE} bytes"),
            ReadError::Stopped => f.write_str("interrupted"),
            ReadError::Io(error) => write!(f, "the connection failed: {error}"),
        }
    }
}

/// One end of the control channel.
pub struct Channel {
    stream: TcpStream,
    pending: Vec<u8>,
}

impl Channel {
    pub fn new(stream: TcpStream) -> io::Result<Channel> {
        stream.set_read_timeout(Some(POLL))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        stream.set_nodelay(true)?;
        Ok(Channel {
            stream,
            pending: Vec::with_capacity(MAX_LINE),
        })
    }

    /// Connects from `interface` (so the connection leaves on it) to `peer`.
    pub fn connect(interface: Ipv4Addr, peer: SocketAddrV4) -> io::Result<Channel> {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        socket.bind(&SockAddr::from(SocketAddrV4::new(interface, 0)))?;
        socket.connect_timeout(&SockAddr::from(peer), CONNECT_TIMEOUT)?;
        Channel::new(socket.into())
    }

    pub fn peer(&self) -> Option<SocketAddr> {
        self.stream.peer_addr().ok()
    }

    /// The next line, without its newline, within `timeout`.
    pub fn read_line(
        &mut self,
        timeout: Duration,
        stop: &AtomicBool,
    ) -> Result<Vec<u8>, ReadError> {
        let began = Instant::now();
        let mut chunk = [0u8; 1024];
        loop {
            if let Some(at) = self.pending.iter().position(|b| *b == b'\n') {
                if at + 1 > MAX_LINE {
                    return Err(ReadError::TooLong);
                }
                let line = self.pending[..at].to_vec();
                self.pending.drain(..=at);
                return Ok(line);
            }
            if self.pending.len() >= MAX_LINE {
                return Err(ReadError::TooLong);
            }
            if stop.load(Ordering::Relaxed) {
                return Err(ReadError::Stopped);
            }
            if began.elapsed() >= timeout {
                return Err(ReadError::Timeout);
            }
            // Never more than one line's worth held.
            let room = (MAX_LINE + 1 - self.pending.len()).min(chunk.len());
            match self.stream.read(&mut chunk[..room]) {
                Ok(0) => return Err(ReadError::Closed),
                Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(ReadError::Io(error)),
            }
        }
    }

    pub fn write_line(&mut self, line: &str) -> io::Result<()> {
        debug_assert!(!line.contains('\n'));
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        self.stream.write_all(&bytes)?;
        self.stream.flush()
    }

    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair() -> (Channel, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        (Channel::new(server).unwrap(), client)
    }

    #[test]
    fn lines_come_whole_however_they_are_split() {
        let (mut channel, mut client) = pair();
        let stop = AtomicBool::new(false);
        client.write_all(b"PT").unwrap();
        client.flush().unwrap();
        std::thread::sleep(Duration::from_millis(150));
        client.write_all(b"P\nSTATUS id=1\nOK").unwrap();
        let second = Duration::from_secs(1);
        assert_eq!(channel.read_line(second, &stop).unwrap(), b"PTP");
        assert_eq!(channel.read_line(second, &stop).unwrap(), b"STATUS id=1");
        // A part line waits, and times out.
        assert!(matches!(
            channel.read_line(Duration::from_millis(250), &stop),
            Err(ReadError::Timeout)
        ));
        drop(client);
        assert!(matches!(
            channel.read_line(second, &stop),
            Err(ReadError::Closed)
        ));
    }

    #[test]
    fn an_endless_line_is_cut_off_at_the_cap() {
        let (mut channel, mut client) = pair();
        let stop = AtomicBool::new(false);
        let writer = std::thread::spawn(move || {
            let junk = vec![b'A'; 64 * 1024];
            let _ = client.write_all(&junk);
            client
        });
        assert!(matches!(
            channel.read_line(Duration::from_secs(2), &stop),
            Err(ReadError::TooLong)
        ));
        drop(writer.join());
        // A line of exactly the cap, newline included, is taken.
        let (mut channel, mut client) = pair();
        let mut line = vec![b'B'; MAX_LINE - 1];
        line.push(b'\n');
        client.write_all(&line).unwrap();
        assert_eq!(
            channel
                .read_line(Duration::from_secs(2), &stop)
                .unwrap()
                .len(),
            MAX_LINE - 1
        );
    }

    #[test]
    fn a_stop_ends_a_wait_promptly() {
        let (mut channel, _client) = pair();
        let stop = AtomicBool::new(true);
        let began = Instant::now();
        assert!(matches!(
            channel.read_line(Duration::from_secs(10), &stop),
            Err(ReadError::Stopped)
        ));
        assert!(began.elapsed() < Duration::from_secs(1));
    }
}
