// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a link takes from its port. The input is a list of steps, a few
//! bytes each, against two ends of `anyway_link_core::session::Link` that
//! are brought to an up link first, and against what follows an RTP header:
//! `timeline::Timeline`, `repair::Repair` and `history::History`. A step
//! sends, loses, repeats, changes or makes up a datagram, from any of three
//! addresses, or lets time pass. The whole input is also read as one
//! message, with a round trip through `write`, and as RTCP.

#![no_main]

use anyway_link_core::history::{History, COPY_PEAK};
use anyway_link_core::repair::{Came, Pace, Repair};
use anyway_link_core::rtcp;
use anyway_link_core::session::{Link, Takes};
use anyway_link_core::timeline::{Place, Timeline};
use anyway_link_core::wire::{
    classify, Datagram, Description, Format, Message, Pcm, HELLO_BYTES, MAX_BYTES,
};
use anyway_link_core::MS;
use libfuzzer_sys::fuzz_target;
use std::net::SocketAddr;

const PACKET: usize = 60;

struct Steps<'a>(&'a [u8]);

impl Steps<'_> {
    fn byte(&mut self) -> Option<u8> {
        let (first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(*first)
    }

    fn word(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes([self.byte()?, self.byte()?]))
    }
}

struct Net {
    ends: [Link; 2],
    at: [SocketAddr; 2],
    now: i64,
    made_up: u64,
    /// Datagrams under way: to which end, from where.
    air: Vec<(usize, SocketAddr, Vec<u8>)>,
}

fn address(port: u16) -> SocketAddr {
    ([127, 0, 0, 1], port).into()
}

impl Net {
    fn new() -> Net {
        let mut made_up = 0;
        let mut random = || {
            made_up += 1;
            made_up
        };
        let describe = |name| {
            let mut description = Description::new(name);
            description.sends = Some(Format::new(Pcm::L24, 1, 48_000, 48, 97, 7));
            description
        };
        let (a, b) = (address(4000), address(5010));
        let takes = Takes::new(2, 48_000);
        let ends = [
            Link::call(b, describe("A"), takes, &mut random).unwrap(),
            Link::listen(&[a], describe("B"), takes, &mut random).unwrap(),
        ];
        Net {
            ends,
            at: [a, b],
            now: 0,
            made_up: 100,
            air: Vec::new(),
        }
    }

    /// Takes what both ends have to send.
    fn poll(&mut self) {
        let mut out = [0; MAX_BYTES];
        for from in 0..2 {
            let mut random = || {
                self.made_up += 1;
                self.made_up
            };
            self.ends[from].tick(self.now, &mut random);
            let mut sent = 0;
            while let Some((length, to)) = self.ends[from].poll(self.now, &mut out, &mut random) {
                assert!(length <= HELLO_BYTES);
                sent += 1;
                assert!(sent <= 3, "it never has more than this to say at once");
                assert_eq!(classify(&out[..length]), Datagram::Link);
                let to = usize::from(to.port() == 5010);
                self.air.push((to, self.at[from], out[..length].to_vec()));
            }
        }
    }

    fn give(&mut self, to: usize, from: SocketAddr, bytes: &[u8]) {
        let mut random = || {
            self.made_up += 1;
            self.made_up
        };
        let link = &mut self.ends[to];
        let before = link.path();
        link.receive(self.now, from, bytes, &mut random);
        if link.path() != before && link.path().is_some() {
            assert_eq!(
                link.path(),
                Some(from),
                "only to where it was answered from"
            );
        }
    }

    /// Delivers everything, until nothing more is said at this time.
    fn settle(&mut self) {
        for _ in 0..8 {
            self.poll();
            if self.air.is_empty() {
                return;
            }
            for (to, from, bytes) in std::mem::take(&mut self.air) {
                self.give(to, from, &bytes);
            }
            self.now += 20 * MS;
        }
    }
}

/// The parts behind an RTP header, and what is known of them besides.
struct Audio {
    timeline: Timeline,
    repair: Repair,
    history: History,
    newest: u16,
    made: u64,
    copies: u64,
}

