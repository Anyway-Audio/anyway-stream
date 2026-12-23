// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The bridge at rates other than 48 kHz, bit for bit, on loopback: a
//! bridge started on 127.0.0.1 over the fake card (feature
//! `test-support`), its card at 44.1, 96 and 192 kHz. Its sends carry what
//! the card plays, every sample as played; a stream sent to it at the
//! card's rate lands on the card's inputs, every sample as sent. No PTP is
//! served (the card follows this machine's clock, or the stream's own),
//! and nothing leaves loopback. The tests of match (`RateMismatch::Match`),
//! at the end, run in memory instead.
//!
//! The interface is the one `ANYWAY_STREAM_TEST_INTERFACE` names, as the
//! library's own socket tests take it; else loopback.

#[path = "../src/env_alias.rs"]
mod env_alias;
// A copy of `anyway_stream::judged`, which is there with the feature
// `test-hooks` only: these tests run without.
#[allow(dead_code)]
#[path = "support/judged.rs"]
mod judged;

use std::cell::RefCell;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_card_bridge::fake::{FakeCardHandle, FakeHost, FakeNet};
use anyway_card_bridge::{
    Bridge, BridgeConfig, Capacity, CardError, CardFormat, CardNews, ClockPolicy, Event, FeedId,
    FeedSpec, FeedState, MatchRefusal, Owned, RateMismatch, SendSpec, Silence, StreamInfo, Told,
};
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sdp::RefClock;
use anyway_stream::send_session::{PacketSource, SendConfig, SendSession};

/// The rates tried, each with a multicast group of its own so that the
/// tests may run at once.
const RATES: [(u32, u8); 3] = [(44_100, 1), (96_000, 2), (192_000, 3)];

