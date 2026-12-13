// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Runs an [`OrdinaryClock`] on real sockets, in three background threads:
//! one per PTP port to receive, and one to send what is due.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use paradiso_proto::ptp::{self, ClockIdentity, PortIdentity};
use socket2::SockRef;

use crate::clock::{ClockModel, ClockSource};
use crate::net::{self, local_now_ns, LinkKind};
use crate::ordinary_clock::{ClockConfig, ClockStatus, NotServing, OrdinaryClock, Port, Transmit};
use crate::ring::Snapshot;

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
    /// This clock's identity, when the default will not do. By default a
    /// clock that may become grandmaster takes its identity from the
    /// network card, as devices do, so that it is the same clock each
    /// time it runs; a clock that only follows is never named by anyone
    /// and takes an identity unique to this run, as does any clock whose
    /// card's address the system will not give (Wi-Fi on macOS). Two clocks on one
    /// network must not share an identity, so give one here when running
    /// two grandmaster-capable clocks on one network card.
    pub identity: Option<ClockIdentity>,
}

impl PtpOptions {
    /// Follow only, never serve time.
    pub fn follow(domain: u8) -> Self {
        PtpOptions {
            domain,
            grandmaster: false,
            priority1: 255,
            identity: None,
        }
    }
}

/// Whether, and how, a clock may serve time to the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Serve {
    /// Follow only, never serve ([`NotServing::FollowOnly`]).
    Never,
    /// Serve as a clock of last resort when no other master is heard
    /// ([`ClockConfig::last_resort`]: priority1 and priority2 255, so any
    /// configured clock outranks it), and only on a link known to be
    /// wired. On Wi-Fi ([`NotServing::Wireless`]), or a link whose kind
    /// cannot be told ([`NotServing::UnknownLink`]), it only follows.
    IfAlone,
    /// Serve with this priority1 (priority2 128) when no better clock is
    /// heard: for a clock meant to be master, or to stand behind a chosen
    /// one. Deliberate, so a link whose kind cannot be told does not stop
    /// it; Wi-Fi does ([`NotServing::Wireless`]).
    Prefer { priority1: u8 },
}

/// Why a clock asked to `serve` on a link of kind `link` will only follow,
/// or `None` when it may serve.
// Used by the service from the next change on.
#[cfg_attr(not(test), allow(dead_code))]
fn refusal(serve: Serve, link: LinkKind) -> Option<NotServing> {
    match (serve, link) {
        (Serve::Never, _) => Some(NotServing::FollowOnly),
        (_, LinkKind::Wireless) => Some(NotServing::Wireless),
        (Serve::IfAlone, LinkKind::Wired) => None,
        (Serve::IfAlone, _) => Some(NotServing::UnknownLink),
        (Serve::Prefer { .. }, _) => None,
    }
}

/// The clock, and a copy of its time that can be read without the lock.
struct Shared {
    clock: Mutex<OrdinaryClock>,
    /// Whether there is a time to give, then the three parts of the
    /// [`ClockModel`].
    model: Snapshot<4>,
}

/// A lock whose holder panicked is taken as it stands: the clock's state
/// is still readable.
fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    /// Runs `f` on the clock, then publishes the time it now gives.
    fn with<R>(&self, f: impl FnOnce(&mut OrdinaryClock) -> R) -> R {
        let mut clock = recover(&self.clock);
        let result = f(&mut clock);
        // Still under the lock, so writes to the snapshot take turns.
        self.model.write(ClockModel::to_words(clock.clock()));
        result
    }
}

impl ClockSource for PtpService {
    fn clock(&self) -> Option<ClockModel> {
        PtpService::clock(self)
    }

    fn try_clock(&self) -> Option<Option<ClockModel>> {
        PtpService::try_clock(self)
    }
}

/// A PTP clock on one interface. Stops when dropped.
pub struct PtpService {
    clock: Arc<Shared>,
    stop: Arc<AtomicBool>,
    kernel_timestamps: bool,
    domain: u8,
}

