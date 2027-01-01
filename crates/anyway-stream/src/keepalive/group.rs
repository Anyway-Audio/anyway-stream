// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Sender reports (RTCP) to a multicast group, when asked for
//! ([`crate::send_session::SendConfig::multicast_reports`]): one about every
//! 5 s to the port after the stream's, on a thread of its own.
//!
//! Off unless asked for, because of what they say. A description with
//! `a=mediaclk:direct=0` gives the relation of the timestamps to PTP
//! exactly; a report says it a second time, and a receiver is to believe the
//! report (RFC 7273 section 5.2). RFC 3550 section 6.4.1 has the report's time in
//! UTC, ST 2110-10 clause 4.15 on the reference clock, and nothing says how
//! one is made from the other: a receiver that reads it the other way is
//! off by the leap seconds, 37 s. AES67-2023 6.3 only recommends reports,
//! and ST 2110-10 6.2 allows them.
//!
//! What is sent is PTP's time in UTC, and the RTP timestamp of that very
//! instant, so that a receiver's sum is the description's.
//!
//! Receivers are not counted: a lone sender's share of the bandwidth does
//! not go by their number (RFC 3550 section 6.3.1). Nothing is read. There
//! is no goodbye (6.3.7 allows that): another sender may have the stream.
//! This crate's receivers never report to a group.

use super::*;
use crate::clock::MediaClock;

/// SSRC; the PTP time and the local time a packet left at; the packets and
/// the bytes of audio sent.
const WORDS: usize = 5;

/// PTP time `ptp_ns` in UTC, as NTP has it, `offset_s` being TAI less UTC.
fn ntp(ptp_ns: i64, offset_s: i16) -> u64 {
    let utc = i128::from(ptp_ns) + (2_208_988_800 - i128::from(offset_s)) * 1_000_000_000;
    // The upper half wraps in 2036, as NTP's.
    ((utc << 32).div_euclid(1_000_000_000)) as u64
}

/// The reports of one leg of a multicast stream, until this is dropped.
/// The sending thread only writes a few atomics.
pub(crate) struct GroupReporter {
    media: Arc<Snapshot<WORDS>>,
    bell: Arc<Bell>,
    thread: Option<JoinHandle<()>>,
    sent: (u32, u32),
}

impl GroupReporter {
    /// Reports on the stream that goes from `interface` `to` a group, as
    /// far as its packets do (`ttl`). `None` for a stream on port 65535,
    /// which has no port after it.
    pub(crate) fn start(
        interface: Ipv4Addr,
        to: SocketAddrV4,
        ttl: u32,
        rate: u32,
    ) -> io::Result<Option<GroupReporter>> {
        let Some(port) = to.port().checked_add(1) else {
            return Ok(None);
        };
        let media = Arc::new(Snapshot::new([0; WORDS]));
        let bell = Arc::new(Bell::default());
        let mut group = Group {
            interface,
            to: SocketAddrV4::new(*to.ip(), port),
            ttl,
            clock: MediaClock {
                sample_rate: rate,
                offset: 0,
            },
            cname: random_cname(),
            socket: None,
            packets: 0,
        };
        let (read, rung) = (media.clone(), bell.clone());
        let thread = std::thread::Builder::new()
            .name("rtcp-group".into())
            .spawn(move || {
                // The first after half the time (RFC 3550 6.2).
                let mut wait = report_interval_ns() / 2;
                while !rung.wait(Duration::from_nanos(wait as u64)) {
                    group.report(read.read(), local_now_ns());
                    wait = report_interval_ns();
                }
            })?;
        Ok(Some(GroupReporter {
            media,
            bell,
            thread: Some(thread),
            sent: (0, 0),
        }))
    }