fn interface() -> Ipv4Addr {
    match env_alias::var("ANYWAY_STREAM_TEST_INTERFACE") {
        Ok(text) => text.parse().unwrap_or_else(|_| {
            panic!("ANYWAY_STREAM_TEST_INTERFACE must be an IPv4 address, not {text:?}")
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
///
/// The bridge keeps the last 200 ms the card played: when its pass falls
/// behind by more, those it has not sent are gone, and it sends silence for
/// them. Up to 0.1.0-beta.11 it kept 9,600 frames, 50 ms at 192 kHz: on one
/// processor shared with 13 busy programs that was too little in 298 of 400
/// runs, and 200 ms in none of 400. A busier machine may still hold a
/// thread off for longer, so a run with silence in it, in which a thread
/// waited, is not judged. A wrong sample was not among them, nor a wrong
/// stamp: no machine makes one, and it counts at once, however busy this
/// one is.
fn a_send_carries_the_cards_outputs_bit_for_bit(rate: u32, packet_time_us: u32, group: u8) {
    let wrong = RefCell::new(None);
    judged::judged(|| {
        // Said once the judging is over, which would repeat it.
        *wrong.borrow_mut() = send_carries_outputs(rate, packet_time_us, group).err();
    });
    if let Some(wrong) = wrong.into_inner() {
        panic!("{wrong}");
    }
}

/// One run: panics at silence and at what did not come in time, and gives
/// what is wrong with the audio or the stamps.
fn send_carries_outputs(rate: u32, packet_time_us: u32, group: u8) -> Result<(), String> {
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
    let mut silent = 0;
    for (_, stamp, samples) in &packets {
        assert_eq!(samples.len(), packet * 2, "{rate} Hz: a packet's frames");
        let first = (*stamp as u64).wrapping_add(card_less_stamp) % (1 << 21);
        for (i, pair) in samples.as_chunks::<2>().0.iter().enumerate() {
            for (channel, sample) in pair.iter().enumerate() {
                let want = value(first + i as u64, channel);
                if *sample != want && *pair != [0.0; 2] {
                    return Err(format!(
                        "{rate} Hz: frame {i} of the packet stamped {stamp}, channel {channel}: \
                         {sample} in place of {want}"
                    ));
                }
            }
            silent += u64::from(*pair == [0.0; 2]);
        }
    }
    let mut consecutive = 0;
    for pair in packets.windows(2) {
        let ahead = pair[1].0.wrapping_sub(pair[0].0) as u32;
        let apart = pair[1].1.wrapping_sub(pair[0].1);
        if ahead == 0 || apart != ahead * packet as u32 {
            return Err(format!(
                "{rate} Hz: {ahead} packets on, stamped {apart} frames on"
            ));
        }
        consecutive += (ahead == 1) as u32;
    }
    assert!(
        consecutive >= 250,
        "{consecutive} of 299 packets one after another"
    );
    let state = bridge.state();
    let (_, sent) = state.sends.iter().find(|(id, _)| *id == send).unwrap();
    assert_eq!(
        silent,
        0,
        "{rate} Hz: silent frames, of {}: {sent:?}",
        packets.len() * packet
    );
    assert!(sent.packets >= 300, "{sent:?}");
    assert_eq!(bridge.stop(), Ok(()));
    Ok(())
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

/// The most stretches of silence a stream's audio on the card may have
/// (see [`a_stream_lands_on_the_cards_inputs_bit_for_bit`]).
const SILENT_RUNS: u64 = 3;

/// The most of the card's inputs, in milliseconds, the bridge may leave
/// unwritten while the stream is heard, at one jump and in all. A
/// real-time pass later than the card's lead (50 ms here) finds the card
/// past what it was to write, and begins again a lead ahead (`write_inputs`
/// in the bridge's `rt.rs`): the writes jump forward, by as long as it
/// stalled. A macOS runner did so once in 200 runs, by 7,618 frames at
/// 96 kHz (79 ms). Nothing the bridge publishes ties a jump to a stall
/// (the least lead it says, `lead_frames`, is not measured on the pass that
/// jumps), so a bridge that dropped written blocks as rarely, and as
/// briefly, and went on at the right offset would pass: that is the price
/// of these bounds, kept as near the one jump seen as leaves it room.
/// What follows a jump must still be the stream's at the one offset.
const MOST_JUMP_MS: u64 = 100;
/// The same in all, over the second heard (see [`MOST_JUMP_MS`]).
const MOST_UNWRITTEN_MS: u64 = 120;

/// The most packets, in hundredths of those the feed took over the same
/// span, counted late when the sender skipped none. Read 250 ms behind
/// (see below), a packet is late only after a stall of the receive thread
/// longer than that; none was in 300 runs on GitHub's macOS runners. So
/// this is no allowance for stalls seen: it guards against a feed read
/// at about the card's least delay, which had 23 to 37 % of the packets
/// it took late on those runners (a mutant, 3 runs), while 5 % still lets
/// one receive stall of about 300 ms through. The stretches of silence
/// ([`SILENT_RUNS`]) are the main guard; a single stall does not scatter.
const MOST_LATE_PERCENT: u64 = 5;

/// A feed's (packets, lost, late), while it is receiving.
fn feed_counts(feeds: &[(FeedId, FeedState)]) -> Option<(u64, u64, u64)> {
    feeds.iter().find_map(|(_, state)| match state {
        FeedState::Receiving {
            packets,
            lost,
            late,
            ..
        } => Some((*packets, *lost, *late)),
        _ => None,
    })
}

/// A stream at `rate` sent on loopback (timed by this machine's clock),
/// received by the bridge on the fake card at `rate`, the card following
/// the stream's own clock: once it has settled, the card's inputs are the
/// stream's frames, one for one, unchanged; a frame may be silent only
/// where the feed counted a packet lost or late while it was heard, no
/// more of them than those packets hold, in no more than
/// [`SILENT_RUNS`] runs.
///
/// Why silence is allowed at all: with no PTP served the feed's stream is
/// timed from its packets, and the bridge reads it 250 ms behind
/// (`STREAM_RECORD_BEHIND_MS`, far past the card's least delay, `rt.rs`'s
/// `least_delay`, which therefore plays no part here: mutants of it alone,
/// reading at the card's lead or without its 2 ms, heard no silence in 3
/// and 5 runs of this file on CI; its 2 ms is guarded by `rt.rs`'s own
/// tests). What leaves
/// silence is a stall: a sender stalled for more than 100 ms skips the
/// packets it missed, counted lost (`SendSession::send_next`); a receive
/// thread stalled for longer than the room left stores its packets after
/// the card took their frames, counted late. GitHub's macOS runners did
/// so: holes of zeros, 111 to 140 packets lost at 44.1, 48 and 192 kHz,
/// and none counted at 96 and 192 kHz, those counts read at once, before
/// the late packets had come and been published. So the counts are read
/// once the feed has taken 300 packets more than when the audio was heard,
/// by when every packet of what was heard has come or been counted lost,
/// less what was counted before it was heard (the settling, or a stall
/// then, would pay for silence it did not cause). A frame with sound in
/// it must still be the stream's, at the one offset; a second of such
/// frames is heard (collected until there is), silence not counted.
///
/// A stall makes its silence in one stretch, a jump of the writes among it
/// (see [`MOST_JUMP_MS`]) included, or two where a stalled sender's
/// skip follows packets late before it; a bridge that reads its
/// feeds too soon, if only by a little, makes a hole wherever a packet
/// comes a little late, all through. So the silence comes in no more than
/// [`SILENT_RUNS`] stretches, and where the sender skipped nothing, no more
/// than [`MOST_LATE_PERCENT`] of the packets taken came late.
///
/// On a busy machine the bridge's pass may wait for a processor for longer
/// than the card's lead, and its writes jump by the rest: in 62 runs under
/// load they did in the one where a thread waited longer than 61 ms (124.5
/// ms, a jump of 53). So a run in which a thread waited, and that fails, is
/// not judged.
fn a_stream_lands_on_the_cards_inputs_bit_for_bit(rate: u32, lead_ms: u32, group: u8) {
    judged::judged(|| stream_lands_on_inputs(rate, lead_ms, group));
}

fn stream_lands_on_inputs(rate: u32, lead_ms: u32, group: u8) {
    let lo = interface();
    let group = Ipv4Addr::new(239, 69, 211, group);
    let mut config = SendConfig::new(format!("Rate source {rate}"), 2);
    config.destination = Some(group);
    config.port = free_port(lo);
    config.sample_rate = rate;
    let packet_frames = CardFormat::new(rate, 1000).unwrap().packet_frames();
    config.frames_per_packet = packet_frames;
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
            // Packets skipped after a stall of the sender's own.
            let skipped = session.stalled_packets();
            session.withdraw();
            skipped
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
    // Frames with sound, and the feed's counts as the first came.
    let mut frames = 0;
    let mut before = None;
    wait_until("a second of the stream on the card's inputs", 30, || {
        for (frame, samples) in card.written_inputs() {
            if heard.is_empty() && samples.iter().all(|s| *s == 0.0) {
                continue;
            }
            frames += samples
                .as_chunks::<2>()
                .0
                .iter()
                .filter(|pair| pair.iter().any(|s| *s != 0.0))
                .count();
            heard.push((frame, samples));
        }
        if !heard.is_empty() && before.is_none() {
            before = feed_counts(&bridge.state().feeds);
        }
        frames >= rate as usize && before.is_some()
    });
    let (packets_before, lost_before, late_before) = before.unwrap();
    // The feed's counts, complete for what was heard (see above): said
    // with a frame that differs, and they bound the frames left silent.
    let mut heard_packets = None;
    wait_until("the feed's counts as the audio was heard", 30, || {
        heard_packets = feed_counts(&bridge.state().feeds).map(|(packets, _, _)| packets);
        heard_packets.is_some()
    });
    let mut after = None;
    wait_until("the feed's counts to pass what was heard", 30, || {
        after = feed_counts(&bridge.state().feeds)
            .filter(|(packets, _, _)| *packets >= heard_packets.unwrap() + 300);
        after.is_some()
    });
    let feed = bridge.state().feeds;
    let (packets_after, lost_after, late_after) = after.unwrap();
    // All over the same span: from the first sound to 300 packets past
    // the last. Saturating: a packet counted lost before, that turned up
    // since, takes one off `lost`.
    let taken = packets_after - packets_before;
    let (lost, late) = (
        lost_after.saturating_sub(lost_before),
        late_after.saturating_sub(late_before),
    );
    sending.store(false, Ordering::Relaxed);
    let skipped = sender.join().unwrap();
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
    let (mut checked, mut silent, mut runs) = (0u64, 0u64, 0u64);
    let mut first_silent = None;
    let mut in_silence = false;
    let (mut unwritten, mut longest_jump) = (0u64, 0u64);
    for (frame, samples) in &heard {
        if let Some(next) = next {
            // Forward only; a jump is a stretch of silence, one with any
            // silence either side of it (see `MOST_JUMP_MS`).
            assert!(*frame >= next, "{rate} Hz: write at {frame} behind {next}");
            if *frame > next {
                unwritten += frame - next;
                longest_jump = longest_jump.max(frame - next);
                runs += u64::from(!in_silence);
                in_silence = true;
            }
        }
        next = Some(frame + samples.len() as u64 / 2);
        for (i, pair) in samples.as_chunks::<2>().0.iter().enumerate() {
            let card_frame = frame + i as u64;
            if card_frame < first_frame + start as u64 {
                continue;
            }
            checked += 1;
            // Never a sample of the stream's (see `value`).
            if pair.iter().all(|s| *s == 0.0) {
                silent += 1;
                runs += u64::from(!in_silence);
                in_silence = true;
                first_silent.get_or_insert(card_frame);
                continue;
            }
            in_silence = false;
            let media = card_frame.wrapping_add(media_less_card) % (1 << 21);
            for (channel, sample) in pair.iter().enumerate() {
                assert_eq!(
                    *sample,
                    value(media, channel),
                    "{rate} Hz: card frame {card_frame}, channel {channel} (feed {feed:?})"
                );
            }
        }
    }
    let said = format!(
        "{rate} Hz: {silent} of {checked} frames silent in {runs} stretches from card \
         frame {first_silent:?}; while heard, {lost} packets lost ({skipped} skipped by the \
         sender after a stall in all) and {late} late, of {packet_frames} frames; \
         {unwritten} frames not written, at most {longest_jump} at once; {taken} packets taken \
         (feed {feed:?})"
    );
    if silent > 0 {
        eprintln!("silent frames: {said}");
    }
    assert!(silent <= (lost + late) * packet_frames as u64, "{said}");
    assert!(runs <= SILENT_RUNS, "{said}");
    assert!(longest_jump * 1000 <= rate as u64 * MOST_JUMP_MS, "{said}");
    assert!(
        unwritten * 1000 <= rate as u64 * MOST_UNWRITTEN_MS,
        "{said}"
    );
    if skipped == 0 {
        assert!(late * 100 <= taken * MOST_LATE_PERCENT, "{said}");
    }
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

// ------------------------------------------------- match (rate mismatch)
//
// `RateMismatch::Match` (resampler-design.md rev 4, §4): the card moved to
// the first hearable feed's rate, or kept with the reason. On the fake card
// and a network in memory with a PTP service and streams in memory
// (`FakeNet::serve_ptp`, `FakeNet::with_streams`): nothing leaves the
// process.

/// Stream `name`, two channels at `rate`, timed by PTP (any traceable
/// clock) or, with `ptp` false, by its own clock only.
fn described(name: &str, rate: u32, ptp: bool) -> StreamInfo {
    StreamInfo {
        name: name.into(),
        origin: Ipv4Addr::new(192, 0, 2, 7),
        session_id: 7,
        session_version: 1,
        destination: Ipv4Addr::new(239, 69, 0, 7),
        port: 5004,
        ttl: 32,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: rate,
        channels: 2,
        frames_per_packet: CardFormat::new(rate, 1000).unwrap().packet_frames(),
        ref_clock: match ptp {
            true => RefClock::PtpTraceable,
            false => RefClock::Local,
        },
        media_clock_offset: Some(0),
        source: None,
    }
}

/// A bridge under match on a fake card of 4 in and 4 out at 48 kHz, on a
/// network in memory with a locked PTP service and streams: the card is on
/// PTP from the start, with room for `feeds` feeds and `sends` sends.
fn matching(feeds: usize, sends: usize) -> (Bridge<FakeHost>, FakeCardHandle) {
    let (host, card) = FakeHost::new();
    let mut owned = Owned::new(host);
    owned.set_channels(4, 4).unwrap();
    let net = FakeNet::serve_ptp(&card).with_streams();
    let mut config = BridgeConfig::new(
        Ipv4Addr::new(192, 0, 2, 1),
        ClockPolicy::ptp(None),
        Capacity::new(feeds, sends).unwrap(),
    );
    config.rate_mismatch = RateMismatch::Match;
    let bridge = owned.start_in_memory(config, net).unwrap();
    assert_eq!(bridge.format(), CardFormat::DEFAULT);
    // The fake card offers every rate a stream is sent at, as a card that
    // can move does; a test of one that cannot takes that back.
    card.allow_rerates(true);
    (bridge, card)
}

/// Feed `name` of `stream` onto inputs `first` and `first + 1` (from 0).
fn add_feed(bridge: &Bridge<FakeHost>, stream: StreamInfo, first: u16) -> FeedId {
    let mut spec = FeedSpec::new(stream.name.clone(), vec![Some(first), Some(first + 1)]);
    spec.description = Some(stream);
    bridge.add_feed(spec).unwrap()
}

/// Waits (up to 10 s) until feed `id`'s state passes `wanted`, and gives it.
fn feed_state_when(
    bridge: &Bridge<FakeHost>,
    id: FeedId,
    what: &str,
    wanted: impl Fn(&FeedState) -> bool,
) -> FeedState {
    let mut seen = None;
    wait_until(what, 10, || {
        seen = bridge
            .state()
            .feeds
            .into_iter()
            .find(|(feed, _)| *feed == id)
            .map(|(_, state)| state);
        seen.as_ref().is_some_and(&wanted)
    });
    seen.unwrap()
}

/// The refusal a feed silent for its rate carries.
fn refused(state: &FeedState) -> Option<MatchRefusal> {
    match state {
        FeedState::Silent(Silence::Rate { refused, .. }) => refused.clone(),
        _ => None,
    }
}

fn receiving(state: &FeedState) -> bool {
    matches!(state, FeedState::Receiving { .. })
}

/// T5a: a card with a running send is not moved. The first hearable feed,
/// at 96 kHz on the 48 kHz card, is silent, naming the send; the send's
/// description is unchanged; and the rate is fixed.
#[test]
fn under_match_a_card_with_a_running_send_is_not_moved() {
    let (bridge, card) = matching(2, 1);
    let desk = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
    let before = bridge.send_description(desk).expect("open on PTP at once");
    assert_eq!(before.sample_rate, 48_000);
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    let state = feed_state_when(&bridge, stage, "Stage refused for the send", |s| {
        refused(s).is_some()
    });
    assert!(
        matches!(&refused(&state), Some(MatchRefusal::Sends { names, .. }) if names == &["Desk"]),
        "{state:?}"
    );
    assert_eq!(card.rate(), 48_000);
    assert!(card.rates_asked().is_empty(), "{:?}", card.rates_asked());
    assert_eq!(bridge.format(), CardFormat::DEFAULT);
    assert_eq!(bridge.send_description(desk), Some(before));
    // Fixed: a later feed at 96 kHz is told the rate was chosen.
    let later = add_feed(&bridge, described("Later", 96_000, true), 2);
    let state = feed_state_when(&bridge, later, "Later refused", |s| refused(s).is_some());
    assert!(
        matches!(
            refused(&state),
            Some(MatchRefusal::Fixed {
                rate: 48_000,
                by: None,
                ..
            })
        ),
        "{state:?}"
    );
    assert!(card.rates_asked().is_empty());
    assert_eq!(bridge.state().rerates, 0);
    assert_eq!(bridge.state().match_refusals, 2);
    assert_eq!(bridge.stop(), Ok(()));
}

/// T5b: with no sends, the first hearable feed moves the card to its rate
/// and is heard; a second feed at another rate is told the rate was
/// chosen; a send added afterwards runs at the new rate.
#[test]
fn under_match_with_no_sends_the_first_feed_moves_the_card() {
    let (bridge, card) = matching(2, 1);
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    feed_state_when(&bridge, stage, "Stage heard", receiving);
    assert_eq!(card.rate(), 96_000);
    assert_eq!(card.rates_asked(), [96_000]);
    assert_eq!(bridge.format(), CardFormat::new(96_000, 1000).unwrap());
    let state = bridge.state();
    assert_eq!((state.rerates, state.match_refusals), (1, 0));
    let matched = bridge.events().into_iter().any(|event| {
        matches!(
            event,
            Event::Told(Told::Matched {
                rate: 96_000,
                was: 48_000,
                ref name,
                ..
            }) if name == "Stage"
        )
    });
    assert!(matched, "Told::Matched");
    let other = add_feed(&bridge, described("Other", 44_100, true), 2);
    let state = feed_state_when(&bridge, other, "Other refused", |s| refused(s).is_some());
    assert!(
        matches!(
            &refused(&state),
            Some(MatchRefusal::Fixed { rate: 96_000, by: Some(by), .. }) if by == "Stage"
        ),
        "{state:?}"
    );
    let desk = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
    let description = bridge.send_description(desk).unwrap();
    assert_eq!(
        (description.sample_rate, description.frames_per_packet),
        (96_000, 96)
    );
    assert_eq!(card.rates_asked(), [96_000]);
    assert_eq!(bridge.stop(), Ok(()));
}

/// T5c: a send added and removed before the first feed is described does
/// not hold the card's rate.
#[test]
fn under_match_a_send_removed_before_the_first_feed_does_not_hold_the_rate() {
    let (bridge, card) = matching(1, 1);
    let desk = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
    bridge.remove_send(desk).unwrap();
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    feed_state_when(&bridge, stage, "Stage heard", receiving);
    assert_eq!(card.rate(), 96_000);
    assert_eq!(bridge.stop(), Ok(()));
}

/// T6: a first feed off the card's clock does not move the card, nor fix
/// its rate: a later feed the clock can carry still moves it.
#[test]
fn under_match_a_feed_off_the_cards_clock_does_not_move_it() {
    let (bridge, card) = matching(2, 0);
    let off = add_feed(&bridge, described("Off", 96_000, false), 0);
    feed_state_when(&bridge, off, "Off silent off the clock", |s| {
        matches!(s, FeedState::Silent(Silence::OffClock { .. }))
    });
    // A few passes more: still not moved.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(card.rate(), 48_000);
    assert!(card.rates_asked().is_empty());
    let on = add_feed(&bridge, described("On", 88_200, true), 2);
    feed_state_when(&bridge, on, "On heard", receiving);
    assert_eq!(card.rate(), 88_200);
    assert_eq!(bridge.stop(), Ok(()));
}

/// T7, for a card that offers only its own rate (as the Mac's): the
/// refusal is certain, so the card is not asked; the feed is silent with
/// the reason, the rate is fixed, and a feed at the card's rate is heard.
#[test]
fn under_match_a_card_that_offers_only_its_rate_is_not_asked_and_gives_not_offered() {
    let (bridge, card) = matching(3, 0);
    card.allow_rerates(false);
    let stage = add_feed(&bridge, described("Stage", 44_100, true), 0);
    let state = feed_state_when(&bridge, stage, "Stage refused", |s| refused(s).is_some());
    assert_eq!(refused(&state), Some(MatchRefusal::NotOffered), "{state:?}");
    assert!(card.rates_asked().is_empty());
    assert_eq!(bridge.state().rerates, 0);
    assert_eq!(bridge.format(), CardFormat::DEFAULT);
    let heard = add_feed(&bridge, described("Heard", 48_000, true), 2);
    feed_state_when(&bridge, heard, "Heard heard", receiving);
    assert!(card.rates_asked().is_empty());
    assert_eq!(bridge.stop(), Ok(()));
}

/// T7: a card that offers the rate and then refuses it is not moved; the
/// feed is silent with the reason, the rate is fixed, and the bridge
/// carries on.
#[test]
fn under_match_a_card_that_refuses_the_rate_gives_not_offered() {
    let (bridge, card) = matching(3, 0);
    card.refuse_rates(true);
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    let state = feed_state_when(&bridge, stage, "Stage refused", |s| refused(s).is_some());
    assert_eq!(refused(&state), Some(MatchRefusal::NotOffered), "{state:?}");
    assert_eq!(card.rates_asked(), [96_000]);
    assert_eq!(card.rate(), 48_000);
    assert_eq!(bridge.format(), CardFormat::DEFAULT);
    let other = add_feed(&bridge, described("Other", 44_100, true), 2);
    let state = feed_state_when(&bridge, other, "Other refused", |s| refused(s).is_some());
    assert!(
        matches!(
            refused(&state),
            Some(MatchRefusal::Fixed {
                rate: 48_000,
                by: None,
                ..
            })
        ),
        "{state:?}"
    );
    // At the card's rate, a feed is heard: the bridge runs on.
    bridge.remove_feed(stage).unwrap();
    let heard = add_feed(&bridge, described("Heard", 48_000, true), 0);
    feed_state_when(&bridge, heard, "Heard heard", receiving);
    assert_eq!(card.rates_asked(), [96_000]);
    assert_eq!(bridge.stop(), Ok(()));
}

/// Waits (up to 10 s) for a told event that `wanted` picks, and gives it;
/// every event taken meanwhile is kept in `log`.
fn told_when(
    bridge: &Bridge<FakeHost>,
    log: &mut Vec<Told>,
    what: &str,
    wanted: impl Fn(&Told) -> bool,
) -> Told {
    wait_until(what, 10, || {
        log.extend(bridge.events().into_iter().filter_map(|event| match event {
            Event::Told(told) => Some(told),
            _ => None,
        }));
        log.iter().any(&wanted)
    });
    log.iter().find(|told| wanted(told)).cloned().unwrap()
}

/// T13: a host that makes its card's node again to move it (the Linux
/// host: a PipeWire node is made again with the force) counts each
/// remake, shown on the bridge's state, and the move says programs using
/// the card were disconnected.
#[test]
fn under_match_a_host_that_remakes_its_node_counts_it() {
    let mut log = Vec::new();
    let (bridge, card) = matching(2, 0);
    card.remake_on_rerate(true);
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    feed_state_when(&bridge, stage, "Stage heard", receiving);
    assert_eq!(card.rate(), 96_000);
    assert_eq!(card.remakes(), 1);
    wait_until("the remake shown", 10, || bridge.state().remakes == 1);
    let matched = told_when(&bridge, &mut log, "Told::Matched", |told| {
        matches!(told, Told::Matched { .. })
    });
    assert!(
        matches!(
            matched,
            Told::Matched {
                rate: 96_000,
                was: 48_000,
                remade: true,
                ..
            }
        ),
        "{matched:?}"
    );
    assert_eq!(bridge.stop(), Ok(()));
}

/// A host that moves its card without making it again counts no remake.
#[test]
fn under_match_a_host_that_moves_in_place_counts_no_remake() {
    let mut log = Vec::new();
    let (bridge, card) = matching(1, 0);
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    feed_state_when(&bridge, stage, "Stage heard", receiving);
    let matched = told_when(&bridge, &mut log, "Told::Matched", |told| {
        matches!(told, Told::Matched { .. })
    });
    assert!(
        matches!(matched, Told::Matched { remade: false, .. }),
        "{matched:?}"
    );
    assert_eq!(bridge.state().remakes, 0);
    assert_eq!(card.remakes(), 0);
    assert_eq!(bridge.stop(), Ok(()));
}

/// T13: the host's survey, run again at re-rate time, refuses when a
/// program is connected to the card: the card is not asked for the rate
/// (its real-time thread left running), the feed is silent with the
/// program named, and a feed at the card's rate is heard.
#[test]
fn under_match_the_hosts_survey_refuses_when_a_program_uses_the_card() {
    let mut log = Vec::new();
    let (bridge, card) = matching(2, 0);
    card.remake_on_rerate(true);
    card.connect_program(Some("Firefox"));
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    let state = feed_state_when(&bridge, stage, "Stage refused", |s| refused(s).is_some());
    assert_eq!(
        refused(&state),
        Some(MatchRefusal::shared_graph(vec!["Firefox".into()])),
        "{state:?}"
    );
    assert_eq!(card.surveys(), [96_000]);
    assert!(card.rates_asked().is_empty());
    assert_eq!((card.rate(), card.remakes()), (48_000, 0));
    assert_eq!(bridge.format(), CardFormat::DEFAULT);
    let refusal = told_when(&bridge, &mut log, "Told::MatchRefused", |told| {
        matches!(told, Told::MatchRefused { .. })
    });
    assert!(
        matches!(
            &refusal,
            Told::MatchRefused { why: MatchRefusal::SharedGraph { running, .. }, rate: 96_000, card: 48_000, .. }
                if running == &["Firefox"]
        ),
        "{refusal:?}"
    );
    let heard = add_feed(&bridge, described("Heard", 48_000, true), 2);
    feed_state_when(&bridge, heard, "Heard heard", receiving);
    assert_eq!(bridge.stop(), Ok(()));
}

/// What the host says of its sound server after a move is told: the
/// graph that stayed (the force not taken: the card made again without
/// it), a match lost and regained, a card that does not drive its graph,
/// and the programs a move went ahead over.
#[test]
fn under_match_the_hosts_news_of_its_graph_is_told() {
    let mut log = Vec::new();
    let (bridge, card) = matching(1, 0);
    card.remake_on_rerate(true);
    let stage = add_feed(&bridge, described("Stage", 44_100, true), 0);
    feed_state_when(&bridge, stage, "Stage heard", receiving);
    card.tell(CardNews::NotTaken { graph: 48_000 });
    let stayed = told_when(&bridge, &mut log, "Told::GraphStayed", |told| {
        matches!(told, Told::GraphStayed { .. })
    });
    assert!(
        matches!(
            &stayed,
            Told::GraphStayed { rate: 44_100, graph: 48_000, was: Some(48_000), by: Some(by), .. }
                if by == "Stage"
        ),
        "{stayed:?}"
    );
    wait_until("the second remake shown", 10, || {
        bridge.state().remakes == 2
    });
    card.tell(CardNews::MatchLost { graph: 96_000 });
    card.tell(CardNews::MatchRegained);
    card.tell(CardNews::NotDriving);
    let lost = told_when(&bridge, &mut log, "Told::MatchLost", |told| {
        matches!(told, Told::MatchLost { .. })
    });
    assert!(
        matches!(
            lost,
            Told::MatchLost {
                graph: 96_000,
                card: 44_100,
                ..
            }
        ),
        "{lost:?}"
    );
    told_when(&bridge, &mut log, "Told::MatchRegained", |told| {
        matches!(told, Told::MatchRegained { rate: 44_100, .. })
    });
    told_when(&bridge, &mut log, "Told::NotDriving", |told| {
        matches!(told, Told::NotDriving)
    });
    card.tell(CardNews::SharedGraphOverridden {
        programs: vec!["mpv".into()],
    });
    let overridden = told_when(&bridge, &mut log, "Told::SharedGraphOverridden", |told| {
        matches!(told, Told::SharedGraphOverridden { .. })
    });
    assert_eq!(
        overridden,
        Told::shared_graph_overridden(vec!["mpv".into()], 44_100)
    );
    wait_until("not driving counted", 10, || {
        bridge.state().not_driving == 1
    });
    // Still heard: none of this stops the bridge.
    assert!(receiving(&feed_state_when(
        &bridge,
        stage,
        "Stage heard",
        receiving
    )));
    assert_eq!(bridge.stop(), Ok(()));
}

/// A survey of the host's sound server that takes a while answers
/// pending: the bridge asks again on later passes (no move, no refusal,
/// no rate fixed meanwhile), and the move is made once the survey
/// answers, surveyed once for it. That the host's own survey never makes
/// the bridge wait is the host's: tested on its survey thread
/// (`pipewire::watch`).
#[test]
fn under_match_a_survey_that_takes_a_while_does_not_hold_the_bridge() {
    let (bridge, card) = matching(1, 0);
    card.remake_on_rerate(true);
    card.survey_takes(5);
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    feed_state_when(&bridge, stage, "Stage heard", receiving);
    // Asked pending 5 times, then answered.
    assert!(card.may_move_asked() >= 6, "{}", card.may_move_asked());
    assert_eq!(card.surveys(), [96_000]);
    assert_eq!(card.rates_asked(), [96_000]);
    let state = bridge.state();
    assert_eq!((state.rerates, state.match_refusals), (1, 0));
    assert_eq!(bridge.stop(), Ok(()));
}

/// A send added while the host's survey is pending holds the card's rate:
/// the move is refused for the send when the feed is looked at again,
/// and the card is not asked for the rate.
#[test]
fn under_match_a_send_added_while_the_survey_is_pending_refuses_the_move() {
    let (bridge, card) = matching(1, 1);
    card.survey_takes(u32::MAX);
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    // The survey is asked, and pending: asked again pass after pass.
    wait_until("the survey asked, and pending", 10, || {
        card.may_move_asked() >= 3
    });
    assert!(card.surveys().is_empty());
    assert_eq!(bridge.state().rerates, 0);
    let desk = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
    let state = feed_state_when(&bridge, stage, "Stage refused for the send", |s| {
        refused(s).is_some()
    });
    assert!(
        matches!(&refused(&state), Some(MatchRefusal::Sends { names, .. }) if names == &["Desk"]),
        "{state:?}"
    );
    assert!(card.rates_asked().is_empty());
    assert!(card.surveys().is_empty());
    assert_eq!(card.rate(), 48_000);
    assert_eq!(
        bridge.send_description(desk).map(|d| d.sample_rate),
        Some(48_000)
    );
    assert_eq!(bridge.stop(), Ok(()));
}

/// A card whose move fails other than by refusing the rate
/// (a node that could not be made again) is refused in its words, not as
/// a rate it does not offer; the rate is fixed and the bridge runs on.
#[test]
fn under_match_a_move_that_fails_is_refused_in_the_cards_words() {
    let (bridge, card) = matching(2, 0);
    card.fail_rates(Some(CardError::other(
        "PipeWire could not make the card's node again",
    )));
    let stage = add_feed(&bridge, described("Stage", 96_000, true), 0);
    let state = feed_state_when(&bridge, stage, "Stage refused", |s| refused(s).is_some());
    assert_eq!(
        refused(&state),
        Some(MatchRefusal::failed(
            "PipeWire could not make the card's node again"
        )),
        "{state:?}"
    );
    assert_eq!(card.rates_asked(), [96_000]);
    assert_eq!(bridge.format(), CardFormat::DEFAULT);
    let heard = add_feed(&bridge, described("Heard", 48_000, true), 2);
    feed_state_when(&bridge, heard, "Heard heard", receiving);
    assert_eq!(bridge.stop(), Ok(()));
}

/// The host's remake after a move its sound server did not take
/// is made with the bridge's real-time thread parked off the card (the
/// review's stop, remake, resume), and the bridge goes on after it with
/// its feed and its send: nothing is torn down for it.
#[test]
fn a_hosts_remake_is_made_with_the_real_time_thread_off_the_card() {
    let mut log = Vec::new();
    let (bridge, card) = matching(1, 1);
    let desk = bridge.add_send(SendSpec::new("Desk", vec![0, 1])).unwrap();
    let stage = add_feed(&bridge, described("Stage", 48_000, true), 0);
    feed_state_when(&bridge, stage, "Stage heard", receiving);
    let sent = |bridge: &Bridge<FakeHost>| {
        bridge
            .state()
            .sends
            .iter()
            .find(|(id, _)| *id == desk)
            .map_or(0, |(_, send)| send.packets)
    };
    wait_until("Desk sending", 10, || sent(&bridge) > 0);
    card.tell(CardNews::NotTaken { graph: 44_100 });
    told_when(&bridge, &mut log, "Told::GraphStayed", |told| {
        matches!(told, Told::GraphStayed { graph: 44_100, .. })
    });
    wait_until("the remake shown", 10, || bridge.state().remakes == 1);
    assert_eq!(card.remakes(), 1);
    assert_eq!(card.remakes_while_running(), 0);
    // The same send goes on (its description unchanged), and the feed is
    // still heard.
    let before = sent(&bridge);
    wait_until("Desk still sending", 10, || sent(&bridge) > before + 100);
    assert_eq!(
        bridge.send_description(desk).map(|d| d.sample_rate),
        Some(48_000)
    );
    feed_state_when(&bridge, stage, "Stage heard", receiving);
    card.tell(CardNews::NotStarted);
    told_when(&bridge, &mut log, "Told::NotStarted", |told| {
        matches!(told, Told::NotStarted { rate: 48_000, .. })
    });
    wait_until("the second remake shown", 10, || {
        bridge.state().remakes == 2
    });
    assert_eq!(card.remakes_while_running(), 0);
    // Each park was announced to the card first (`CardIo::off_card`).
    assert_eq!(card.remakes_unannounced(), 0);
    assert_eq!(bridge.stop(), Ok(()));
}
