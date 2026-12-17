// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The bridge at rates other than 48 kHz, bit for bit, on loopback: a
//! bridge started on 127.0.0.1 over the fake card (feature
//! `test-support`), its card at 44.1, 96 and 192 kHz. Its sends carry what
//! the card plays, every sample as played; a stream sent to it at the
//! card's rate lands on the card's inputs, every sample as sent. No PTP is
//! served (the card follows this machine's clock, or the stream's own),
//! and nothing leaves loopback.
//!
//! The interface is the one `PARADISO_TEST_INTERFACE` names, as the
//! library's own socket tests take it; else loopback.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use paradiso::clock::{ClockModel, MediaClock};
use paradiso::net::{self, local_now_ns};
use paradiso::send_session::{PacketSource, SendConfig, SendSession};
use paradiso_card_bridge::fake::FakeHost;
use paradiso_card_bridge::{
    BridgeConfig, Capacity, CardFormat, ClockPolicy, FeedSpec, FeedState, Owned, SendSpec, Silence,
};

/// The rates tried, each with a multicast group of its own so that the
/// tests may run at once.
const RATES: [(u32, u8); 3] = [(44_100, 1), (96_000, 2), (192_000, 3)];

fn interface() -> Ipv4Addr {
    match std::env::var("PARADISO_TEST_INTERFACE") {
        Ok(text) => text.parse().unwrap_or_else(|_| {
            panic!("PARADISO_TEST_INTERFACE must be an IPv4 address, not {text:?}")
        }),
        Err(_) => Ipv4Addr::LOCALHOST,
    }
}

/// The L24 sample frame `frame`'s channel `channel` carries: a whole
/// number of L24 steps (so it goes through L24 unchanged), never zero, and
/// unlike its neighbours, repeating every 2^21 frames.
fn value(frame: u64, channel: usize) -> f32 {
    let step = ((frame * 2 + channel as u64) % (1 << 22)) as i32 + 1;
    step as f32 / 8_388_608.0
}

/// The frame (modulo 2^21) whose channel 0 is `sample`.
fn frame_of(sample: f32) -> u64 {
    let step = (sample * 8_388_608.0) as i64;
    ((step - 1) / 2) as u64
}

/// Waits until `done`, for up to `seconds`.
fn wait_until(what: &str, seconds: u64, mut done: impl FnMut() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < give_up, "waited {seconds} s for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Reads packets from `socket` as fast as they come, handing each to
/// `done`, until it says so, for up to `seconds`. No sleep between reads:
/// the read itself waits (up to the socket's timeout) when nothing has
/// come. A reader that slept after each packet would read fewer packets
/// a second than the bridge sends at high packet rates (about 460 against
/// 1,000 or 4,000, measured with a 2 ms sleep on Linux), and the socket's
/// buffer would fill and drop them: on Windows, where its megabyte holds
/// more packets, the reader then saw gaps in every packet or never got
/// past the settling silence in 10 s.
fn read_until(
    socket: &UdpSocket,
    what: &str,
    seconds: u64,
    mut done: impl FnMut((u16, u32, Vec<f32>)) -> bool,
) {
    let give_up = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(packet) = read_packet(socket) {
            if done(packet) {
                return;
            }
        }
        assert!(Instant::now() < give_up, "waited {seconds} s for {what}");
    }
}

