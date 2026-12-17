// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A stream is sent from a real-time thread: once the first packet has
//! gone, `send_next` neither allocates nor frees, whatever it does in the
//! packet: send it, announce the stream again, or look at the clock.
//!
//! The session is on the loopback interface, so that nothing is sent to a
//! real network, and its announcement schedule is run a thousand times as
//! fast: the 1, 2, 4, 8, 16 s of the burst and the 30 s between the
//! announcements after it pass in milliseconds, and about 1.5 s of waiting
//! is more than 70 s of stream time.
//!
//! A stream sent on two legs (SMPTE ST 2022-7) is proved the same way:
//! the second leg is another loopback address on Linux (127.0.0.2), the
//! same one elsewhere, to a group of its own.
//!
//! A session with a clock service is proved in `send_no_alloc_clock.rs`,
//! which needs the `test-hooks` feature.
//!
//! L20 and F32 streams are proved the same way, with a
//! [`SendCountsReader`] polling the counts from another thread all along:
//! the send loop's publication of them allocates nothing either. (The
//! count is per thread: the send loop's thread is the one measured; the
//! poller's reads are atomic loads and an `Arc` clone, allocation-free by
//! inspection.)

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use paradiso::clock::{ClockModel, MediaClock};
use paradiso::net;
use paradiso::proto::pcm::Encoding;
use paradiso::send_session::{
    PacketSource, SecondaryLeg, SendConfig, SendCounts, SendCountsReader, SendSession, Tone,
};

mod common;
use common::counted;

#[global_allocator]
static ALLOCATOR: common::Counting = common::Counting;

#[test]
fn sending_a_stream_allocates_nothing() {
    // The count sees what it should.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (1, 1)
    );

    let mut config = SendConfig::new("no alloc test", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 77));
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session = match SendSession::open(Ipv4Addr::LOCALHOST, config, None, model) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("skipped: no multicast on the loopback interface here: {error}");
            return;
        }
    };
    session.set_time_scale_for_tests(1000);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);

    // Warm-up: the first packet, the first announcement, and the one-time
    // set-up of the sleeps.
    for _ in 0..20 {
        session.send_next(&mut tone);
    }
    let (sent, announced) = (session.sent(), session.announced());
    assert!(announced >= 1, "the stream has been announced");

    // 1,500 packets: 1.5 s of waiting, and 1,500 s of announcement
    // schedule at a thousandfold speed.
    let (allocations, frees) = counted(|| {
        for _ in 0..1_500 {
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.resynced);
        }
    });
    let packets = session.sent() - sent;
    let announcements = session.announced() - announced;
    eprintln!(
        "{packets} packets, {announcements} announcements: {allocations} allocations, {frees} frees"
    );
    assert!(packets >= 1_400, "{packets} packets");
    // Many announcements, the burst's among them: 5 in the burst's 31 s
    // and one every 30 s after, so more than two dozen in 1,500 s.
    assert!(announcements >= 25, "{announcements} announcements");
    assert_eq!((allocations, frees), (0, 0));
}

#[test]
fn sending_a_stream_on_two_legs_allocates_nothing() {
    let mut config = SendConfig::new("no alloc two legs", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 253, 20));
    let mut secondary = SecondaryLeg::new(if cfg!(target_os = "linux") {
        Ipv4Addr::new(127, 0, 0, 2)
    } else {
        Ipv4Addr::LOCALHOST
    });
    secondary.destination = Some(Ipv4Addr::new(239, 69, 253, 21));
    config.secondary = Some(secondary);
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session = match SendSession::open(Ipv4Addr::LOCALHOST, config, None, model) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("skipped: no multicast on the loopback interface here: {error}");
            return;
        }
    };
    assert_eq!(session.leg_count(), 2);
    session.set_time_scale_for_tests(1000);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    for _ in 0..20 {
        session.send_next(&mut tone);
    }
    let (sent, announced) = (session.sent(), session.announced());
    let (allocations, frees) = counted(|| {
        for _ in 0..1_500 {
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.resynced);
        }
    });
    let packets = session.sent() - sent;
    let announcements = session.announced() - announced;
    eprintln!(
        "two legs: {packets} packets ({} and {} on the legs), {announcements} announcements: \
         {allocations} allocations, {frees} frees",
        session.leg_sent(0),
        session.leg_sent(1)
    );
    assert!(packets >= 1_400, "{packets} packets");
    assert_eq!(session.leg_sent(0), session.leg_sent(1));
    assert_eq!(session.leg_sent(0), session.sent());
    assert!(announcements >= 25, "{announcements} announcements");
    assert_eq!((allocations, frees), (0, 0));
}

