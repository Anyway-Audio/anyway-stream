// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A PTPv2 ordinary clock: follows the best master on the network, and
//! when allowed, becomes the grandmaster if there is none better.
//!
//! The rule that decides (the best master clock algorithm, reduced to one
//! port) is: compare this clock's own description with the best one
//! announced by anyone else, and be master only if this one wins. So a
//! clock listens first, steps down once a better clock has qualified (two
//! Announces within four of its announce intervals, so that one stray
//! message unseats nothing), and takes over when the master it was
//! following goes quiet for three announce intervals.
//! On taking over it carries on from the time it had been following, so
//! streams in progress do not see the clock jump.
//!
//! Like [`Follower`], this owns no sockets. Pass in what arrives, send
//! what [`OrdinaryClock::handle_message`] and [`OrdinaryClock::poll`]
//! return, and report departures with [`OrdinaryClock::sent`].

use paradiso_proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity};

use crate::clock::ClockModel;
use crate::follower::{Follower, LockState, Status};

/// How long to listen for a better clock before becoming master.
const LISTEN_NS: i64 = 3_000_000_000;
const ANNOUNCE_INTERVAL_NS: i64 = 1_000_000_000;
const ANNOUNCE_LOG_INTERVAL: i8 = 0;
/// Eight Syncs a second, the AES67 media profile's default.
const SYNC_INTERVAL_NS: i64 = 125_000_000;
const SYNC_LOG_INTERVAL: i8 = -3;
/// Followers may measure delay once a second.
const DELAY_LOG_INTERVAL: i8 = 0;

/// Announce flag: the time is on the PTP timescale (TAI). Second octet of
/// flagField, bit 3 (1588-2008 Table 20; TO VERIFY).
const FLAG_PTP_TIMESCALE: u16 = 0x0008;
/// Announce flag: the UTC offset announced is known to be right. Second
/// octet of flagField, bit 2 (1588-2008 Table 20; TO VERIFY).
const FLAG_UTC_OFFSET_VALID: u16 = 0x0004;
/// Announce flags as this clock has always sent them; the tests compare
/// against it.
#[cfg(test)]
const FLAGS_ANNOUNCE: u16 = FLAG_PTP_TIMESCALE | FLAG_UTC_OFFSET_VALID;
/// TAI − UTC, unchanged since 2017.
const UTC_OFFSET_S: i16 = 37;
/// clockClass for a clock that may be master but has no outside reference:
/// the worst class that may still be master, 255 being slave-only
/// (1588-2008 Table 5, "default"; TO VERIFY).
const CLASS_DEFAULT: u8 = 248;
/// clockAccuracy "unknown" (1588-2008 Table 6; TO VERIFY).
const ACCURACY_UNKNOWN: u8 = 0xfe;
/// offsetScaledLogVariance when it has not been measured: the largest.
const VARIANCE_UNKNOWN: u16 = 0xffff;
/// timeSource INTERNAL_OSCILLATOR (1588-2008 Table 7; TO VERIFY).
const TIME_SOURCE_INTERNAL_OSCILLATOR: u8 = 0xa0;

/// priority1 and priority2 of a clock of last resort: the largest, so that
/// any clock that is configured at all outranks it.
pub const LAST_RESORT_PRIORITY: u8 = 255;

#[derive(Debug, Clone, Copy)]
pub struct ClockConfig {
    pub domain: u8,
    pub identity: PortIdentity,
    /// Whether this clock may become master. When false it only follows.
    pub master_capable: bool,
    /// First tie-breaker between candidate masters; lower wins. Devices
    /// default to 128, so a higher number makes this a clock of last resort.
    pub priority1: u8,
    pub priority2: u8,
    /// Whether to announce the UTC offset (TAI − UTC, 37 s) as valid
    /// (currentUtcOffsetValid). Set it only when the time served came from
    /// a clock that is itself kept to UTC, such as a system clock that NTP
    /// keeps; otherwise followers are told not to trust the offset.
    pub utc_offset_valid: bool,
}

