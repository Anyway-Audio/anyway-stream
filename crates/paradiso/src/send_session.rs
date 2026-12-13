// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sends one stream: paces its packets by the clock, announces it, and
//! withdraws the announcement when it ends.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use crate::clock::{ClockModel, MediaClock};
use crate::net::{self, local_now_ns};
use crate::proto::pcm::Encoding;
use crate::proto::sap;
use crate::proto::sdp::{RefClock, StreamInfo};
use crate::ptp_service::PtpService;
use crate::sender::Packetizer;

/// The rate streams are sent at.
pub const SAMPLE_RATE: u32 = 48_000;
/// 1 ms, the packet time every AES67 device accepts.
pub const FRAMES_PER_PACKET: u32 = 48;
const FRAMES: i64 = FRAMES_PER_PACKET as i64;
const SAP_INTERVAL_NS: i64 = 30_000_000_000;
/// Announce often at first so a listener finds the stream quickly.
const SAP_BURST_S: [i64; 5] = [1, 2, 4, 8, 16];
const RESYNC_NS: i64 = 100_000_000;

/// The multicast address a stream is sent to when none is given: in the
/// range Dante devices accept (239.69.x.x), and settled by the sender's
/// address and the stream's name, so that it is the same every run and two
/// streams from one machine do not share an address.
pub fn default_group(interface: Ipv4Addr, name: &str) -> Ipv4Addr {
    let hash = stream_hash(interface, name);
    let folded = (hash ^ (hash >> 16) ^ (hash >> 32) ^ (hash >> 48)) as u16;
    Ipv4Addr::new(239, 69, (folded >> 8) as u8, folded as u8)
}

/// The number that identifies a sent stream's session (the `o=` line). A
/// receiver takes a new number for a new stream, so it must not change
/// from run to run.
pub fn session_id(interface: Ipv4Addr, name: &str) -> u64 {
    let hash = stream_hash(interface, name);
    ((hash ^ (hash >> 32)) as u32).max(1) as u64
}