/// This clock's identity on the network; see [`PtpOptions::identity`].
fn identity(interface: Ipv4Addr, options: &PtpOptions) -> PortIdentity {
    let from_card = || {
        net::hardware_address(interface)
            .filter(|_| options.grandmaster)
            .map(ClockIdentity::from_mac)
    };
    let clock = options.identity.or_else(from_card).unwrap_or_else(|| {
        let mut id = RandomState::new().build_hasher().finish().to_be_bytes();
        id[3] = 0xff;
        id[4] = 0xfe;
        ClockIdentity(id)
    });
    PortIdentity { clock, port: 1 }
}

struct Sockets {
    event: UdpSocket,
    general: UdpSocket,
}

impl Sockets {
    /// Sends messages, reporting departure times, until nothing more follows.
    fn send(&self, clock: &Shared, mut queue: Vec<Transmit>) {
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
                queue.extend(clock.with(|clock| clock.sent(report, departure)));
            }
        }
    }
}

/// Says which PTP port could not be opened and, when the system refused it,
/// why and what to do. PTP's ports are fixed by the standard and are below
/// 1024, which Linux keeps for root unless the program is given leave.
fn port_error(error: io::Error, port: u16) -> io::Error {
    let message = if error.kind() == io::ErrorKind::PermissionDenied {
        let remedy = if cfg!(target_os = "linux") {
            " Give this program leave to use them, again after each rebuild: \
             sudo setcap cap_net_bind_service+ep <path to this program> \
             (add ,cap_sys_nice before +ep to keep real-time scheduling)."
        } else {
            " Run with the privilege this system asks for to use them."
        };
        format!(
            "PTP needs UDP ports {} and {}, and this system refused port {port}: \
             ports below 1024 are reserved.{remedy}",
            ptp::EVENT_PORT,
            ptp::GENERAL_PORT
        )
    } else {
        format!("could not open PTP port {port}: {error}")
    };
    io::Error::new(error.kind(), message)
}