impl ClockConfig {
    /// A clock that serves only when it hears no other master, and yields
    /// to any that it does hear: priority1 and priority2 are
    /// [`LAST_RESORT_PRIORITY`], and it describes itself as an
    /// unsynchronised clock (class 248, accuracy and variance unknown,
    /// internal oscillator). Ties between two such clocks go to the lower
    /// identity. `utc_offset_valid` is as for
    /// [`ClockConfig::utc_offset_valid`]. Cannot fail.
    pub fn last_resort(domain: u8, identity: PortIdentity, utc_offset_valid: bool) -> Self {
        ClockConfig {
            domain,
            identity,
            master_capable: true,
            priority1: LAST_RESORT_PRIORITY,
            priority2: LAST_RESORT_PRIORITY,
            utc_offset_valid,
        }
    }

    /// The flags this clock's Announce carries: never traceable, never a
    /// leap second.
    fn announce_flags(&self) -> u16 {
        if self.utc_offset_valid {
            FLAG_PTP_TIMESCALE | FLAG_UTC_OFFSET_VALID
        } else {
            FLAG_PTP_TIMESCALE
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Waiting to hear whether a better clock exists.
    Listening,
    /// This clock is the grandmaster.
    Master,
    /// Following another clock.
    Follower,
}

/// Which UDP port a message goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    Event,
    General,
}

/// A message whose departure time must be reported back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    Sync(u16),
    DelayReq(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transmit {
    pub port: Port,
    pub bytes: Vec<u8>,
    /// When set, call [`OrdinaryClock::sent`] with this once it has left.
    pub report: Option<Sent>,
}

#[derive(Debug, Clone, Copy)]
pub struct ClockStatus {
    pub role: Role,
    pub identity: ClockIdentity,
    /// State of the following side; meaningful when `role` is `Follower`.
    pub follower: Status,
}

impl ClockStatus {
    /// The clock the network's time comes from, if one is established:
    /// this one when master.
    pub fn grandmaster(&self) -> Option<ClockIdentity> {
        match self.role {
            Role::Master => Some(self.identity),
            Role::Follower => self.follower.grandmaster,
            Role::Listening => None,
        }
    }

    /// True when [`OrdinaryClock::clock`] has a time to give.
    pub fn locked(&self) -> bool {
        match self.role {
            Role::Master => true,
            Role::Follower => self.follower.state == LockState::Locked,
            Role::Listening => false,
        }
    }
}

pub struct OrdinaryClock {
    config: ClockConfig,
    follower: Follower,
    role: Role,
    /// This clock's own time, used when master.
    own_time: ClockModel,
    /// The last time followed, to carry on from when taking over.
    followed_time: Option<ClockModel>,
    listen_until: Option<i64>,
    next_announce: i64,
    next_sync: i64,
    announce_sequence: u16,
    sync_sequence: u16,
}

impl OrdinaryClock {
    /// `own_time` maps local time to the PTP time this clock will serve if
    /// it becomes master with nothing to carry on from; normally the system
    /// clock.
    pub fn new(config: ClockConfig, own_time: ClockModel) -> Self {
        OrdinaryClock {
            config,
            follower: Follower::new(config.domain, config.identity),
            role: Role::Listening,
            own_time,
            followed_time: None,
            listen_until: None,
            next_announce: 0,
            next_sync: 0,
            announce_sequence: 0,
            sync_sequence: 0,
        }
    }

    /// How this clock describes itself to the network.
    fn own_announce(&self) -> Announce {
        Announce {
            origin_ns: 0,
            utc_offset: UTC_OFFSET_S,
            priority1: self.config.priority1,
            clock_class: CLASS_DEFAULT,
            clock_accuracy: ACCURACY_UNKNOWN,
            variance: VARIANCE_UNKNOWN,
            priority2: self.config.priority2,
            grandmaster: self.config.identity.clock,
            steps_removed: 0,
            time_source: TIME_SOURCE_INTERNAL_OSCILLATOR,
        }
    }

    fn header(&self, message_type: u8, flags: u16, sequence_id: u16, log_interval: i8) -> Header {
        Header {
            message_type,
            domain: self.config.domain,
            flags,
            correction: 0,
            source: self.config.identity,
            sequence_id,
            log_interval,
        }
    }

    /// Feeds one message from either port, with its arrival time. Returns
    /// anything to send in reply.
    pub fn handle_message(&mut self, buf: &[u8], rx_local_ns: i64) -> Vec<Transmit> {
        let Ok((header, message)) = ptp::parse(buf) else {
            return Vec::new();
        };
        if header.domain != self.config.domain || header.source == self.config.identity {
            return Vec::new();
        }
        let mut out = Vec::new();
        match message {
            Message::Announce(announce) => {
                // A clock no better than this one is not worth following;
                // it will hear this clock's announcements and yield.
                let worse = announce.rank() >= self.own_announce().rank();
                // While serving, a better clock must qualify before this
                // one yields to it.
                self.follower.set_qualify_first(self.role == Role::Master);
                if !(self.config.master_capable && worse) {
                    self.follower.handle_message(buf, rx_local_ns);
                }
            }
            Message::DelayReq { .. } if self.role == Role::Master => {
                let mut reply =
                    self.header(ptp::DELAY_RESP, 0, header.sequence_id, DELAY_LOG_INTERVAL);
                reply.correction = header.correction;
                let message = Message::DelayResp {
                    receive_ns: self.own_time.ptp_ns(rx_local_ns),
                    requesting: header.source,
                };
                if let Some(bytes) = ptp::write(&reply, &message) {
                    out.push(Transmit {
                        port: Port::General,
                        bytes,
                        report: None,
                    });
                }
            }
            _ => self.follower.handle_message(buf, rx_local_ns),
        }
        self.update_role(rx_local_ns);
        out
    }

    fn update_role(&mut self, now_ns: i64) {
        let following = self.follower.status().state != LockState::NoMaster;
        let role = if following {
            Role::Follower
        } else if !self.config.master_capable {
            Role::Listening
        } else {
            let until = *self.listen_until.get_or_insert(now_ns + LISTEN_NS);
            if now_ns < until {
                Role::Listening
            } else {
                Role::Master
            }
        };
        if role == Role::Master && self.role != Role::Master {
            // Carry on from the time that was being followed, if any, so
            // nothing downstream sees a jump.
            if let Some(time) = self.followed_time.take() {
                self.own_time = time;
            }
            self.next_announce = now_ns;
            self.next_sync = now_ns;
        }
        self.role = role;
    }

    /// Returns what is due to be sent. Call every few milliseconds.
    pub fn poll(&mut self, now_ns: i64) -> Vec<Transmit> {
        let mut out = Vec::new();
        // Also notices a master that has gone quiet.
        if let Some((bytes, sequence)) = self.follower.poll_delay_req(now_ns) {
            out.push(Transmit {
                port: Port::Event,
                bytes,
                report: Some(Sent::DelayReq(sequence)),
            });
        }
        if self.follower.locked() {
            self.followed_time = self.follower.clock();
        }
        self.update_role(now_ns);
        if self.role != Role::Master {
            return out;
        }

        if now_ns >= self.next_announce {
            self.next_announce = now_ns + ANNOUNCE_INTERVAL_NS;
            self.announce_sequence = self.announce_sequence.wrapping_add(1);
            let header = self.header(
                ptp::ANNOUNCE,
                self.config.announce_flags(),
                self.announce_sequence,
                ANNOUNCE_LOG_INTERVAL,
            );
            if let Some(bytes) = ptp::write(&header, &Message::Announce(self.own_announce())) {
                out.push(Transmit {
                    port: Port::General,
                    bytes,
                    report: None,
                });
            }
        }
        if now_ns >= self.next_sync {
            self.next_sync = now_ns + SYNC_INTERVAL_NS;
            self.sync_sequence = self.sync_sequence.wrapping_add(1);
            // Two-step: the Sync carries no time; the Follow_Up that
            // follows says exactly when it left.
            let header = self.header(
                ptp::SYNC,
                ptp::FLAG_TWO_STEP,
                self.sync_sequence,
                SYNC_LOG_INTERVAL,
            );
            if let Some(bytes) = ptp::write(&header, &Message::Sync { origin_ns: 0 }) {
                out.push(Transmit {
                    port: Port::Event,
                    bytes,
                    report: Some(Sent::Sync(self.sync_sequence)),
                });
            }
        }
        out
    }

    /// Reports when a message left. Returns anything that must follow it.
    pub fn sent(&mut self, what: Sent, tx_local_ns: i64) -> Vec<Transmit> {
        match what {
            Sent::DelayReq(sequence) => {
                self.follower.delay_req_sent(sequence, tx_local_ns);
                Vec::new()
            }
            Sent::Sync(sequence) => {
                let header = self.header(ptp::FOLLOW_UP, 0, sequence, SYNC_LOG_INTERVAL);
                let message = Message::FollowUp {
                    precise_origin_ns: self.own_time.ptp_ns(tx_local_ns),
                };
                ptp::write(&header, &message)
                    .map(|bytes| Transmit {
                        port: Port::General,
                        bytes,
                        report: None,
                    })
                    .into_iter()
                    .collect()
            }
        }
    }

    /// The map from local time to PTP time: this clock's own when master,
    /// the followed clock's once locked, otherwise nothing.
    pub fn clock(&self) -> Option<ClockModel> {
        match self.role {
            Role::Master => Some(self.own_time),
            Role::Follower if self.follower.locked() => self.follower.clock(),
            _ => None,
        }
    }

    pub fn status(&self) -> ClockStatus {
        ClockStatus {
            role: self.role,
            identity: self.config.identity.clock,
            follower: self.follower.status(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK_NS: i64 = 5_000_000;
    const PATH_NS: i64 = 80_000;

    fn config(last: u8, master_capable: bool, priority1: u8) -> ClockConfig {
        ClockConfig {
            domain: 0,
            identity: PortIdentity {
                clock: ClockIdentity([0xaa, 0, 0, 0xff, 0xfe, 0, 0, last]),
                port: 1,
            },
            master_capable,
            priority1,
            priority2: 128,
            utc_offset_valid: true,
        }
    }

    fn identity(last: u8) -> PortIdentity {
        config(last, true, 128).identity
    }

    /// What a master sends first: its Announce, header and body.
    fn first_announce(clock: &mut OrdinaryClock) -> (Header, Announce) {
        assert!(clock.poll(0).is_empty());
        let due = clock.poll(LISTEN_NS);
        let (header, message) = ptp::parse(&due[0].bytes).unwrap();
        let Message::Announce(announce) = message else {
            panic!("expected Announce first")
        };
        (header, announce)
    }

    /// Clocks on one network segment sharing a simulated local timebase.
    /// Every message reaches every other running clock `PATH_NS` later.
    struct Network {
        clocks: Vec<OrdinaryClock>,
        running: Vec<bool>,
        now: i64,
    }

    impl Network {
        fn new(clocks: Vec<OrdinaryClock>) -> Self {
            let running = vec![true; clocks.len()];
            Network {
                clocks,
                running,
                now: 0,
            }
        }

        fn deliver(&mut self, from: usize, transmits: Vec<Transmit>) {
            let mut queue: Vec<(usize, Transmit)> =
                transmits.into_iter().map(|t| (from, t)).collect();
            while !queue.is_empty() {
                let (from, transmit) = queue.remove(0);
                if let Some(report) = transmit.report {
                    for follow in self.clocks[from].sent(report, self.now) {
                        queue.push((from, follow));
                    }
                }
                for to in 0..self.clocks.len() {
                    if to != from && self.running[to] {
                        let replies =
                            self.clocks[to].handle_message(&transmit.bytes, self.now + PATH_NS);
                        queue.extend(replies.into_iter().map(|t| (to, t)));
                    }
                }
            }
        }

        fn run(&mut self, seconds: f64) {
            let until = self.now + (seconds * 1e9) as i64;
            while self.now < until {
                for index in 0..self.clocks.len() {
                    if self.running[index] {
                        let due = self.clocks[index].poll(self.now);
                        self.deliver(index, due);
                    }
                }
                self.now += TICK_NS;
            }
        }

        fn time(&self, index: usize) -> i64 {
            self.clocks[index]
                .clock()
                .expect("clock has a time")
                .ptp_ns(self.now)
        }

        fn role(&self, index: usize) -> Role {
            self.clocks[index].status().role
        }
    }

    /// A clock whose own time starts at `epoch_s` seconds.
    fn clock(last: u8, master_capable: bool, priority1: u8, epoch_s: i64) -> OrdinaryClock {
        OrdinaryClock::new(
            config(last, master_capable, priority1),
            ClockModel::fixed(0, epoch_s * 1_000_000_000),
        )
    }

    /// An Announce from a clock that is not on the simulated network,
    /// sent once a second (log interval 0).
    fn foreign_announce(last: u8, priority1: u8, sequence: u16) -> Vec<u8> {
        let source = PortIdentity {
            clock: ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        };
        let header = Header {
            message_type: ptp::ANNOUNCE,
            domain: 0,
            flags: FLAGS_ANNOUNCE,
            correction: 0,
            source,
            sequence_id: sequence,
            log_interval: 0,
        };
        let announce = Announce {
            origin_ns: 0,
            utc_offset: UTC_OFFSET_S,
            priority1,
            clock_class: CLASS_DEFAULT,
            clock_accuracy: ACCURACY_UNKNOWN,
            variance: VARIANCE_UNKNOWN,
            priority2: 128,
            grandmaster: source.clock,
            steps_removed: 0,
            time_source: TIME_SOURCE_INTERNAL_OSCILLATOR,
        };
        ptp::write(&header, &Message::Announce(announce)).unwrap()
    }

    #[test]
    fn a_single_stray_announce_does_not_unseat_a_master() {
        let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
        network.run(4.0);
        assert_eq!(network.role(0), Role::Master);

        // One Announce from a better clock, then nothing more from it.
        let now = network.now;
        network.clocks[0].handle_message(&foreign_announce(9, 100, 1), now);
        assert_eq!(network.role(0), Role::Master);
        network.run(4.5);
        assert_eq!(network.role(0), Role::Master);
        // A second one, but more than four announce intervals after the
        // first, does not qualify it either.
        let now = network.now;
        network.clocks[0].handle_message(&foreign_announce(9, 100, 2), now);
        assert_eq!(network.role(0), Role::Master);
        network.run(2.0);
        assert_eq!(network.role(0), Role::Master);
    }

    #[test]
    fn a_better_master_qualifies_after_two_announces() {
        let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
        network.run(4.0);
        assert_eq!(network.role(0), Role::Master);

        let now = network.now;
        network.clocks[0].handle_message(&foreign_announce(9, 100, 1), now);
        assert_eq!(network.role(0), Role::Master);
        network.run(1.0);
        assert_eq!(network.role(0), Role::Master);
        // The second, one interval later: it qualifies, and is followed.
        let now = network.now;
        network.clocks[0].handle_message(&foreign_announce(9, 100, 2), now);
        assert_eq!(network.role(0), Role::Follower);
        let grandmaster = network.clocks[0].status().follower.grandmaster;
        assert_eq!(
            grandmaster,
            Some(ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0, 0, 9]))
        );
    }

    #[test]
    fn a_last_resort_master_announces_255_248_fe_ffff_255_a0() {
        for (valid, flags) in [(false, 0x0008), (true, 0x0008 | 0x0004)] {
            let config = ClockConfig::last_resort(0, identity(1), valid);
            let mut master = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
            let (header, announce) = first_announce(&mut master);
            // ptpTimescale, and currentUtcOffsetValid only when the host
            // says so; never traceable, never a leap second.
            assert_eq!(header.flags, flags, "utc_offset_valid {valid}");
            assert_eq!(
                (
                    announce.priority1,
                    announce.clock_class,
                    announce.clock_accuracy,
                    announce.variance,
                    announce.priority2,
                    announce.time_source,
                ),
                (255, 248, 0xfe, 0xffff, 255, 0xa0)
            );
            assert_eq!((announce.steps_removed, announce.utc_offset), (0, 37));
            assert_eq!(announce.grandmaster, identity(1).clock);
        }
    }

    #[test]
    fn it_yields_to_the_avio_description() {
        // As measured (docs/hardware-testing.md): priority 249/120,
        // class 248; identity made up.
        let mut avio_config = config(200, true, 249);
        avio_config.priority2 = 120;
        let avio = OrdinaryClock::new(avio_config, ClockModel::fixed(0, 7_000_000_000_000));
        let last_resort = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            ClockModel::fixed(0, 1_000_000_000_000),
        );
        // The last resort is serving before the AVIO appears.
        let mut network = Network::new(vec![last_resort, avio]);
        network.running[1] = false;
        network.run(5.0);
        assert_eq!(network.role(0), Role::Master);
        network.running[1] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Master)
        );
        assert!(network.clocks[0].status().locked());
        assert!((network.time(0) - network.time(1)).abs() < 100);
    }