/// A tone with, in every packet, one NaN and one subnormal sample: two
/// samples an F32 stream writes as zero and counts. Counts its fills: each
/// is one packet encoded, whether or not it then left.
struct Spoiled(Tone, u64);

impl PacketSource for Spoiled {
    fn fill(&mut self, frame: i64, model: &ClockModel, media: &MediaClock, s: &mut [f32]) -> i64 {
        self.1 += 1;
        let first = self.0.fill(frame, model, media, s);
        s[0] = f32::NAN;
        s[1] = f32::from_bits(1);
        first
    }
}

#[test]
fn sending_l20_and_f32_allocates_nothing_with_a_counts_reader_polling() {
    for (encoding, group) in [(Encoding::L20, 78), (Encoding::F32, 79)] {
        let mut config = SendConfig::new("no alloc encodings", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 250, group));
        config.encoding = encoding;
        let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
        let mut session = match SendSession::open(Ipv4Addr::LOCALHOST, config, None, model) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("skipped: no multicast on the loopback interface here: {error}");
                return;
            }
        };
        session.set_time_scale_for_tests(1000);
        let mut source = Spoiled(Tone::new(1000.0, -20.0, 48_000, 2), 0);
        for _ in 0..20 {
            session.send_next(&mut source);
        }
        // Spoiled samples per packet: two in F32 (one of each kind), none
        // in L20 (a NaN encodes as 0, a subnormal as 0, uncounted).
        let per_packet = u64::from(encoding == Encoding::F32);

        // A reader polling on its own thread all along, and readers made
        // and dropped there: each set it reads is one packet time's.
        let reader = session.counts_reader();
        let stop = Arc::new(AtomicBool::new(false));
        let poller = {
            let stop = stop.clone();
            std::thread::spawn(move || poll(reader, &stop, per_packet))
        };
        let (allocations, frees) = counted(|| {
            for _ in 0..1_500 {
                let sent = session.send_next(&mut source);
                assert!(!sent.failed && !sent.resynced);
            }
        });
        stop.store(true, Ordering::Relaxed);
        let (reads, last) = poller.join().unwrap();
        let now = session.counts_reader().read();
        eprintln!(
            "{encoding:?}: {} packets, {reads} reads of the counts: {allocations} allocations, \
             {frees} frees",
            now.packets
        );
        assert_eq!(now, session.counts());
        assert_eq!(now.packets, session.sent());
        assert_eq!(
            (now.non_finite, now.subnormal),
            (session.non_finite(), session.subnormal())
        );
        // Counted at encoding: per packet encoded (each fill), which is at
        // least the packets sent (a packet held for a sleep is encoded and
        // not sent).
        assert_eq!(now.non_finite, per_packet * source.1);
        assert_eq!(now.subnormal, per_packet * source.1);
        assert!(source.1 >= now.packets);
        assert_eq!(now.copy_packets, 0);
        assert!(last.packets <= now.packets);
        assert!(reads > 0, "the reader read");
        assert_eq!((allocations, frees), (0, 0));
    }
}

/// Reads the counts until told to stop, checking each set is consistent
/// (every packet encoded carries `per_packet` of each kind, and every
/// packet sent was encoded, so a set from one packet time has one count
/// equal to the other and no fewer than `per_packet` a packet sent) and
/// that they never go back. Returns the reads and the last set.
fn poll(reader: SendCountsReader, stop: &AtomicBool, per_packet: u64) -> (u64, SendCounts) {
    let (mut reads, mut last) = (0u64, SendCounts::default());
    while !stop.load(Ordering::Relaxed) {
        let counts = if reads % 2 == 0 {
            match reader.try_read() {
                Some(counts) => counts,
                None => continue,
            }
        } else {
            reader.clone().read()
        };
        assert_eq!(counts.non_finite, counts.subnormal, "{counts:?}");
        assert!(
            counts.non_finite >= per_packet * counts.packets,
            "{counts:?}"
        );
        assert!(counts.packets >= last.packets, "{counts:?} after {last:?}");
        (reads, last) = (reads + 1, counts);
        std::thread::yield_now();
    }
    (reads, last)
}