impl Audio {
    fn step(&mut self, now: i64, kind: u8, value: u16) {
        match kind {
            // A packet comes, with a header near the newest or anywhere.
            0 | 1 => {
                let sequence = if kind == 0 {
                    self.newest.wrapping_add(value % 9).wrapping_sub(3)
                } else {
                    value
                };
                let stamp = if kind == 0 {
                    u32::from(sequence) * 48
                } else {
                    u32::from(value) * 7
                };
                let number = match self.timeline.place(sequence, stamp) {
                    Place::Begins => {
                        self.repair.reset();
                        0
                    }
                    Place::At(number) => number,
                };
                self.newest = sequence;
                let newest = self.repair.newest();
                let came = self.repair.came(number, now, 40 * MS);
                assert_eq!(came == Came::New, newest.is_none_or(|n| number > n));
                assert_eq!(self.timeline.sequence(number), Some(sequence));
            }
            // Time to play some, and to ask for others.
            2 => {
                let playing = self.repair.newest().map(|n| n + i64::from(value % 64) - 48);
                let before = self.repair.counts();
                self.repair
                    .play(now, playing.filter(|_| value & 0x8000 == 0));
                let after = self.repair.counts();
                assert!(after.unheard - before.unheard <= 256);
                assert!(after.dropouts - before.dropouts <= after.unheard - before.unheard);
            }
            3 => {
                let pace = Pace::new(i64::from(value % 200) * MS, 10 * MS, 50 * MS);
                let mut wanted = [0; 40];
                let due = |number: i64| Some(now + (number + 100) * MS);
                let count = self.repair.ask(now, &pace, due, &mut wanted);
                assert!(wanted[..count].windows(2).all(|pair| pair[0] < pair[1]));
                let newest = self.repair.newest();
                assert!(wanted[..count].iter().all(|n| Some(*n) < newest));
            }
            // The sender's side.
            4 => {
                for _ in 0..value % 40 {
                    let sequence = self.made as u16;
                    self.history
                        .keep(sequence, &sequence.to_be_bytes().repeat(PACKET / 2));
                    self.made += 1;
                }
            }
            5 => self.history.request(now, value),
            6 => self.history.forget_requests(),
            _ => {
                let mut out = [0; PACKET];
                while let Some(length) = self.history.next_copy(now, 40 * MS, &mut out) {
                    assert_eq!(length, PACKET);
                    let sequence = u16::from_be_bytes([out[0], out[1]]);
                    let back = (self.made as u16).wrapping_sub(sequence);
                    assert!((1..=256).contains(&back), "only what it still keeps");
                    self.copies += 1;
                }
                assert!(self.copies <= self.made * u64::from(COPY_PEAK) + 8);
            }
        }
        // The count of missing packets agrees with what may be asked for.
        assert!(self.repair.newest().is_some() || !self.repair.is_missing_any());
    }
}

fuzz_target!(|data: &[u8]| {
    if let Some(message) = Message::read(data) {
        assert_eq!(classify(data), Datagram::Link);
        let mut out = [0; MAX_BYTES];
        let length = message.write(&mut out);
        assert_eq!(Message::read(&out[..length]), Some(message));
    }
    let mut asked = 0;
    rtcp::read_nacks(data, 1, 2, |_| asked += 1);
    assert!(asked <= data.len() / 4 * 17);

    let mut net = Net::new();
    net.settle();
    assert!(
        net.ends.iter().all(|end| end.path().is_some()),
        "an up link"
    );
    let mut audio = Audio {
        timeline: Timeline::new(48),
        repair: Repair::new(256, MS),
        history: History::new(PACKET, 256),
        newest: 0,
        made: 0,
        copies: 0,
    };
    let mut steps = Steps(data);
    while let Some(step) = steps.byte() {
        let Some(value) = steps.word() else {
            return;
        };
        let to = usize::from(value & 1);
        match step % 16 {
            kind @ 0..=7 => audio.step(net.now, kind, value),
            8 => net.now += i64::from(value) * MS / 8,
            9 => net.settle(),
            10 => net.poll(),
            // What is under way is lost, or comes twice and out of order.
            11 => {
                net.air.pop();
            }
            12 => {
                if let Some((to, from, bytes)) = net.air.last().cloned() {
                    net.give(to, from, &bytes);
                }
            }
            // One is changed, and may come from another port.
            13 => {
                if let Some((to, from, mut bytes)) = net.air.pop() {
                    let at = value as usize % bytes.len();
                    bytes[at] ^= (value >> 8) as u8;
                    let from = if value & 2 == 0 { from } else { address(4001) };
                    net.give(to, from, &bytes);
                }
            }
            // The caller moves to another port.
            14 => net.at[0] = address(4000 + value % 3),
            // One is made up, from the input itself.
            _ => {
                let length = steps.0.len().min(usize::from(value >> 8));
                let mut bytes = steps.0[..length].to_vec();
                steps.0 = &steps.0[length..];
                bytes.resize(bytes.len().max(HELLO_BYTES), 0);
                net.give(to, address(4000 + value % 3), &bytes);
            }
        }
    }
});