/// A hash (FNV-1a) of what tells one sent stream from another: the address
/// it is sent from and its name.
fn stream_hash(interface: Ipv4Addr, name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in interface.octets().iter().chain(name.as_bytes()) {
        hash = (hash ^ *byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Where a stream's audio comes from.
pub trait PacketSource {
    /// Fills one packet's samples, for the packet whose first frame is
    /// nominally the one given, and returns the frame its first sample was
    /// really taken at: a tone is "taken" now, captured audio was taken a
    /// little while ago.
    fn fill(
        &mut self,
        frame: i64,
        model: &ClockModel,
        media: &MediaClock,
        samples: &mut [f32],
    ) -> i64;
}

/// A sine wave, the same on every channel.
pub struct Tone {
    amplitude: f64,
    phase_step: f64,
    phase: f64,
    channels: usize,
}

impl Tone {
    pub fn new(frequency: f64, level_db: f64, sample_rate: u32, channels: usize) -> Tone {
        Tone {
            amplitude: 10f64.powf(level_db / 20.0),
            phase_step: std::f64::consts::TAU * frequency / sample_rate as f64,
            phase: 0.0,
            channels,
        }
    }
}

impl PacketSource for Tone {
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        for frame_samples in samples.chunks_exact_mut(self.channels) {
            frame_samples.fill((self.amplitude * self.phase.sin()) as f32);
            self.phase = (self.phase + self.phase_step) % std::f64::consts::TAU;
        }
        frame
    }
}

/// The stream to send. Made with [`SendConfig::new`], then changed field
/// by field: it is `non_exhaustive`, so that a field added later does not
/// break its callers. It has no `Default`, as a stream's name and channel
/// count have no honest default.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SendConfig {
    pub name: String,
    /// The multicast address to send to; by default one settled by the
    /// sender's address and the stream's name (see [default_group]).
    pub destination: Option<Ipv4Addr>,
    pub port: u16,
    pub channels: u16,
    /// The PTP domain of the clock service given with it, which must be
    /// the service's own (see [check_clock]). Unused when free-running.
    pub domain: u8,
    /// The number that identifies the stream's session (the `o=` line), 1
    /// to `u32::MAX`. `None`: one settled by the sender's address and the
    /// stream's name (see [session_id]), which changes when either does.
    ///
    /// A session is its id together with the origin address in the `o=`
    /// line, which is always the sender's interface address. So a stream
    /// opened again with the same id from the same address (after a
    /// restart, a new destination or a new name) is the same session to a
    /// receiver, announced with a newer version. From another address it
    /// is a different session to receivers, whatever the id: receivers,
    /// this crate's [`crate::browse::Browser`] among them, know a session
    /// by its origin and id.
    ///
    /// The version is the TAI time in whole seconds when the stream was
    /// opened: two opens within the same second announce the same
    /// version, and a receiver may take the second for the first.
    pub session_id: Option<u64>,
}

impl SendConfig {
    /// A stream of `channels` channels named `name`, sent as existing
    /// callers sent theirs: to the group and with the session id settled
    /// by the sender's address and the name, on port 5004 (AES67's), timed
    /// on PTP domain 0.
    pub fn new(name: impl Into<String>, channels: u16) -> SendConfig {
        SendConfig {
            name: name.into(),
            destination: None,
            port: 5004,
            channels,
            domain: 0,
            session_id: None,
        }
    }
}

/// Why a stream could not be sent.
#[derive(Debug)]
#[non_exhaustive]
pub enum SendError {
    Channels,
    NotMulticast(Ipv4Addr),
    Io(io::Error),
    /// The clock service given has no lock: a stream sent now would carry
    /// timestamps no receiver could place.
    NoLock,
    /// The stream asks for a PTP domain the clock service does not follow.
    Domain {
        asked: u8,
        service: u8,
    },
    /// A session id of 0, or one past 32 bits, which SDP readers do not
    /// all take.
    SessionId(u64),
    /// A capture source was asked to read a capture buffer it cannot: the
    /// text says why.
    Capture(String),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Channels => f.write_str(
                "channels must be 1 to 8 (the most a 1 ms L24 packet interoperates with)",
            ),
            SendError::NotMulticast(destination) => {
                write!(f, "{destination} is not a multicast address")
            }
            SendError::Io(error) => error.fmt(f),
            SendError::NoLock => f.write_str("the clock is not locked to a PTP master"),
            SendError::Domain { asked, service } => write!(
                f,
                "the stream asks for PTP domain {asked}, and the clock service follows domain {service}"
            ),
            SendError::Capture(why) => f.write_str(why),
            SendError::SessionId(id) => write!(
                f,
                "session id {id} is out of range: it must be 1 to {}",
                u32::MAX
            ),
        }
    }
}

impl std::error::Error for SendError {}

impl From<io::Error> for SendError {
    fn from(error: io::Error) -> Self {
        SendError::Io(error)
    }
}

/// Whether a stream may have this many channels.
pub fn check_channels(channels: u16) -> Result<(), SendError> {
    if channels == 0 || channels > 8 {
        return Err(SendError::Channels);
    }
    Ok(())
}

/// Whether a stream may be sent on a clock service: it must be locked
/// (`locked`), and the domain the stream asks for (`asked`) must be the
/// one the service follows (`service`). Another domain is refused first,
/// since waiting for a lock would not mend it.
pub fn check_clock(locked: bool, asked: u8, service: u8) -> Result<(), SendError> {
    if asked != service {
        return Err(SendError::Domain { asked, service });
    }
    if !locked {
        return Err(SendError::NoLock);
    }
    Ok(())
}

/// The session id a stream is given: the caller's, if in range, or else
/// the one derived from the sender's address and the stream's name.
fn chosen_session_id(
    given: Option<u64>,
    interface: Ipv4Addr,
    name: &str,
) -> Result<u64, SendError> {
    match given {
        Some(id) if id == 0 || id > u32::MAX as u64 => Err(SendError::SessionId(id)),
        Some(id) => Ok(id),
        None => Ok(session_id(interface, name)),
    }
}

