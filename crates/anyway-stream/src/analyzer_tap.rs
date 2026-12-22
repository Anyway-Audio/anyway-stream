// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The stream analyzer's tap on a receive session: how a tap asked for
//! on any thread ([`crate::receive_session::ReceiveSession::analyzer_tap`])
//! reaches the thread that reads the sockets, and the record that
//! thread writes of each packet.
//!
//! The receiving thread never waits for it: with no tap asked for, a
//! packet costs one load of an atomic; taking a new tap is a `try_lock`
//! that is tried again at the next packet if it fails; writing a record
//! is the tap's own lock-free push. Nothing is allocated or freed there:
//! a tap that is replaced goes back to the asking side to be dropped.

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
    /// asked for and the datagram is an RTP packet. `ptp_ns` is its
    /// arrival on PTP time, when the session has that.
    pub(crate) fn packet(
        &mut self,
        datagram: &[u8],
        leg: usize,
        hash: bool,
        received: &Received,
        ptp_ns: Option<i64>,
    ) {
        if self.offer.waiting.load(Ordering::Acquire) {
            if let Ok(mut slot) = self.offer.slot.try_lock() {
                // The tap in use goes back to be dropped by the next
                // call of `offer`, or with the session.
                std::mem::swap(&mut *slot, &mut self.writer);
                self.offer.waiting.store(false, Ordering::Release);
            }
        }
        let Some(writer) = &self.writer else {
            return;
        };
        let Ok(packet) = RtpPacket::parse(datagram) else {
            return;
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
    }
}
