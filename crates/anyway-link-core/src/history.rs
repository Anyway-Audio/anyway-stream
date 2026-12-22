// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The packets a sender keeps so that it can send them again, the requests
//! waiting to be answered, and the cap on how much is sent again.
//!
//! A packet asked for again within a round trip of its copy is not sent
//! again: that request left before the copy could arrive. A copy is the same
//! bytes that were sent first. Copies may take a quarter
//! of the stream's own rate, averaged over the time the history covers;
//! past that a request waits, and the oldest waiting are dropped first. And
//! at any moment they go out at no more than twice the stream's rate (beside
//! the stream, so the line sees up to three times), so that a long break is
//! not answered with a burst that causes the next one.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec;

/// Copies may take one part in this many of the stream's own rate.
pub const COPY_SHARE: u64 = 4;
/// The most packets a history holds: a request names them by a 16-bit
/// number, and half of those are enough to tell old from new.
pub const MAX_PACKETS: usize = 32_768;

/// Copies sent for each packet of the stream, at the most.
pub const COPY_PEAK: u32 = 2;
/// Copies that may go at once, after a time without any.
const COPIES_SAVED: u32 = 8;

const NONE: u32 = u32::MAX;

/// See the module's text. All its memory is taken when it is made.
#[derive(Debug)]
pub struct History {
    packet_bytes: usize,
    bytes: Box<[u8]>,
    /// The sequence number each slot holds, or [`NONE`].
    held: Box<[u32]>,
    /// Whether the packet in each slot is waiting to be sent again.
    waiting: Box<[bool]>,
    /// Until when a request for the packet in each slot is passed over.
    answered: Box<[i64]>,
    requests: VecDeque<u16>,
    /// Bytes of copies that may be sent now.
    allowance: u64,
    most: u64,
    /// Copies that may be sent before the stream's next packet.
    turns: u32,
    newest: Option<u16>,
    dropped: u64,
}

impl History {
    /// For packets of `packet_bytes` bytes each, holding the last `packets`
    /// (rounded up to a power of two, at most [`MAX_PACKETS`]).
    pub fn new(packet_bytes: usize, packets: usize) -> History {
        let slots = packets.clamp(1, MAX_PACKETS).next_power_of_two();
        let most = (packet_bytes * slots) as u64 / COPY_SHARE;
        History {
            packet_bytes,
            bytes: vec![0; packet_bytes * slots].into(),
            held: vec![NONE; slots].into(),
            waiting: vec![false; slots].into(),
            answered: vec![i64::MIN; slots].into(),
            requests: VecDeque::with_capacity(slots),
            allowance: most,
            most,
            turns: COPIES_SAVED,
            newest: None,
            dropped: 0,
        }
    }

    /// The memory it holds, in bytes.
    pub fn memory(&self) -> usize {
        self.bytes.len()
            + self.held.len() * size_of::<u32>()
            + self.waiting.len()
            + self.answered.len() * size_of::<i64>()
            + self.requests.capacity() * size_of::<u16>()
    }

    fn slot(&self, sequence: u16) -> usize {
        sequence as usize & (self.held.len() - 1)
    }

    /// Keeps a packet just made. One of another length is not kept.
    pub fn keep(&mut self, sequence: u16, packet: &[u8]) {
        if packet.len() != self.packet_bytes {
            return;
        }
        let slot = self.slot(sequence);
        self.bytes[slot * self.packet_bytes..][..self.packet_bytes].copy_from_slice(packet);
        self.held[slot] = sequence as u32;
        self.waiting[slot] = false;
        self.answered[slot] = i64::MIN;
        self.newest = Some(sequence);
        self.turns = (self.turns + COPY_PEAK).min(COPIES_SAVED);
        self.allowance = (self.allowance + packet.len() as u64 / COPY_SHARE).min(self.most);
    }

    fn holds(&self, sequence: u16) -> bool {
        let recent = self
            .newest
            .is_some_and(|newest| (newest.wrapping_sub(sequence) as usize) < self.held.len());
        recent && self.held[self.slot(sequence)] == sequence as u32
    }

    /// Notes that a packet was asked for. One not held, waiting already, or
    /// answered less than a round trip ago changes nothing.
    pub fn request(&mut self, now_ns: i64, sequence: u16) {
        let slot = self.slot(sequence);
        if !self.holds(sequence) || self.waiting[slot] || now_ns < self.answered[slot] {
            return;
        }
        if self.requests.len() == self.held.len() {
            self.drop_oldest();
        }
        self.waiting[slot] = true;
        self.requests.push_back(sequence);
    }

    fn drop_oldest(&mut self) {
        if let Some(oldest) = self.requests.pop_front() {
            let slot = self.slot(oldest);
            self.waiting[slot] = false;
            self.dropped += 1;
        }
    }