/// What one call of [SendSession::send_next] did.
#[derive(Clone, Copy, Debug)]
pub struct Sent {
    /// How long after it was due the packet left.
    pub late_ns: i64,
    /// This machine stalled, or the clock stepped: nothing was sent, and
    /// the next packet rejoins the present.
    pub resynced: bool,
    /// The clock service follows another grandmaster now; the stream's
    /// description names it and has been announced again.
    pub grandmaster_changed: bool,
    /// The packet could not be handed to the network, and was not counted
    /// in [SendSession::sent].
    pub failed: bool,
}

/// One stream being sent. Its announcement is withdrawn when it is
/// dropped.
pub struct SendSession {
    interface: Ipv4Addr,
    stream: StreamInfo,
    sdp: String,
    sap_hash: u16,
    sap_socket: UdpSocket,
    sap_to: SocketAddrV4,
    socket: UdpSocket,
    to: SocketAddrV4,
    packetizer: Packetizer,
    media: MediaClock,
    ptp: Option<Arc<PtpService>>,
    model: ClockModel,
    /// The first frame of the next packet, once the first has been timed.
    frame: Option<i64>,
    next_sap: i64,
    announcements: usize,
    next_check: i64,
    sent: u64,
    samples: Vec<f32>,
    packet: Vec<u8>,
    withdrawn: bool,
}

impl SendSession {
    /// Opens the stream and its announcement; nothing is sent until
    /// [SendSession::send_next] is called.
    ///
    /// With a PTP service the stream is timed by it, starting from the
    /// model given, and names its grandmaster. The service must be locked
    /// and follow the domain the stream asks for (see [check_clock]).
    /// Without one it free-runs on the model given.
    pub fn open(
        interface: Ipv4Addr,
        config: SendConfig,
        ptp: Option<Arc<PtpService>>,
        model: ClockModel,
    ) -> Result<SendSession, SendError> {
        check_channels(config.channels)?;
        // The same session every run, so that a receiver takes a restart as
        // a new version of the stream it knows and not as another stream.
        // The version is the time, so each run's is higher than the last.
        let session_id = chosen_session_id(config.session_id, interface, &config.name)?;
        let ref_clock = match &ptp {
            Some(ptp) => {
                check_clock(ptp.clock().is_some(), config.domain, ptp.domain())?;
                RefClock::Ptp {
                    grandmaster: ptp.status().grandmaster().unwrap_or_default(),
                    domain: config.domain,
                }
            }
            None => RefClock::Local,
        };
        let name = config.name;
        let destination = config
            .destination
            .unwrap_or_else(|| default_group(interface, &name));
        if !destination.is_multicast() {
            return Err(SendError::NotMulticast(destination));
        }
        let stream = StreamInfo {
            name,
            origin: interface,
            session_id,
            session_version: net::system_tai_ns() as u64 / 1_000_000_000,
            destination,
            port: config.port,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: SAMPLE_RATE,
            channels: config.channels,
            frames_per_packet: FRAMES_PER_PACKET,
            ref_clock,
            media_clock_offset: Some(0),
            source: None,
        };
        let sdp = stream.to_sdp();
        let sap_hash = sap::id_hash(&sdp);
        let sap_socket = net::open_sender(interface, stream.ttl as u32, 0)?;
        let socket = net::open_sender(interface, stream.ttl as u32, net::DSCP_MEDIA)?;
        let seed = local_now_ns() as u64 ^ stream.session_version;
        let packetizer = Packetizer::new(
            stream.payload_type,
            stream.encoding,
            config.channels as usize,
            seed as u32,
            (seed >> 32) as u16,
        );
        Ok(SendSession {
            interface,
            sdp,
            sap_hash,
            sap_socket,
            sap_to: SocketAddrV4::new(sap::MULTICAST, sap::PORT),
            socket,
            to: SocketAddrV4::new(destination, config.port),
            packetizer,
            media: MediaClock {
                sample_rate: SAMPLE_RATE,
                offset: 0,
            },
            ptp,
            model,
            frame: None,
            next_sap: 0,
            announcements: 0,
            next_check: local_now_ns() + 1_000_000_000,
            sent: 0,
            samples: vec![0f32; FRAMES as usize * config.channels as usize],
            packet: Vec::new(),
            withdrawn: false,
            stream,
        })
    }