    #[test]
    fn two_last_resort_clocks_split_on_identity_only() {
        let mut low = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            ClockModel::fixed(0, 1_000_000_000_000),
        );
        let mut high = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(2), true),
            ClockModel::fixed(0, 5_000_000_000_000),
        );
        // Everything that ranks them is equal but the identity.
        let (_, a) = first_announce(&mut low);
        let (_, b) = first_announce(&mut high);
        let (a, b) = (a.rank(), b.rank());
        assert_eq!((a.0, a.1, a.2, a.3, a.4), (b.0, b.1, b.2, b.3, b.4));
        assert!(a.5 < b.5);

        let mut network = Network::new(vec![
            OrdinaryClock::new(
                ClockConfig::last_resort(0, identity(2), true),
                ClockModel::fixed(0, 5_000_000_000_000),
            ),
            OrdinaryClock::new(
                ClockConfig::last_resort(0, identity(1), false),
                ClockModel::fixed(0, 1_000_000_000_000),
            ),
        ]);
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Master)
        );
    }

    #[test]
    fn alone_it_listens_then_becomes_grandmaster() {
        let mut network = Network::new(vec![clock(1, true, 128, 1_000)]);
        network.run(2.9);
        assert_eq!(network.role(0), Role::Listening);
        assert!(network.clocks[0].clock().is_none());
        network.run(0.2);
        assert_eq!(network.role(0), Role::Master);
        let status = network.clocks[0].status();
        assert!(status.locked());
        assert_eq!(status.grandmaster(), Some(status.identity));
        assert_eq!(network.time(0), 1_000_000_000_000 + network.now);
    }

    #[test]
    fn a_follow_only_clock_never_becomes_master() {
        let mut network = Network::new(vec![clock(1, false, 128, 1_000)]);
        network.run(20.0);
        assert_eq!(network.role(0), Role::Listening);
        assert!(network.clocks[0].poll(network.now).is_empty());
    }

    #[test]
    fn what_a_master_sends_is_well_formed() {
        let mut master = clock(1, true, 128, 1_000);
        assert!(master.poll(0).is_empty());
        let due = master.poll(LISTEN_NS);
        assert_eq!(due.len(), 2);

        let (header, message) = ptp::parse(&due[0].bytes).unwrap();
        assert_eq!((due[0].port, due[0].report), (Port::General, None));
        assert_eq!(header.flags, FLAGS_ANNOUNCE);
        let Message::Announce(announce) = message else {
            panic!("expected Announce")
        };
        assert_eq!(announce.grandmaster, header.source.clock);
        assert_eq!(
            (
                announce.priority1,
                announce.clock_class,
                announce.utc_offset
            ),
            (128, 248, 37)
        );
        assert_eq!(announce.steps_removed, 0);

        let (header, message) = ptp::parse(&due[1].bytes).unwrap();
        assert_eq!(due[1].port, Port::Event);
        assert!(header.two_step());
        assert_eq!(message, Message::Sync { origin_ns: 0 });
        let Some(Sent::Sync(sequence)) = due[1].report else {
            panic!("Sync must be reported")
        };

        // The Follow_Up carries the departure time on the master's clock.
        let follow_up = master.sent(Sent::Sync(sequence), LISTEN_NS + 40_000);
        let (header, message) = ptp::parse(&follow_up[0].bytes).unwrap();
        assert_eq!(header.sequence_id, sequence);
        assert_eq!(
            message,
            Message::FollowUp {
                precise_origin_ns: 1_000_000_000_000 + LISTEN_NS + 40_000
            }
        );

        // A delay request is answered with its arrival time.
        let requester = config(7, false, 128).identity;
        let request = ptp::write(
            &Header {
                message_type: ptp::DELAY_REQ,
                domain: 0,
                flags: 0,
                correction: 0,
                source: requester,
                sequence_id: 99,
                log_interval: 0x7f,
            },
            &Message::DelayReq { origin_ns: 0 },
        )
        .unwrap();
        let reply = master.handle_message(&request, LISTEN_NS + 1_000_000);
        let (header, message) = ptp::parse(&reply[0].bytes).unwrap();
        assert_eq!((reply[0].port, header.sequence_id), (Port::General, 99));
        assert_eq!(
            message,
            Message::DelayResp {
                receive_ns: 1_000_000_000_000 + LISTEN_NS + 1_000_000,
                requesting: requester
            }
        );
        // Sync repeats eight times a second, Announce once.
        assert_eq!(master.poll(LISTEN_NS + 124_000_000).len(), 0);
        assert_eq!(master.poll(LISTEN_NS + 125_000_000).len(), 1);
    }

    #[test]
    fn a_follower_locks_to_a_grandmaster_and_measures_the_path() {
        let mut network = Network::new(vec![
            clock(1, true, 128, 1_000),
            clock(2, false, 128, 5_000),
        ]);
        network.run(10.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Master, Role::Follower)
        );
        let status = network.clocks[1].status();
        assert!(status.locked());
        assert_eq!(
            status.grandmaster(),
            Some(network.clocks[0].status().identity)
        );
        assert!((status.follower.path_delay_ns.unwrap() - PATH_NS).abs() < 50);
        assert!((network.time(1) - network.time(0)).abs() < 100);
    }

    #[test]
    fn the_better_clock_wins_whichever_starts_first() {
        // Clock 1 is preferred (lower priority1). Start the other first.
        let mut network =
            Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
        network.running[0] = false;
        network.run(5.0);
        assert_eq!(network.role(1), Role::Master);

        network.running[0] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Master, Role::Follower)
        );
        assert!(network.clocks[1].status().locked());
        assert!((network.time(1) - network.time(0)).abs() < 100);
    }

    #[test]
    fn equal_clocks_settle_on_one_master() {
        let mut network =
            Network::new(vec![clock(1, true, 128, 1_000), clock(2, true, 128, 5_000)]);
        network.run(12.0);
        // Identity breaks the tie: the lower one is master.
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Master, Role::Follower)
        );
        assert!((network.time(1) - network.time(0)).abs() < 100);
    }

    #[test]
    fn a_follower_takes_over_without_a_jump_when_the_master_dies() {
        let mut network =
            Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
        network.run(10.0);
        assert_eq!(network.role(1), Role::Follower);
        let master_time = |now: i64| 1_000_000_000_000 + now;

        network.running[0] = false;
        // Its last Announce left at 9 s, so it is dropped three announce
        // intervals later, at 12 s.
        network.run(1.9);
        // Still holding the old master's time while waiting for it.
        assert_eq!(network.role(1), Role::Follower);
        network.run(0.2);
        assert_eq!(network.role(1), Role::Master);
        // It serves the time it had been following, not its own 5,000 s epoch.
        assert!((network.time(1) - master_time(network.now)).abs() < 200);

        // And the old master, returning, takes the role back.
        network.running[0] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Master, Role::Follower)
        );
    }
}
