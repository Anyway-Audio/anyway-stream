// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The stream analyzer's tap on a receive session: how a tap asked for
//! on any thread ([`crate::receive_session::ReceiveSession::analyzer_tap`])
//! reaches the thread that reads the sockets, and the record that
//! thread writes of each packet.
//!
//! The receiving thread never waits for it: with no tap asked for, a
//! packet costs one load of an atomic; taking a new tap is a `try_lock`
//! that is tried again at the next packet if it fails. With a tap that
//! is read, a packet costs: a second read of the RTP header (the
//! session reads it again for itself), the tap's own lock-free push of
//! 8 stores, and, on a session of two or more legs only, a hash of the
//! whole payload (FNV-1a, a byte at a time). Measured by
//! `what_a_record_costs` below: the figures are in its comment. When
//! the reader was dropped, a packet costs one load more and no record
//! is made. Nothing is allocated or freed there: a tap that is replaced
//! or whose reader is gone goes back to the asking side to be dropped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyway_analyzer::live::{self, Record, Stamp, TapReader, TapWriter};
use anyway_stream_proto::rtp::RtpPacket;

use crate::net::Received;

/// Where a tap waits for the receiving thread.
#[derive(Default)]
pub(crate) struct Offer {
    /// A tap is waiting in `slot`.
    waiting: AtomicBool,
    slot: Mutex<Option<TapWriter>>,
}

impl Offer {
    /// Makes a tap of `records` records and leaves its writing end for
    /// the receiving thread; the tap it replaces, or one left earlier
    /// and never taken, is dropped here.
    pub(crate) fn offer(&self, records: usize) -> TapReader {
        let (writer, reader) = live::tap(records);
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let earlier = slot.replace(writer);
        self.waiting.store(true, Ordering::Release);
        drop(slot);
        drop(earlier);
        reader
    }
}

/// The receiving thread's side: the tap it writes to, if any.
pub(crate) struct Taken {
    offer: Arc<Offer>,
    writer: Option<TapWriter>,
}

impl Taken {
    pub(crate) fn new(offer: Arc<Offer>) -> Taken {
        Taken {
            offer,
            writer: None,
        }
    }