    /// The stream as it is announced now.
    pub fn stream(&self) -> &StreamInfo {
        &self.stream
    }

    /// How many packets have been sent.
    pub fn sent(&self) -> u64 {
        self.sent
    }

    fn next_packet(&self, now: i64) -> i64 {
        let frame = self.media.frame(self.model.ptp_ns(now));
        frame - frame.rem_euclid(FRAMES) + FRAMES
    }

    /// Waits until the next packet is due, sends it, and announces the
    /// stream when an announcement is due.
    pub fn send_next(&mut self, source: &mut dyn PacketSource) -> Sent {
        if let Some(locked) = self.ptp.as_ref().and_then(|ptp| ptp.clock()) {
            self.model = locked; // otherwise hold the last model
        }
        let frame = match self.frame {
            Some(frame) => frame,
            None => self.next_packet(local_now_ns()),
        };
        // A packet leaves once its last frame has been "captured".
        let due = self.model.local_ns(self.media.ptp_ns(frame + FRAMES));
        let now = local_now_ns();
        if (now - due).abs() > RESYNC_NS {
            // This machine stalled, or the clock stepped: rejoin the present.
            self.frame = Some(self.next_packet(now));
            return Sent {
                late_ns: 0,
                resynced: true,
                grandmaster_changed: false,
                failed: false,
            };
        }
        net::sleep_until(due);
        let late_ns = local_now_ns() - due;

        let first_frame = source.fill(frame, &self.model, &self.media, &mut self.samples);
        self.packetizer.packet(
            self.media.timestamp(first_frame),
            &self.samples,
            &mut self.packet,
        );
        let failed = self.socket.send_to(&self.packet, self.to).is_err();
        if !failed {
            self.sent += 1;
        }
        self.frame = Some(frame + FRAMES);

        let now = local_now_ns();
        let mut grandmaster_changed = false;
        if now >= self.next_check {
            self.next_check += 1_000_000_000;
            // The description names the grandmaster, so a new one means a
            // new version of the session, announced straight away.
            let grandmaster = self.ptp.as_ref().and_then(|ptp| ptp.status().grandmaster());
            if grandmaster.is_some_and(|g| self.stream.follow_grandmaster(g)) {
                self.sdp = self.stream.to_sdp();
                self.sap_hash = sap::id_hash(&self.sdp);
                (self.next_sap, self.announcements) = (0, 0);
                grandmaster_changed = true;
            }
        }
        if now >= self.next_sap {
            let wait = SAP_BURST_S
                .get(self.announcements)
                .map(|s| s * 1_000_000_000);
            self.next_sap = now + wait.unwrap_or(SAP_INTERVAL_NS);
            self.announcements += 1;
            let announcement = sap::write(false, self.sap_hash, self.interface, &self.sdp);
            let _ = self.sap_socket.send_to(&announcement, self.sap_to);
        }
        Sent {
            late_ns,
            resynced: false,
            grandmaster_changed,
            failed,
        }
    }

    /// Tells receivers the stream is gone rather than leaving them to time
    /// out. Said three times, since one lost packet would leave the stream
    /// listed until then. The withdrawal carries the whole description, as
    /// a Dante device's does: Dante Controller ignores one that carries
    /// only the origin line. Done once; on drop if not before. A stream
    /// that was never announced is not withdrawn.
    pub fn withdraw(&mut self) {
        if self.withdrawn {
            return;
        }
        self.withdrawn = true;
        // Never announced: nothing to take back.
        if self.announcements == 0 {
            return;
        }
        let withdrawal = sap::write(true, self.sap_hash, self.interface, &self.sdp);
        for n in 0..3 {
            if n > 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.sap_socket.send_to(&withdrawal, self.sap_to);
        }
    }
}