impl PtpService {
    pub fn start(interface: Ipv4Addr, options: PtpOptions) -> io::Result<Self> {
        let open = |port| {
            net::open_receiver(ptp::MULTICAST, port, interface, false)
                .map_err(|error| port_error(error, port))
        };
        let event = open(ptp::EVENT_PORT)?;
        let general = open(ptp::GENERAL_PORT)?;
        // Messages leave from the sockets bound to the PTP ports, so they
        // carry those ports as their source. Loopback stays on so that
        // other programs on this machine hear them.
        for socket in [&event, &general] {
            net::configure_sending(&SockRef::from(socket), interface, 1, net::DSCP_CLOCK)?;
        }
        // Only event messages are timed, but stamping both costs nothing.
        let kernel_timestamps = net::enable_rx_timestamps(&event);
        net::enable_rx_timestamps(&general);

        let identity = identity(interface, &options);
        let mut config = if options.grandmaster {
            ClockConfig::preferred(options.domain, identity, options.priority1, 128)
        } else {
            ClockConfig::follow_only(options.domain, identity)
        };
        // As this has always announced it; whether the system clock is
        // kept to UTC is not asked yet.
        config.utc_offset_valid = true;
        // Two processes on one card that start in the same instant still
        // number their Announces apart.
        config.sequence_seed = RandomState::new().build_hasher().finish();
        // If this becomes grandmaster with nothing to carry on from, it
        // serves the system clock's idea of the time.
        let own_time = ClockModel::fixed(local_now_ns(), net::system_tai_ns());
        let clock = Arc::new(Shared {
            clock: Mutex::new(OrdinaryClock::new(config, own_time)),
            model: Snapshot::new([0; 4]),
        });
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
                        let due = clock.with(|clock| clock.poll(local_now_ns()));
                        sockets.send(&clock, due);
                        std::thread::sleep(POLL_INTERVAL);
                    }
                })?;
        }
        Ok(PtpService {
            clock,
            stop,
            kernel_timestamps,
            domain: options.domain,
        })
    }

    /// The current map from local time to PTP time: once locked to a
    /// master, or immediately when this machine is the grandmaster.
    pub fn clock(&self) -> Option<ClockModel> {
        ClockModel::from_words(self.clock.model.read())
    }

    /// The same as [`PtpService::clock`], for a real-time thread: it never
    /// waits. The outer `None` means the clock was being updated at that
    /// instant; carry on with the last answer.
    pub fn try_clock(&self) -> Option<Option<ClockModel>> {
        self.clock.model.try_read().map(ClockModel::from_words)
    }

    /// Whether arrivals are stamped by the kernel rather than read by this
    /// program after it wakes.
    pub fn kernel_timestamps(&self) -> bool {
        self.kernel_timestamps
    }

    pub fn status(&self) -> ClockStatus {
        recover(&self.clock.clock).status()
    }

    /// The PTP domain this clock follows (or serves), as it was started.
    pub fn domain(&self) -> u8 {
        self.domain
    }

    /// A service on `domain` with no sockets and no threads, which never
    /// locks: for tests of what refuses an unlocked clock.
    #[cfg(test)]
    pub(crate) fn unstarted(domain: u8) -> PtpService {
        let config = ClockConfig::follow_only(
            domain,
            PortIdentity {
                clock: ClockIdentity([1; 8]),
                port: 1,
            },
        );
        PtpService {
            clock: Arc::new(Shared {
                clock: Mutex::new(OrdinaryClock::new(config, ClockModel::fixed(0, 0))),
                model: Snapshot::new([0; 4]),
            }),
            stop: Arc::new(AtomicBool::new(true)),
            kernel_timestamps: false,
            domain,
        }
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
    clock: &Arc<Shared>,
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
                        let replies = clock.with(|clock| {
                            clock.handle_message(&buf[..received.length], received.arrival_ns)
                        });
                        sockets.send(&clock, replies);
                    }
                    Err(error) if net::is_timeout(&error) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_ptp_port_says_which_port_and_what_to_do() {
        let refused = io::Error::from(io::ErrorKind::PermissionDenied);
        let error = port_error(refused, ptp::EVENT_PORT);
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let message = error.to_string();
        assert!(message.contains("319"), "{message}");
        assert!(message.contains("below 1024"), "{message}");
        if cfg!(target_os = "linux") {
            assert!(message.contains("setcap cap_net_bind_service"), "{message}");
        }
    }

    #[test]
    fn status_survives_a_poisoned_lock() {
        let own_time = ClockModel::fixed(0, 0);
        let config = ClockConfig::follow_only(
            0,
            PortIdentity {
                clock: ClockIdentity([1; 8]),
                port: 1,
            },
        );
        let shared = Arc::new(Shared {
            clock: Mutex::new(OrdinaryClock::new(config, own_time)),
            model: Snapshot::new([0; 4]),
        });
        let poisoner = shared.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.clock.lock().unwrap();
            panic!("a holder of the clock lock panics");
        })
        .join();
        assert!(shared.clock.is_poisoned());
        let service = PtpService {
            clock: shared,
            stop: Arc::new(AtomicBool::new(true)),
            kernel_timestamps: false,
            domain: 0,
        };
        let _ = service.status();
        // Updates through the lock carry on too.
        let _ = service.clock.with(|clock| clock.status());
    }

    #[test]
    fn serving_is_refused_on_wireless() {
        let prefer = Serve::Prefer { priority1: 100 };
        for serve in [Serve::IfAlone, prefer] {
            assert_eq!(
                refusal(serve, LinkKind::Wireless),
                Some(NotServing::Wireless)
            );
            assert_eq!(refusal(serve, LinkKind::Wired), None);
        }
        // Serving when alone needs a link known to be wired; a deliberate
        // preference is refused on Wi-Fi only.
        for link in [LinkKind::Unknown, LinkKind::Absent] {
            assert_eq!(refusal(Serve::IfAlone, link), Some(NotServing::UnknownLink));
            assert_eq!(refusal(prefer, link), None);
        }
        for link in [
            LinkKind::Wired,
            LinkKind::Wireless,
            LinkKind::Unknown,
            LinkKind::Absent,
        ] {
            assert_eq!(refusal(Serve::Never, link), Some(NotServing::FollowOnly));
        }
    }

    #[test]
    fn other_socket_errors_pass_through_with_the_port() {
        let busy = io::Error::from(io::ErrorKind::AddrInUse);
        let error = port_error(busy, ptp::GENERAL_PORT);
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(error.to_string().contains("320"), "{error}");
    }
}