    /// `packet` left at local time `now`, when PTP had `ptp_ns`.
    pub(crate) fn sent(&mut self, packet: &[u8], now: i64, ptp_ns: i64) {
        let Some(&[a, b, c, d]) = packet.get(8..12).and_then(|ssrc| ssrc.first_chunk()) else {
            return;
        };
        self.sent.0 = self.sent.0.wrapping_add(1);
        self.sent.1 = self.sent.1.wrapping_add((packet.len() - 12) as u32);
        self.media.write([
            u64::from(u32::from_be_bytes([a, b, c, d])),
            ptp_ns as u64,
            now as u64,
            u64::from(self.sent.0),
            u64::from(self.sent.1),
        ]);
    }
}

impl Drop for GroupReporter {
    fn drop(&mut self) {
        self.bell.ring();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The reporting thread's own state.
struct Group {
    interface: Ipv4Addr,
    to: SocketAddrV4,
    ttl: u32,
    clock: MediaClock,
    cname: [u8; 28],
    /// On a port of its own; `None` until it could be opened.
    socket: Option<UdpSocket>,
    /// Packets sent at the last report.
    packets: u64,
}

impl Group {
    /// The report at local time `now`, if anything was sent since the last.
    fn info(
        &self,
        [ssrc, ptp, at, packets, octets]: [u64; WORDS],
        now: i64,
        offset_s: i16,
    ) -> Option<(u32, SenderInfo)> {
        if packets == self.packets {
            return None;
        }
        let ptp_ns = (ptp as i64).saturating_add(now.saturating_sub(at as i64));
        let info = SenderInfo::new(
            ntp(ptp_ns, offset_s),
            self.clock.timestamp_at(ptp_ns),
            packets as u32,
            octets as u32,
        );
        Some((ssrc as u32, info))
    }

    fn report(&mut self, media: [u64; WORDS], now: i64) {
        let Some((ssrc, info)) = self.info(media, now, net::tai_offset().seconds) else {
            return;
        };
        self.packets = media[3];
        if self.socket.is_none() {
            // Marked as the stream is (AES67-2023 6.2).
            self.socket = net::open_sender(self.interface, self.ttl, net::DSCP_MEDIA).ok();
        }
        let Some(socket) = &self.socket else {
            return;
        };
        let mut out = [0u8; MAX_BYTES];
        let length = Outgoing::new(ssrc, &self.cname)
            .sender(&info)
            .write(&mut out);
        if socket.send_to(&out[..length], self.to).is_err() {
            // Opened again for the next one: the address may be new.
            self.socket = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group() -> Group {
        Group {
            interface: Ipv4Addr::LOCALHOST,
            to: SocketAddrV4::new(Ipv4Addr::new(239, 69, 1, 2), 5005),
            ttl: 1,
            clock: MediaClock {
                sample_rate: 48_000,
                offset: 0,
            },
            cname: random_cname(),
            socket: None,
            packets: 0,
        }
    }

    #[test]
    fn the_time_of_a_group_report_is_ptps_in_utc() {
        // RFC 7273 5.2 has the figure: 00:00:00 on 1 January 2013 is
        // 1,356,998,400 s of TAI after PTP's epoch. In UTC that is 35 s less.
        let ntp = ntp(1_356_998_400_500_000_000, 35);
        assert_eq!(ntp >> 32, 1_356_998_400 - 35 + 2_208_988_800);
        assert_eq!(ntp as u32, 1 << 31);
    }

    #[test]
    fn a_group_report_pairs_one_instant_and_needs_new_packets() {
        let mut group = group();
        let ptp = 1_797_000_000_000_000_000i64;
        // 2 s after the last packet left.
        let media = [7, ptp as u64, 1_000, 3, 864];
        let (ssrc, info) = group.info(media, 2_000_001_000, 37).unwrap();
        let later = ptp + 2_000_000_000;
        let want = SenderInfo::new(ntp(later, 37), group.clock.timestamp_at(later), 3, 864);
        assert_eq!(ssrc, 7);
        assert_eq!(info, want);
        // A stream that has stopped is not reported on.
        group.packets = 3;
        assert!(group.info(media, 2_000_001_000, 37).is_none());
    }
}