impl SendSession {
    /// Lets the stream go without withdrawing its announcement, for a
    /// session a newer one of the same stream (the same session id) has
    /// replaced: the old one's withdrawal, arriving after the new
    /// announcement, could make a receiver drop that. Receivers take the
    /// newer version's announcement in place of the old.
    ///
    /// The caller's duty: call it only once the newer session has been
    /// announced (or will be, and is then withdrawn in its turn). Otherwise
    /// nothing ever withdraws the stream, and receivers list it until their
    /// announcement timeout.
    pub fn leave_announced(&mut self) {
        self.withdrawn = true;
    }
}

impl Drop for SendSession {
    fn drop(&mut self) {
        self.withdraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_from_one_machine_get_different_addresses() {
        let here = Ipv4Addr::new(192, 0, 2, 130);
        let a = default_group(here, "Paradiso test");
        let b = default_group(here, "Example input loop");
        assert_ne!(a, b);
        assert_eq!(a.octets()[..2], [239, 69]);
        // The same every run, so a subscription survives a restart.
        assert_eq!(a, default_group(here, "Paradiso test"));
        // And different on another machine sending the same name.
        assert_ne!(
            a,
            default_group(Ipv4Addr::new(192, 0, 2, 131), "Paradiso test")
        );
    }

    #[test]
    fn a_stream_keeps_its_session_identity_from_run_to_run() {
        // Found with Dante Controller: each run of one stream was listed as
        // another stream, because its session id was the time it started.
        let here = Ipv4Addr::new(192, 0, 2, 130);
        let id = session_id(here, "Paradiso test");
        assert_eq!(id, session_id(here, "Paradiso test"));
        assert_ne!(id, session_id(here, "Paradiso loop"));
        assert_ne!(
            id,
            session_id(Ipv4Addr::new(192, 0, 2, 131), "Paradiso test")
        );
        // A number any SDP reader takes: not zero, and within 32 bits.
        assert!(id != 0 && id <= u32::MAX as u64);
    }

    #[test]
    fn a_config_starts_from_what_existing_callers_got() {
        let config = SendConfig::new("Paradiso test", 2);
        assert_eq!(config.name, "Paradiso test");
        assert_eq!(config.channels, 2);
        // The group and the session id settled by the address and name,
        // the AES67 port, PTP domain 0.
        assert_eq!(config.destination, None);
        assert_eq!(config.port, 5004);
        assert_eq!(config.domain, 0);
        assert_eq!(config.session_id, None);
    }

    #[test]
    fn an_unlocked_clock_or_another_domain_is_refused() {
        assert!(check_clock(true, 0, 0).is_ok());
        assert!(check_clock(true, 127, 127).is_ok());
        assert!(matches!(check_clock(false, 0, 0), Err(SendError::NoLock)));
        assert!(matches!(
            check_clock(true, 1, 0),
            Err(SendError::Domain {
                asked: 1,
                service: 0
            })
        ));
        // Another domain is refused even before a lock: waiting for one
        // would not help.
        assert!(matches!(
            check_clock(false, 2, 0),
            Err(SendError::Domain {
                asked: 2,
                service: 0
            })
        ));
        assert_eq!(
            SendError::NoLock.to_string(),
            "the clock is not locked to a PTP master"
        );
        assert_eq!(
            SendError::Domain {
                asked: 1,
                service: 0
            }
            .to_string(),
            "the stream asks for PTP domain 1, and the clock service follows domain 0"
        );

        // And opening a stream asks the same of the service given.
        let open = |domain: u8, service: u8| {
            SendSession::open(
                Ipv4Addr::new(192, 0, 2, 130),
                SendConfig {
                    destination: Some(Ipv4Addr::new(239, 69, 250, 12)),
                    domain,
                    ..SendConfig::new("clock test", 2)
                },
                Some(Arc::new(PtpService::unstarted(service))),
                ClockModel::fixed(0, 0),
            )
        };
        assert!(matches!(open(0, 0), Err(SendError::NoLock)));
        assert!(matches!(
            open(3, 0),
            Err(SendError::Domain {
                asked: 3,
                service: 0
            })
        ));
    }
}