    /// Writes the record of one datagram read on `leg`, if a tap was
    /// asked for, its reader is still there and the datagram is an RTP
    /// packet. `ptp_ns` is its arrival on PTP time, when the session
    /// has that. Returns whether a record was made (written, or dropped
    /// by a full tap and counted).
    pub(crate) fn packet(
        &mut self,
        datagram: &[u8],
        leg: usize,
        hash: bool,
        received: &Received,
        ptp_ns: Option<i64>,
    ) -> bool {
        if self.offer.waiting.load(Ordering::Acquire) {
            if let Ok(mut slot) = self.offer.slot.try_lock() {
                // The tap in use goes back to be dropped by the next
                // call of `offer`, or with the session.
                std::mem::swap(&mut *slot, &mut self.writer);
                self.offer.waiting.store(false, Ordering::Release);
            }
        }
        let Some(writer) = &self.writer else {
            return false;
        };
        // Nobody will read it: no record is made. The writer stays
        // here (dropping it would free the ring on this thread) until
        // the next tap is taken or the session ends.
        if writer.reader_gone() {
            return false;
        }
        let Ok(packet) = RtpPacket::parse(datagram) else {
            return false;
        };
        writer.push(&Record {
            arrival_ns: ptp_ns.unwrap_or(received.arrival_ns),
            stamp: if received.hardware_ns.is_some() {
                Stamp::Hardware
            } else if received.kernel_stamped {
                Stamp::Kernel
            } else {
                Stamp::User
            },
            leg: leg.min(usize::from(u8::MAX)) as u8,
            sequence: packet.header.sequence,
            timestamp: packet.header.timestamp,
            ssrc: packet.header.ssrc,
            payload_type: packet.header.payload_type,
            marker: packet.header.marker,
            payload_len: packet.payload.len().min(usize::from(u16::MAX)) as u16,
            payload_hash: if hash {
                live::payload_hash(packet.payload)
            } else {
                0
            },
            dscp: None,
            ttl: None,
            on_ptp: ptp_ns.is_some(),
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp(sequence: u16, payload: usize) -> Vec<u8> {
        let mut packet = vec![0u8; 12 + payload];
        packet[0] = 0x80;
        packet[1] = 97;
        packet[2..4].copy_from_slice(&sequence.to_be_bytes());
        for (n, byte) in packet[12..].iter_mut().enumerate() {
            *byte = n as u8;
        }
        packet
    }

    fn received(length: usize) -> Received {
        Received {
            length,
            arrival_ns: 5,
            kernel_stamped: true,
            hardware_ns: None,
        }
    }

    #[test]
    fn a_reader_that_is_dropped_stops_the_records() {
        let offer = Arc::new(Offer::default());
        let mut taken = Taken::new(offer.clone());
        let packet = rtp(1, 288);
        let got = received(packet.len());
        // No tap asked for.
        assert!(!taken.packet(&packet, 0, false, &got, None));
        let mut reader = offer.offer(8);
        assert!(taken.packet(&packet, 0, false, &got, None));
        assert!(!taken.packet(&[0u8; 4], 0, false, &got, None));
        assert_eq!(reader.pop().map(|r| r.sequence), Some(1));
        // A full tap still makes the record, and counts it.
        for _ in 0..9 {
            assert!(taken.packet(&packet, 0, false, &got, None));
        }
        assert_eq!(reader.take_missed(), 1);
        drop(reader);
        assert!(!taken.packet(&packet, 0, true, &got, None));
        assert!(!taken.packet(&packet, 1, true, &got, None));
        // A tap asked for after is written to.
        let mut reader = offer.offer(8);
        assert!(taken.packet(&packet, 1, true, &got, Some(77)));
        let record = reader.pop().unwrap();
        assert_eq!(
            (record.leg, record.arrival_ns, record.on_ptp),
            (1, 77, true)
        );
        assert_eq!(record.payload_hash, live::payload_hash(&packet[12..]));
    }

    /// What a record costs the receiving thread, a packet. Run with
    /// `cargo test --release -p anyway-stream --features analyzer
    /// what_a_record_costs -- --ignored --nocapture` on a quiet machine.
    ///
    /// On an x86-64 desktop busy with other work (2026-12-22): one leg,
    /// 25 ns with 288 bytes of payload and 36 ns with 1440; two legs
    /// (the payload is hashed), 406 ns with 288 bytes and 1834 ns with
    /// 1440; 3 to 7 ns once the reader is gone.
    #[test]
    #[ignore = "a measurement: prints figures, holds nothing"]
    fn what_a_record_costs() {
        const ROUNDS: u32 = 2_000_000;
        for (payload, legs) in [(288usize, 1), (288, 2), (1440, 1), (1440, 2)] {
            let offer = Arc::new(Offer::default());
            let mut taken = Taken::new(offer.clone());
            let mut reader = offer.offer(4096);
            let packet = rtp(1, payload);
            let got = received(packet.len());
            let began = std::time::Instant::now();
            for n in 0..ROUNDS {
                std::hint::black_box(taken.packet(
                    std::hint::black_box(&packet),
                    0,
                    legs > 1,
                    &got,
                    None,
                ));
                if n % 2048 == 0 {
                    while reader.pop().is_some() {}
                }
            }
            let with_reader = began.elapsed().as_nanos() as f64 / f64::from(ROUNDS);
            drop(reader);
            let began = std::time::Instant::now();
            for _ in 0..ROUNDS {
                std::hint::black_box(taken.packet(
                    std::hint::black_box(&packet),
                    0,
                    legs > 1,
                    &got,
                    None,
                ));
            }
            let gone = began.elapsed().as_nanos() as f64 / f64::from(ROUNDS);
            println!(
                "{payload} bytes of payload, {legs} leg(s): {with_reader:.0} ns a packet with a reader, {gone:.1} ns once it is gone"
            );
        }
    }
}