/// A port no socket on the interface has now.
fn free_port(interface: Ipv4Addr) -> u16 {
    UdpSocket::bind((interface, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One RTP packet of two channels of L24: (sequence, timestamp, samples).
fn read_packet(socket: &UdpSocket) -> Option<(u16, u32, Vec<f32>)> {
    let mut buf = [0u8; 1500];
    match socket.recv(&mut buf) {
        Ok(n) => {
            assert!(n > 12, "{n} bytes");
            assert_eq!(buf[0], 0x80, "RTP 2, no padding, extension or CSRC");
            let sequence = u16::from_be_bytes([buf[2], buf[3]]);
            let timestamp = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
            let samples = buf[12..n]
                .as_chunks::<3>()
                .0
                .iter()
                .map(|b| {
                    let step = i32::from_be_bytes([b[0], b[1], b[2], 0]) >> 8;
                    step as f32 / 8_388_608.0
                })
                .collect();
            Some((sequence, timestamp, samples))
        }
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
        Err(e) => panic!("{e}"),
    }
}

/// The bridge on the fake card at `rate`, sending outputs 1-2 as played:
/// once the card has settled, every packet carries the card's frames, one
/// for one, at the card's rate and in its packets, unchanged.
fn a_send_carries_the_cards_outputs_bit_for_bit(rate: u32, packet_time_us: u32, group: u8) {
    let lo = interface();
    let group = Ipv4Addr::new(239, 69, 210, group);
    let socket = net::open_receiver(group, 0, lo, true).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let port = socket.local_addr().unwrap().port();

    let (host, card) = FakeHost::new();
    card.play_outputs(value);
    let mut owned = Owned::new(host);
    owned.set_channels(2, 2).unwrap();
    let mut config = BridgeConfig::new(lo, ClockPolicy::Mac, Capacity::new(1, 1).unwrap());
    config.rate = rate;
    config.packet_time_us = packet_time_us;
    let format = CardFormat::new(rate, packet_time_us).unwrap();
    let bridge = owned.start(config).unwrap();
    assert_eq!(bridge.format(), format);
    assert_eq!(card.rate(), rate, "the card was asked for the rate");

    let mut spec = SendSpec::new(format!("Rate check {rate}"), vec![0, 1]);
    spec.destination = Some(group);
    spec.port = port;
    let send = bridge.add_send(spec).unwrap();
    let described = bridge
        .send_description(send)
        .expect("the send's description");
    assert_eq!(described.sample_rate, rate);
    assert_eq!(described.frames_per_packet, format.packet_frames());

    // Silence while the card settles on the clock (a second or so), then
    // the card's audio.
    let mut heard = None;
    read_until(&socket, "the card's audio in a packet", 10, |packet| {
        heard = Some(packet).filter(|(_, _, samples)| samples[0] != 0.0);
        heard.is_some()
    });
    let (first_sequence, first_stamp, samples) = heard.unwrap();
    // Card frame = timestamp + this, for every packet (modulo 2^21).
    let card_less_stamp = frame_of(samples[0]).wrapping_sub(first_stamp as u64) % (1 << 21);
    let packet = format.packet_frames() as usize;
    // (sequence, timestamp, samples). Loopback may still drop a packet
    // while this test is slow to read (a debug build, other tests at
    // once): each
    // packet received is checked whole, and packets one after another are
    // stamped a packet apart.
    let mut packets = vec![(first_sequence, first_stamp, samples)];
    read_until(&socket, "300 packets of the card's audio", 10, |next| {
        packets.push(next);
        packets.len() >= 300
    });
    for (_, stamp, samples) in &packets {
        assert_eq!(samples.len(), packet * 2, "{rate} Hz: a packet's frames");
        let first = (*stamp as u64).wrapping_add(card_less_stamp) % (1 << 21);
        for (i, pair) in samples.as_chunks::<2>().0.iter().enumerate() {
            for (channel, sample) in pair.iter().enumerate() {
                assert_eq!(
                    *sample,
                    value(first + i as u64, channel),
                    "{rate} Hz: frame {i} of the packet stamped {stamp}, channel {channel}"
                );
            }
        }
    }
    let mut consecutive = 0;
    for pair in packets.windows(2) {
        let ahead = pair[1].0.wrapping_sub(pair[0].0) as u32;
        assert!(ahead >= 1, "{rate} Hz: packets in order");
        assert_eq!(
            pair[1].1.wrapping_sub(pair[0].1),
            ahead * packet as u32,
            "{rate} Hz: stamped a packet apart"
        );
        consecutive += (ahead == 1) as u32;
    }
    assert!(
        consecutive >= 250,
        "{consecutive} of 299 packets one after another"
    );
    let state = bridge.state();
    let (_, sent) = state.sends.iter().find(|(id, _)| *id == send).unwrap();
    assert!(sent.packets >= 300, "{sent:?}");
    assert_eq!(bridge.stop(), Ok(()));
}

#[test]
fn a_send_at_44_1_khz_carries_the_cards_outputs_bit_for_bit() {
    a_send_carries_the_cards_outputs_bit_for_bit(RATES[0].0, 1000, RATES[0].1);
}

#[test]
fn a_send_at_96_khz_carries_the_cards_outputs_bit_for_bit() {
    a_send_carries_the_cards_outputs_bit_for_bit(RATES[1].0, 1000, RATES[1].1);
}

#[test]
fn a_send_at_192_khz_carries_the_cards_outputs_bit_for_bit() {
    a_send_carries_the_cards_outputs_bit_for_bit(RATES[2].0, 1000, RATES[2].1);
}

#[test]
fn a_send_at_88_2_khz_carries_the_cards_outputs_bit_for_bit() {
    a_send_carries_the_cards_outputs_bit_for_bit(88_200, 1000, 5);
}

#[test]
fn a_send_at_176_4_khz_carries_the_cards_outputs_bit_for_bit() {
    a_send_carries_the_cards_outputs_bit_for_bit(176_400, 1000, 6);
}

#[test]
fn a_send_at_96_khz_in_250_us_packets_carries_the_cards_outputs_bit_for_bit() {
    a_send_carries_the_cards_outputs_bit_for_bit(96_000, 250, 4);
}

/// A stream sent on loopback at the card's rate, frame `f` carrying
/// [`value`] of `f`.
struct Numbered;

impl PacketSource for Numbered {
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        for (i, pair) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            for (channel, sample) in pair.iter_mut().enumerate() {
                *sample = value((frame + i as i64) as u64, channel);
            }
        }
        frame
    }
}

/// A stream at `rate` sent on loopback (timed by this machine's clock),
/// received by the bridge on the fake card at `rate`, the card following
/// the stream's own clock: once it has settled, the card's inputs are the
/// stream's frames, one for one, unchanged.
fn a_stream_lands_on_the_cards_inputs_bit_for_bit(rate: u32, lead_ms: u32, group: u8) {
    let lo = interface();
    let group = Ipv4Addr::new(239, 69, 211, group);
    let mut config = SendConfig::new(format!("Rate source {rate}"), 2);
    config.destination = Some(group);
    config.port = free_port(lo);
    config.sample_rate = rate;
    config.frames_per_packet = CardFormat::new(rate, 1000).unwrap().packet_frames();
    let mut session = SendSession::open(
        lo,
        config,
        None,
        ClockModel::fixed(local_now_ns(), net::system_tai_ns()),
    )
    .unwrap();
    let stream = session.stream().clone();
    let sending = Arc::new(AtomicBool::new(true));
    let sender = std::thread::spawn({
        let sending = sending.clone();
        move || {
            while sending.load(Ordering::Relaxed) {
                session.send_next(&mut Numbered);
            }
            session.withdraw();
        }
    });

    let (host, card) = FakeHost::new();
    // The fake card's lead is 3 ms (its default) or `lead_ms`.
    if lead_ms != 3 {
        card.set_timing(rate * lead_ms / 1000, rate / 1000);
    }
    let mut owned = Owned::new(host);
    owned.set_channels(2, 2).unwrap();
    let mut bridge_config =
        BridgeConfig::new(lo, ClockPolicy::StreamClock, Capacity::new(1, 0).unwrap());
    bridge_config.rate = rate;
    let bridge = owned.start(bridge_config).unwrap();
    let mut spec = FeedSpec::new(format!("Rate source {rate}"), vec![Some(0), Some(1)]);
    spec.description = Some(stream);
    bridge.add_feed(spec).unwrap();

    // Writes of the stream's audio: (card frame, samples), in order.
    let mut heard: Vec<(u64, Vec<f32>)> = Vec::new();
    let mut frames = 0;
    wait_until("a second of the stream on the card's inputs", 30, || {
        for (frame, samples) in card.written_inputs() {
            if heard.is_empty() && samples.iter().all(|s| *s == 0.0) {
                continue;
            }
            frames += samples.len() / 2;
            heard.push((frame, samples));
        }
        frames >= rate as usize
    });
    sending.store(false, Ordering::Relaxed);
    sender.join().unwrap();
    assert_eq!(bridge.stop(), Ok(()));

    // The first write with sound begins with silence up to the stream's
    // first frame, at most: from the first sound on, every frame.
    let (first_frame, first) = &heard[0];
    let start = first
        .as_chunks::<2>()
        .0
        .iter()
        .position(|pair| pair[0] != 0.0)
        .unwrap();
    let media_less_card =
        frame_of(first[2 * start]).wrapping_sub(first_frame + start as u64) % (1 << 21);
    let mut next = None;
    let mut checked = 0;
    for (frame, samples) in &heard {
        if let Some(next) = next {
            assert_eq!(*frame, next, "{rate} Hz: writes follow one another");
        }
        next = Some(frame + samples.len() as u64 / 2);
        for (i, pair) in samples.as_chunks::<2>().0.iter().enumerate() {
            let card_frame = frame + i as u64;
            if card_frame < first_frame + start as u64 {
                continue;
            }
            let media = card_frame.wrapping_add(media_less_card) % (1 << 21);
            for (channel, sample) in pair.iter().enumerate() {
                assert_eq!(
                    *sample,
                    value(media, channel),
                    "{rate} Hz: card frame {card_frame}, channel {channel}"
                );
            }
            checked += 1;
        }
    }
    assert!(checked >= rate as usize - 2_000, "{checked} frames checked");
}

#[test]
fn a_stream_at_44_1_khz_lands_on_the_cards_inputs_bit_for_bit() {
    a_stream_lands_on_the_cards_inputs_bit_for_bit(RATES[0].0, 50, RATES[0].1);
}

#[test]
fn a_stream_at_96_khz_lands_on_the_cards_inputs_bit_for_bit() {
    a_stream_lands_on_the_cards_inputs_bit_for_bit(RATES[1].0, 50, RATES[1].1);
}

#[test]
fn a_stream_at_192_khz_lands_on_the_cards_inputs_bit_for_bit() {
    a_stream_lands_on_the_cards_inputs_bit_for_bit(RATES[2].0, 50, RATES[2].1);
}

#[test]
fn a_stream_at_48_khz_lands_on_the_cards_inputs_bit_for_bit() {
    a_stream_lands_on_the_cards_inputs_bit_for_bit(48_000, 50, 4);
}

// The fake card's own 3 ms lead, at 48 kHz (the control) and 192 kHz. Run
// alone, each passes (three runs each, 2026-12-17). Run beside the rest of
// this file, every rate failed alike, 48 kHz included (4 runs in 6), with
// a hole in the inputs: a debug build under load is now and then later to
// a pass than 3 ms. So the 50 ms lead above hides load, not a rate.
#[test]
#[ignore = "timing: run alone (--ignored --test-threads 1); beside the other tests a debug build misses a 3 ms lead at any rate"]
fn a_stream_at_48_khz_lands_bit_for_bit_with_the_cards_own_3_ms_lead() {
    a_stream_lands_on_the_cards_inputs_bit_for_bit(48_000, 3, 5);
}

#[test]
#[ignore = "timing: run alone (--ignored --test-threads 1); beside the other tests a debug build misses a 3 ms lead at any rate"]
fn a_stream_at_192_khz_lands_bit_for_bit_with_the_cards_own_3_ms_lead() {
    a_stream_lands_on_the_cards_inputs_bit_for_bit(192_000, 3, 8);
}

/// A stream at 48 kHz on a bridge whose card runs at 96 kHz: not heard,
/// and the feed's state says why, with both rates.
#[test]
fn a_stream_at_another_rate_than_the_cards_is_silent_with_both_rates() {
    let lo = interface();
    let mut config = SendConfig::new("Rate mismatch", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 211, 9));
    config.port = free_port(lo);
    let mut session = SendSession::open(
        lo,
        config,
        None,
        ClockModel::fixed(local_now_ns(), net::system_tai_ns()),
    )
    .unwrap();
    let stream = session.stream().clone();
    let sending = Arc::new(AtomicBool::new(true));
    let sender = std::thread::spawn({
        let sending = sending.clone();
        move || {
            while sending.load(Ordering::Relaxed) {
                session.send_next(&mut Numbered);
            }
            session.withdraw();
        }
    });
    let (host, _card) = FakeHost::new();
    let mut owned = Owned::new(host);
    owned.set_channels(2, 2).unwrap();
    let mut bridge_config =
        BridgeConfig::new(lo, ClockPolicy::StreamClock, Capacity::new(1, 0).unwrap());
    bridge_config.rate = 96_000;
    let bridge = owned.start(bridge_config).unwrap();
    let mut spec = FeedSpec::new("Rate mismatch", vec![Some(0), Some(1)]);
    spec.description = Some(stream);
    bridge.add_feed(spec).unwrap();
    let mut seen = None;
    wait_until("the feed to be silent for its rate", 10, || {
        seen = bridge.state().feeds.first().map(|(_, state)| state.clone());
        matches!(seen, Some(FeedState::Silent(Silence::Rate { .. })))
    });
    let Some(FeedState::Silent(Silence::Rate { rate, card, .. })) = seen else {
        unreachable!()
    };
    assert_eq!((rate, card), (48_000, 96_000));
    sending.store(false, Ordering::Relaxed);
    sender.join().unwrap();
    assert_eq!(bridge.stop(), Ok(()));
}
