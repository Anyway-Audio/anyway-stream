//! Runs an [`OrdinaryClock`] on real sockets, in three background threads:
//! one per PTP port to receive, and one to send what is due.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paradiso_proto::ptp::{self, ClockIdentity, PortIdentity};
use socket2::SockRef;

use crate::clock::ClockModel;
use crate::net::{self, local_now_ns};
use crate::ordinary_clock::{ClockConfig, ClockStatus, OrdinaryClock, Port, Transmit};

/// How often the sending thread looks for work.
const POLL_INTERVAL: Duration = Duration::from_millis(2);

/// How this machine takes part in PTP.
#[derive(Debug, Clone, Copy)]
pub struct PtpOptions {
    pub domain: u8,
    /// Become grandmaster when no better clock is present.
    pub grandmaster: bool,
    /// Lower wins the election. Devices default to 128.
    pub priority1: u8,
}

impl PtpOptions {
    /// Follow only, never serve time.
    pub fn follow(domain: u8) -> Self {
        PtpOptions {
            domain,
            grandmaster: false,
            priority1: 255,
        }
    }
}

/// A PTP clock on one interface. Stops when dropped.
pub struct PtpService {
    clock: Arc<Mutex<OrdinaryClock>>,
    stop: Arc<AtomicBool>,
    kernel_timestamps: bool,
}

fn random_identity() -> PortIdentity {
    // Unique per run, which is all the protocol needs.
    let mut id = RandomState::new().build_hasher().finish().to_be_bytes();
    id[3] = 0xff;
    id[4] = 0xfe;
    PortIdentity {
        clock: ClockIdentity(id),
        port: 1,
    }
}

struct Sockets {
    event: UdpSocket,
    general: UdpSocket,
}

impl Sockets {
    /// Sends messages, reporting departure times, until nothing more follows.
    fn send(&self, clock: &Mutex<OrdinaryClock>, mut queue: Vec<Transmit>) {
        while !queue.is_empty() {
            let transmit = queue.remove(0);
            let (socket, port) = match transmit.port {
                Port::Event => (&self.event, ptp::EVENT_PORT),
                Port::General => (&self.general, ptp::GENERAL_PORT),
            };
            let before = local_now_ns();
            let sent = socket.send_to(&transmit.bytes, SocketAddrV4::new(ptp::MULTICAST, port));
            if let (Ok(_), Some(report)) = (sent, transmit.report) {
                // The packet left somewhere inside the call.
                let departure = (before + local_now_ns()) / 2;
                queue.extend(clock.lock().unwrap().sent(report, departure));
            }
        }
    }
}

impl PtpService {
    pub fn start(interface: Ipv4Addr, options: PtpOptions) -> io::Result<Self> {
        let event = net::open_receiver(ptp::MULTICAST, ptp::EVENT_PORT, interface, false)?;
        let general = net::open_receiver(ptp::MULTICAST, ptp::GENERAL_PORT, interface, false)?;
        // Messages leave from the sockets bound to the PTP ports, so they
        // carry those ports as their source. Loopback stays on so that
        // other programs on this machine hear them.
        for socket in [&event, &general] {
            net::configure_sending(&SockRef::from(socket), interface, 1, net::DSCP_CLOCK)?;
        }
        // Only event messages are timed, but stamping both costs nothing.
        let kernel_timestamps = net::enable_rx_timestamps(&event);
        net::enable_rx_timestamps(&general);

        let config = ClockConfig {
            domain: options.domain,
            identity: random_identity(),
            master_capable: options.grandmaster,
            priority1: options.priority1,
            priority2: 128,
        };
        // If this becomes grandmaster with nothing to carry on from, it
        // serves the system clock's idea of the time.
        let own_time = ClockModel::fixed(local_now_ns(), net::system_tai_ns());
        let clock = Arc::new(Mutex::new(OrdinaryClock::new(config, own_time)));
        let stop = Arc::new(AtomicBool::new(false));
        let sockets = Arc::new(Sockets {
            event: event.try_clone()?,
            general: general.try_clone()?,
        });

        spawn_receiver("ptp-event", event, &clock, &sockets, &stop)?;
        spawn_receiver("ptp-general", general, &clock, &sockets, &stop)?;
        {
            let (clock, sockets, stop) = (clock.clone(), sockets.clone(), stop.clone());
            std::thread::Builder::new()
                .name("ptp-timer".into())
                .spawn(move || {
                    // On time, so a Sync's departure is stamped close to when it left.
                    crate::realtime::promote_current_thread(125_000_000, 100_000);
                    while !stop.load(Ordering::Relaxed) {
                        let due = clock.lock().unwrap().poll(local_now_ns());
                        sockets.send(&clock, due);
                        std::thread::sleep(POLL_INTERVAL);
                    }
                })?;
        }
        Ok(PtpService {
            clock,
            stop,
            kernel_timestamps,
        })
    }

    /// The current map from local time to PTP time: once locked to a
    /// master, or immediately when this machine is the grandmaster.
    pub fn clock(&self) -> Option<ClockModel> {
        self.clock.lock().unwrap().clock()
    }

    /// Whether arrivals are stamped by the kernel rather than read by this
    /// program after it wakes.
    pub fn kernel_timestamps(&self) -> bool {
        self.kernel_timestamps
    }

    pub fn status(&self) -> ClockStatus {
        self.clock.lock().unwrap().status()
    }
}

impl Drop for PtpService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn spawn_receiver(
    name: &str,
    socket: UdpSocket,
    clock: &Arc<Mutex<OrdinaryClock>>,
    sockets: &Arc<Sockets>,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    let (clock, sockets, stop) = (clock.clone(), sockets.clone(), stop.clone());
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            // Woken promptly, an arrival timestamp is taken close to the arrival.
            crate::realtime::promote_current_thread(125_000_000, 100_000);
            let mut buf = [0u8; 1500];
            while !stop.load(Ordering::Relaxed) {
                match net::recv_timestamped(&socket, &mut buf) {
                    Ok(received) => {
                        let replies = clock
                            .lock()
                            .unwrap()
                            .handle_message(&buf[..received.length], received.arrival_ns);
                        sockets.send(&clock, replies);
                    }
                    Err(error) if net::is_timeout(&error) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        })?;
    Ok(())
}
