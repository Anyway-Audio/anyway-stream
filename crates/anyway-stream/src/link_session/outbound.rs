// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The sending half of a link: a thread that makes a packet each packet
//! time, keeps it, and sends it while there is someone to send it to.
//!
//! Packets are made and numbered whether or not they are sent, so a link
//! that comes back goes on with the same stream.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyway_link_core::history::History;
use anyway_link_core::wire::{ClockState, Format};
use anyway_link_core::MS;
use anyway_stream_proto::rtp::HEADER_LEN;

use super::inbound::{encoding, OurTime};
use super::LinkClock;
use crate::clock::{ClockModel, MediaClock};
use crate::net;
use crate::send_session::PacketSource;
use crate::sender::Packetizer;

/// A packet this late, or this far ahead, is not sent on time any more: the
/// thread stalled, or the clock stepped.
const LOST_STEP_NS: i64 = 100 * MS;

/// The clock that times this end's audio.
pub(super) struct OwnClock {
    clock: LinkClock,
    /// This machine's own clock, on TAI as the system has it.
    local: ClockModel,
}

impl OwnClock {
    pub fn new(clock: LinkClock) -> OwnClock {
        OwnClock {
            clock,
            local: ClockModel::fixed(net::local_now_ns(), net::system_tai_ns()),
        }
    }

    /// The time audio is stamped with now; `None` until PTP gives one.
    fn model(&self) -> Option<ClockModel> {
        match &self.clock {
            LinkClock::Local => Some(self.local),
            LinkClock::Ptp(ptp) => ptp.clock(),
            LinkClock::Host { clock, .. } => clock.clock(),
        }
    }

    pub fn has_time(&self) -> bool {
        self.model().is_some()
    }

    /// The PTP time here, for common time with the far end.
    pub fn ours(&self) -> Option<OurTime> {
        let traceable = self.state().traceable;
        match &self.clock {
            LinkClock::Local => None,
            _ => self.model().map(|model| OurTime { model, traceable }),
        }
    }

    /// What the far end is told.
    pub fn state(&self) -> ClockState {
        let mut state = ClockState::default();
        match &self.clock {
            LinkClock::Local => {}
            LinkClock::Ptp(ptp) => {
                state.ptp = true;
                state.domain = ptp.domain();
                if let Some(snapshot) = ptp.try_status_snapshot() {
                    state.grandmaster = snapshot.grandmaster.unwrap_or_default().0;
                    state.traceable = snapshot.locked
                        && ptp
                            .try_grandmaster_quality()
                            .flatten()
                            .is_some_and(|quality| quality.signals_traceable());
                }
            }
            LinkClock::Host {
                clock,
                traceable,
                grandmaster,
            } => {
                state.ptp = true;
                state.grandmaster = *grandmaster;
                state.traceable = clock.clock().is_some() && traceable.load(Ordering::Relaxed);
            }
        }
        state
    }
}

struct Kept {
    history: History,
    to: Option<SocketAddr>,
}

/// What the sending thread and the link's own thread share.
pub(super) struct Outbound {
    pub format: Format,
    kept: Mutex<Kept>,
    /// Packets sent, copies included, modulo 2^32: what the far end's count
    /// of arrivals is held against.
    pub sent: AtomicU32,
    pub copies: AtomicU64,
    pub failed: AtomicU64,
    /// The latest a packet was made since this was last taken, in ns.
    late: AtomicU64,
    bytes: AtomicU32,
    timestamp: AtomicU32,
}

fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Outbound {
    pub fn new(format: Format, ceiling_ns: i64) -> Outbound {
        let packets = (ceiling_ns / format.packet_ns()) as usize;
        Outbound {
            format,
            kept: Mutex::new(Kept {
                history: History::new(HEADER_LEN + format.audio_bytes(), packets),
                to: None,
            }),
            sent: AtomicU32::new(0),
            copies: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            late: AtomicU64::new(0),
            bytes: AtomicU32::new(0),
            timestamp: AtomicU32::new(0),
        }
    }

    #[cfg(test)]
    pub fn memory(&self) -> usize {
        recover(&self.kept).history.memory()
    }

    /// Sends to `to` from now on, or to nobody.
    pub fn send_to(&self, to: Option<SocketAddr>) {
        let mut kept = recover(&self.kept);
        if kept.to.is_some() && to.is_none() {
            kept.history.forget_requests();
        }
        kept.to = to;
    }

    pub fn request(&self, now_ns: i64, sequence: u16) {
        let mut kept = recover(&self.kept);
        if kept.to.is_some() {
            kept.history.request(now_ns, sequence);
        }
    }

    /// The latest a packet was made since this was last asked, in ns.
    pub fn take_late_ns(&self) -> i64 {
        self.late.swap(0, Ordering::Relaxed) as i64
    }

    pub fn dropped_requests(&self) -> u64 {
        recover(&self.kept).history.dropped()
    }

    /// The figures of an RTCP sender report.
    pub fn figures(&self) -> (u32, u32, u32) {
        (
            self.timestamp.load(Ordering::Relaxed),
            self.sent.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }

    fn count(&self, result: std::io::Result<usize>) -> bool {
        match result {
            Ok(_) => {
                self.sent.fetch_add(1, Ordering::Relaxed);
                self.bytes
                    .fetch_add(self.format.audio_bytes() as u32, Ordering::Relaxed);
                true
            }
            Err(_) => {
                self.failed.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Sends the copies that were asked for, as many as may go now.
    pub fn send_copies(
        &self,
        now_ns: i64,
        round_trip_ns: i64,
        socket: &UdpSocket,
        buffer: &mut [u8],
    ) {
        loop {
            let (length, to) = {
                let mut kept = recover(&self.kept);
                let Some(to) = kept.to else {
                    return;
                };
                let Some(length) = kept.history.next_copy(now_ns, round_trip_ns, buffer) else {
                    return;
                };
                (length, to)
            };
            if self.count(socket.send_to(&buffer[..length], to)) {
                self.copies.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// The sending thread: runs until `stop`.
    pub fn run(
        &self,
        socket: &UdpSocket,
        clock: &OwnClock,
        source: &mut dyn PacketSource,
        first_sequence: u16,
        stop: &AtomicBool,
    ) {
        let format = &self.format;
        let frames = format.frames as i64;
        let media = MediaClock {
            sample_rate: format.sample_rate,
            offset: 0,
        };
        let mut packetizer = Packetizer::new(
            format.payload_type,
            encoding(format.pcm),
            format.channels as usize,
            format.ssrc,
            first_sequence,
        );
        let mut samples = vec![0f32; frames as usize * format.channels as usize];
        let mut packet = Vec::with_capacity(HEADER_LEN + format.audio_bytes());
        let mut model = None;
        let mut next: Option<i64> = None;
        // When this loop last came round.
        let mut before = net::local_now_ns();
        while !stop.load(Ordering::Relaxed) {
            // Without a time, the last one runs on.
            model = clock.model().or(model);
            let Some(model) = model else {
                std::thread::sleep(Duration::from_millis(20));
                before = net::local_now_ns();
                continue;
            };
            let now = net::local_now_ns();
            let stalled = now - before > LOST_STEP_NS;
            before = now;
            let present = (media.frame(model.ptp_ns(now)).div_euclid(frames) + 1) * frames;
            let mut frame = *next.get_or_insert(present);
            let mut due = model.local_ns(media.ptp_ns(frame + frames));
            if (due - now).abs() > LOST_STEP_NS {
                let packets = (present - frame) / frames;
                if stalled && packets > 0 {
                    // This thread stalled: packets never made, but the
                    // stream goes on in its place.
                    packetizer.skip(packets as u16);
                } else {
                    // The clock stepped: numbers that do not agree with the
                    // timestamps say that the stream begins again.
                    packetizer.skip((packets as u16).wrapping_add(0x4000));
                }
                frame = present;
                due = model.local_ns(media.ptp_ns(frame + frames));
            }
            next = Some(frame + frames);
            net::sleep_until(due);
            let late = (net::local_now_ns() - due).max(0) as u64;
            self.late.fetch_max(late, Ordering::Relaxed);

            source.fill(frame, &model, &media, &mut samples);
            let timestamp = media.timestamp(frame);
            packetizer.packet(timestamp, &samples, &mut packet);
            let sequence = u16::from_be_bytes([packet[2], packet[3]]);
            self.timestamp.store(timestamp, Ordering::Relaxed);
            let to = {
                let mut kept = recover(&self.kept);
                kept.history.keep(sequence, &packet);
                kept.to
            };
            if let Some(to) = to {
                self.count(socket.send_to(&packet, to));
            }
        }
    }
}

/// Shared with the threads of a link.
pub(super) type SharedOutbound = Arc<Outbound>;
