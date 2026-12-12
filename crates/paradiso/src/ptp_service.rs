//! Runs a [`Follower`] on real sockets, in two background threads.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use paradiso_proto::ptp::{self, ClockIdentity, PortIdentity};
use socket2::SockRef;

use crate::clock::ClockModel;
use crate::follower::{Follower, Status};
use crate::net::{self, local_now_ns};

/// A PTP follower listening on one interface. Stops when dropped.
pub struct PtpService {
    follower: Arc<Mutex<Follower>>,
    stop: Arc<AtomicBool>,
}

fn random_identity() -> PortIdentity {
    // Unique per run. A follower never becomes master, so its identity only
    // has to differ from every other clock on the network.
    let bits = RandomState::new().build_hasher().finish().to_be_bytes();
    let mut id = bits;
    id[3] = 0xff;
    id[4] = 0xfe;
    PortIdentity {
        clock: ClockIdentity(id),
        port: 1,
    }
}

impl PtpService {
    pub fn start(interface: Ipv4Addr, domain: u8) -> io::Result<Self> {
        let event = net::open_receiver(ptp::MULTICAST, ptp::EVENT_PORT, interface, false)?;
        let general = net::open_receiver(ptp::MULTICAST, ptp::GENERAL_PORT, interface, false)?;
        // Delay requests leave from the event socket, so they carry the
        // event port as their source.
        {
            let socket = SockRef::from(&event);
            net::configure_sending(&socket, interface, 1, net::DSCP_CLOCK)?;
            socket.set_multicast_loop_v4(false)?;
        }

        let follower = Arc::new(Mutex::new(Follower::new(domain, random_identity())));
        let stop = Arc::new(AtomicBool::new(false));

        spawn("ptp-event", event, follower.clone(), stop.clone(), true)?;
        spawn(
            "ptp-general",
            general,
            follower.clone(),
            stop.clone(),
            false,
        )?;
        Ok(PtpService { follower, stop })
    }

    /// The current map from local time to PTP time, once the clock is locked.
    pub fn clock(&self) -> Option<ClockModel> {
        let follower = self.follower.lock().unwrap();
        if follower.locked() {
            follower.clock()
        } else {
            None
        }
    }

    pub fn status(&self) -> Status {
        self.follower.lock().unwrap().status()
    }
}

impl Drop for PtpService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn spawn(
    name: &str,
    socket: UdpSocket,
    follower: Arc<Mutex<Follower>>,
    stop: Arc<AtomicBool>,
    sends_delay_requests: bool,
) -> io::Result<()> {
    let master = SocketAddrV4::new(ptp::MULTICAST, ptp::EVENT_PORT);
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            // Woken promptly, an arrival timestamp is taken close to the arrival.
            crate::realtime::promote_current_thread(125_000_000, 100_000);
            let mut buf = [0u8; 1500];
            while !stop.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buf) {
                    Ok((length, _)) => {
                        let arrival = local_now_ns();
                        follower
                            .lock()
                            .unwrap()
                            .handle_message(&buf[..length], arrival);
                    }
                    Err(error) if net::is_timeout(&error) => {}
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
                }
                if !sends_delay_requests {
                    continue;
                }
                let request = follower.lock().unwrap().poll_delay_req(local_now_ns());
                if let Some((bytes, sequence)) = request {
                    let before = local_now_ns();
                    if socket.send_to(&bytes, master).is_ok() {
                        // The packet left somewhere inside the call.
                        let sent = (before + local_now_ns()) / 2;
                        follower.lock().unwrap().delay_req_sent(sequence, sent);
                    }
                }
            }
        })?;
    Ok(())
}