    /// The next packet to send again, copied into `out`: its length. `None`
    /// when nothing is asked for, or a cap is reached; the requests past
    /// the cap are dropped, oldest first, down to what a tenth of the
    /// history can hold.
    pub fn next_copy(&mut self, now_ns: i64, round_trip_ns: i64, out: &mut [u8]) -> Option<usize> {
        while self.turns > 0
            && let Some(&sequence) = self.requests.front()
        {
            let slot = self.slot(sequence);
            if !self.waiting[slot] || !self.holds(sequence) {
                // Overwritten since it was asked for.
                self.requests.pop_front();
                continue;
            }
            if self.allowance < self.packet_bytes as u64 {
                while self.requests.len() > self.held.len() / 10 {
                    self.drop_oldest();
                }
                return None;
            }
            self.allowance -= self.packet_bytes as u64;
            self.turns -= 1;
            self.requests.pop_front();
            self.waiting[slot] = false;
            self.answered[slot] = now_ns + round_trip_ns;
            out[..self.packet_bytes]
                .copy_from_slice(&self.bytes[slot * self.packet_bytes..][..self.packet_bytes]);
            return Some(self.packet_bytes);
        }
        None
    }

    /// Forgets every request: the other end changed, or sending paused.
    pub fn forget_requests(&mut self) {
        self.requests.clear();
        self.waiting.fill(false);
    }

    /// Requests dropped because of the cap.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn packet(n: u16) -> Vec<u8> {
        n.to_be_bytes().repeat(50)
    }

    fn copies(history: &mut History) -> Vec<u16> {
        copies_at(history, 0)
    }

    fn copies_at(history: &mut History, now: i64) -> Vec<u16> {
        let mut out = [0; 200];
        let mut all = Vec::new();
        while let Some(length) = history.next_copy(now, 40, &mut out) {
            assert_eq!(length, 100);
            all.push(u16::from_be_bytes([out[0], out[1]]));
        }
        all
    }

    #[test]
    fn a_kept_packet_is_sent_again_once_for_each_request() {
        let mut history = History::new(100, 1000);
        for n in 65_000..=65_535 {
            history.keep(n, &packet(n));
        }
        for n in 0..100 {
            history.keep(n, &packet(n));
        }
        for n in [65_300, 5, 5, 65_300, 6] {
            history.request(0, n);
        }
        assert_eq!(copies(&mut history), [65_300, 5, 6]);
        // Asked for again before the copy could be there, and after.
        history.request(39, 5);
        assert!(copies_at(&mut history, 39).is_empty());
        history.request(40, 5);
        assert_eq!(copies_at(&mut history, 40), [5]);
    }

    #[test]
    fn a_packet_gone_or_never_sent_is_not() {
        let mut history = History::new(100, 64);
        for n in 0..100 {
            history.keep(n, &packet(n));
        }
        for n in [0, 35, 100, 40_000] {
            history.request(0, n);
        }
        assert!(copies(&mut history).is_empty());
        history.request(0, 40);
        for n in 100..200 {
            history.keep(n, &packet(n));
        }
        assert!(copies(&mut history).is_empty(), "overwritten while waiting");
    }

    #[test]
    fn copies_never_pass_a_quarter_of_the_stream() {
        let mut history = History::new(100, 1000);
        let mut sent = 0;
        let rounds = 100_000u32;
        let mut out = [0; 100];
        for n in 0..rounds {
            history.keep(n as u16, &packet(n as u16));
            // A peer that asks for everything, always.
            for back in 0..50 {
                history.request(n as i64, (n as u16).wrapping_sub(back * 7));
            }
            while history.next_copy(n as i64, 0, &mut out).is_some() {
                sent += 1;
            }
        }
        // The first burst, and a quarter after it.
        assert!(sent <= rounds / 4 + 1024 / 4, "{sent} copies");
        assert!(sent >= rounds / 4 - 10);
        assert!(history.dropped() > 0);
    }

    #[test]
    fn a_long_break_is_answered_at_twice_the_streams_rate_and_no_faster() {
        let mut history = History::new(100, 1000);
        for n in 0..500 {
            history.keep(n, &packet(n));
        }
        for n in 100..250 {
            history.request(0, n);
        }
        let mut sent = copies(&mut history).len();
        assert_eq!(sent, 8);
        for n in 500..600u16 {
            history.keep(n, &packet(n));
            let now = copies(&mut history).len();
            assert!(now <= 2, "{now} after one packet");
            sent += now;
        }
        assert_eq!(sent, 150);
    }

    #[test]
    fn its_memory_is_as_large_as_asked_and_never_grows() {
        // 2 channels, 1 ms packets, 2 s.
        let mut history = History::new(300, 2000);
        let before = history.memory();
        assert!(before < 650 * 1024, "{before}");
        for n in 0..10_000u32 {
            history.keep(n as u16, &[0; 300]);
            for back in 0..100 {
                history.request(n as i64, (n as u16).wrapping_sub(back));
            }
        }
        assert_eq!(history.memory(), before);
    }

    #[test]
    fn a_packet_of_another_length_is_not_kept() {
        let mut history = History::new(100, 64);
        history.keep(1, &[0; 99]);
        history.request(0, 1);
        assert_eq!(history.next_copy(0, 0, &mut [0; 100]), None);
    }
}
