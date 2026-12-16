// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! RFC 3830 gives no test vectors for MIKEY (none are published for the
//! pre-shared key method), so the message layout is checked field by field
//! against the figures of RFC 3830 section 6, and the primitives under it
//! against published vectors: HMAC-SHA-1 (RFC 2202 section 3) here, and
//! AES-CM (RFC 3711 Appendix B.2) in the transform's own tests.

use super::*;
use std::cell::Cell;

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

const SSRC: u32 = 0xdead_beef;
const ROC: u32 = 3;
/// 2026-12-16 12:00:00 UTC as an NTP timestamp, with half a second.
const NOW: u64 = ((1_797_422_400 + NTP_UNIX_OFFSET) << 32) | 0x8000_0000;
const CSB: u32 = 0x1234_5678;
const RAND: [u8; RAND_LEN] = [0xa5; RAND_LEN];

fn psk(name: &str, byte: u8) -> Psk {
    Psk::from_bytes(name, &[byte; 32]).unwrap()
}

fn master() -> MasterKey {
    MasterKey::from_bytes(&[0x11; MASTER_KEY_LEN], &[0x22; MASTER_SALT_LEN])
}

fn message(key: &Psk, t: u64, csb: u32) -> Message {
    build_with(key, &master(), SSRC, ROC, t, csb, &RAND, POLICY)
}

/// A seeded generator (xorshift64*), so failures repeat.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

// ---------------------------------------------------------------------
// Primitives.

#[test]
fn rfc2202_hmac_sha1_test_cases_1_and_2() {
    let mut out = [0u8; 20];
    hmac_sha1(&[0x0b; 20], &[b"Hi There"], &mut out);
    assert_eq!(out[..], hex("b617318655057264e28bc0b6fb378c8ef146be00")[..]);
    hmac_sha1(b"Jefe", &[b"what do ya ", b"want for nothing?"], &mut out);
    assert_eq!(out[..], hex("effcdf6ae5eb2fa2d27416d5f184df9c259a7c79")[..]);
}

/// RFC 3830 4.1.2 written out the long way, for m blocks and n key
/// blocks, to check the PRF's chaining and XOR against.
fn prf_by_the_text(inkey: &[u8], label: &[u8], out_len: usize) -> Vec<u8> {
    let m = out_len.div_ceil(20);
    let mut result = vec![0u8; m * 20];
    for s in inkey.chunks(32) {
        let mut a = label.to_vec();
        let mut p = Vec::new();
        for _ in 0..m {
            let mut next = [0u8; 20];
            hmac_sha1(s, &[&a], &mut next);
            a = next.to_vec();
            let mut block = [0u8; 20];
            hmac_sha1(s, &[&a, label], &mut block);
            p.extend_from_slice(&block);
        }
        for (r, x) in result.iter_mut().zip(p) {
            *r ^= x;
        }
    }
    result.truncate(out_len);
    result
}

#[test]
fn the_prf_follows_rfc3830_4_1_2() {
    let label = [1u8, 2, 3, 4, 0xff, 9, 9, 9, 9, 7, 7];
    for (key_len, out_len) in [
        (32, 16),
        (32, 20),
        (32, 14),
        (32, 40),
        (20, 16),
        (64, 30),
        (33, 41),
    ] {
        let key: Vec<u8> = (0..key_len as u8).collect();
        let mut out = vec![0u8; out_len];
        prf(&key, &label, &mut out);
        assert_eq!(
            out,
            prf_by_the_text(&key, &label, out_len),
            "{key_len} {out_len}"
        );
    }
}

// ---------------------------------------------------------------------
// The message, field by field (RFC 3830 section 6).

#[test]
fn the_message_is_laid_out_as_rfc3830_section_6_draws_it() {
    let key = psk("studio-a", 1);
    let m = message(&key, NOW, CSB);
    let b = m.as_bytes();
    // HDR (6.1): version 1, data type 0 (pre-shared), next T (5), V 0 and
    // PRF MIKEY-1 (0), CSB ID, #CS 1, map type SRTP-ID (0), and one entry
    // (6.1.1): policy 0, SSRC, ROC.
    assert_eq!(b[..4], [1, 0, 5, 0]);
    assert_eq!(b[4..8], CSB.to_be_bytes());
    assert_eq!(b[8..10], [1, 0]);
    assert_eq!(b[10], 0);
    assert_eq!(b[11..15], SSRC.to_be_bytes());
    assert_eq!(b[15..19], ROC.to_be_bytes());
    // T (6.6): next RAND (11), NTP-UTC (0), 64 bits.
    assert_eq!(b[19..21], [11, 0]);
    assert_eq!(b[21..29], NOW.to_be_bytes());
    // RAND (6.11): next ID (6), length 16.
    assert_eq!(b[29..31], [6, 16]);
    assert_eq!(b[31..47], RAND);
    // ID (6.7): next SP (10), NAI (0), length, the key's name.
    assert_eq!(b[47..50], [10, 0, 0]);
    assert_eq!(b[50] as usize, "studio-a".len());
    assert_eq!(&b[51..59], b"studio-a");
    // SP (6.10): next KEMAC (1), policy 0, SRTP (0), the parameters.
    assert_eq!(b[59..62], [1, 0, 0]);
    let n = u16::from_be_bytes([b[62], b[63]]) as usize;
    assert_eq!(&b[64..64 + n], POLICY);
    // The parameters (6.10.1; RFC 7714 14.3 and 15): AES-GCM (6), a
    // 16-byte session key, a 16-byte AEAD tag, a 12-byte salt (RFC 7714
    // 12, not RFC 3711's default of 112 bits), PRF AES-CM (0), KDR 0
    // (four bytes: RFC 3711 4.3.1 allows rates up to 2^24).
    assert_eq!(
        POLICY,
        &[0, 1, 6, 1, 1, 16, 20, 1, 16, 4, 1, 12, 5, 1, 0, 6, 4, 0, 0, 0, 0][..]
    );
    // KEMAC (6.2): last payload, AES-CM-128 (1), 34 bytes of encrypted key
    // data, HMAC-SHA-1-160 (1), 20 bytes of MAC to the end.
    let k = 64 + n;
    assert_eq!(b[k..k + 2], [0, 1]);
    assert_eq!(u16::from_be_bytes([b[k + 2], b[k + 3]]), 34);
    assert_eq!(b[k + 4 + 34], 1);
    assert_eq!(b.len(), k + 4 + 34 + 1 + 20);
    // The key data is not in the clear.
    let plain_key = [0x11u8; 16];
    assert!(!b.windows(16).any(|w| w == plain_key));
}

#[test]
fn the_key_data_decrypts_to_a_tek_and_salt_sub_payload() {
    // RFC 3830 6.13: next 0, type TEK+SALT (3) and KV Null (0), key
    // length 16, the key, salt length 12, the salt.
    let key = psk("k", 9);
    let m = message(&key, NOW, CSB);
    let b = m.as_bytes();
    let k = b.len() - 20 - 1 - 34;
    let mut data = b[k..k + 34].to_vec();
    assert!(kemac_cipher(&key, CSB, &RAND, NOW, &mut data));
    let mut want = vec![0, 0x30, 0, 16];
    want.extend([0x11; 16]);
    want.extend([0, 12]);
    want.extend([0x22; 12]);
    assert_eq!(data, want);
}

#[test]
fn the_mac_covers_everything_before_it() {
    let key = psk("k", 9);
    let m = message(&key, NOW, CSB);
    let b = m.as_bytes();
    let mut auth = [0u8; 20];
    derive(&key, AUTH_KEY, CSB, &RAND, &mut auth);
    let mut mac = [0u8; 20];
    hmac_sha1(&auth, &[&b[..b.len() - 20]], &mut mac);
    assert_eq!(mac, b[b.len() - 20..]);
}

// ---------------------------------------------------------------------
// Round trip, and each refusal.

fn keys() -> Keyring {
    Keyring::new(vec![
        psk("other", 7),
        psk("studio-a", 1),
        psk("studio-b", 2),
    ])
    .unwrap()
}

#[test]
fn two_keys_of_one_name_are_refused_when_loaded() {
    let got = Keyring::new(vec![psk("a", 1), psk("b", 2), psk("a", 3)]);
    match got {
        Err(DuplicateName(name)) => assert_eq!(name, "a"),
        Ok(_) => panic!("accepted"),
    }
    assert!(Keyring::new(vec![psk("a", 1), psk("b", 1)]).is_ok());
}

#[test]
fn a_message_round_trips() {
    let keys = keys();
    let m = message(&keys[1], NOW, CSB);
    let mut receiver = MikeyReceiver::new();
    let keyed = receiver
        .receive(&keys, m.as_bytes(), NOW + (5 << 32))
        .unwrap();
    assert_eq!(keyed.key, 1);
    assert_eq!(keyed.ssrc, SSRC);
    assert_eq!(keyed.roc, ROC);
    assert_eq!(keyed.csb_id, CSB);
    assert_eq!(keyed.t, NOW);
    assert_eq!(keyed.master.key(), master().key());
    assert_eq!(keyed.master.salt(), master().salt());
}

#[test]
fn a_fresh_message_round_trips_through_base64() {
    let keys = keys();
    let sender_key = MasterKey::from_bytes(&[3; 16], &[4; 12]);
    let a = build(&keys[2], &sender_key, 77, 0, NOW).unwrap();
    let b = build(&keys[2], &sender_key, 77, 0, NOW).unwrap();
    // A fresh CSB ID and RAND each time (RFC 3830 6.1, 6.11).
    assert_ne!(a.as_bytes()[4..8], b.as_bytes()[4..8]);
    assert_ne!(a.as_bytes(), b.as_bytes());
    let text = a.base64();
    assert!(text.len() <= MAX_BASE64);
    let mut receiver = MikeyReceiver::new();
    let keyed = receiver.receive_base64(&keys, &text, NOW).unwrap();
    assert_eq!((keyed.key, keyed.ssrc, keyed.roc), (2, 77, 0));
    assert_eq!(keyed.master.key(), &[3; 16]);
    assert_eq!(keyed.master.salt(), &[4; 12]);
    // And the second, with its own CSB ID, is not a replay.
    assert!(receiver.receive_base64(&keys, &b.base64(), NOW).is_ok());
}

#[test]
fn a_key_name_of_the_longest_length_fits() {
    let name = "n".repeat(MAX_NAME_LEN);
    let keys = Keyring::new(vec![psk(&name, 5)]).unwrap();
    let m = message(&keys[0], NOW, CSB);
    assert!(m.as_bytes().len() <= MAX_MESSAGE);
    assert!(MikeyReceiver::new()
        .receive(&keys, m.as_bytes(), NOW)
        .is_ok());
}

#[test]
fn any_byte_changed_is_refused_and_the_mac_says_so_where_structure_holds() {
    let keys = keys();
    let m = message(&keys[1], NOW, CSB);
    let good = m.as_bytes();
    let name_at = 51..59;
    for i in 0..good.len() {
        for bit in 0..8 {
            let mut b = good.to_vec();
            b[i] ^= 1 << bit;
            let got = MikeyReceiver::new().receive(&keys, &b, NOW);
            assert!(got.is_err(), "byte {i} bit {bit} accepted");
            // Bytes no length or type rests on, and not the key's name:
            // the MAC fails.
            let free = (4..8).contains(&i)
                || (11..19).contains(&i)
                || (21..29).contains(&i)
                || (31..47).contains(&i)
                || (good.len() - 20..good.len()).contains(&i)
                || (good.len() - 55..good.len() - 21).contains(&i);
            if free && !name_at.contains(&i) {
                assert_eq!(got.err(), Some(Refused::BadMac), "byte {i} bit {bit}");
            }
        }
    }
}

#[test]
fn the_wrong_key_of_the_right_name_fails_the_mac() {
    let m = message(&psk("studio-a", 1), NOW, CSB);
    let theirs = Keyring::new(vec![psk("studio-a", 0x77)]).unwrap();
    assert_eq!(
        MikeyReceiver::new()
            .receive(&theirs, m.as_bytes(), NOW)
            .err(),
        Some(Refused::BadMac)
    );
}

#[test]
fn a_name_no_key_has_is_refused_with_the_name() {
    let m = message(&psk("studio-z", 1), NOW, CSB);
    match MikeyReceiver::new().receive(&keys(), m.as_bytes(), NOW) {
        Err(Refused::UnknownKey(name)) => assert_eq!(name.as_str(), "studio-z"),
        other => panic!("{:?}", other.err()),
    }
}

#[test]
fn a_timestamp_outside_the_skew_is_refused() {
    let keys = keys();
    let skew = SKEW_SECS << 32;
    for (t, ok) in [
        (NOW, true),
        (NOW - skew, true),
        (NOW + skew, true),
        (NOW - skew - 1, false),
        (NOW + skew + 1, false),
        (NOW - (3600 << 32), false),
        (NOW + (86_400 << 32), false),
        (0, false),
        (u64::MAX, false),
    ] {
        let m = message(&keys[1], t, CSB);
        let got = MikeyReceiver::new().receive(&keys, m.as_bytes(), NOW);
        if ok {
            assert!(got.is_ok(), "{t:x}: {:?}", got.err());
        } else {
            assert!(
                matches!(got, Err(Refused::Stale { .. })),
                "{t:x}: {:?}",
                got.err()
            );
        }
    }
}

#[test]
fn an_unset_clock_refuses_every_message() {
    let keys = keys();
    // 2025-12-31 23:59:59 UTC: before the floor.
    let then = (CLOCK_FLOOR_UNIX - 1 + NTP_UNIX_OFFSET) << 32;
    let m = message(&keys[1], then, CSB);
    assert_eq!(
        MikeyReceiver::new()
            .receive(&keys, m.as_bytes(), then)
            .err(),
        Some(Refused::ClockUnset)
    );
    // A clock at 1970, as a machine with no clock source boots to.
    let epoch = ntp_from_unix(std::time::Duration::ZERO);
    assert_eq!(
        MikeyReceiver::new()
            .receive(&keys, m.as_bytes(), epoch)
            .err(),
        Some(Refused::ClockUnset)
    );
}

#[test]
fn the_ntp_clock_counts_from_1900() {
    use std::time::Duration;
    assert_eq!(ntp_from_unix(Duration::ZERO), NTP_UNIX_OFFSET << 32);
    assert_eq!(
        ntp_from_unix(Duration::new(1_797_422_400, 500_000_000)),
        NOW
    );
    // Past 2036 the seconds wrap into era 1 (RFC 3830 4.2.8).
    let era1 = ntp_from_unix(Duration::from_secs((1 << 32) - NTP_UNIX_OFFSET + 10));
    assert_eq!(era1 >> 32, 10);
    assert!(unix_seconds(era1) > CLOCK_FLOOR_UNIX);
    assert!(unix_seconds(ntp_now()) > CLOCK_FLOOR_UNIX);
}

#[test]
fn a_replayed_message_is_refused_once_seen() {
    let keys = keys();
    let m = message(&keys[1], NOW, CSB);
    let mut receiver = MikeyReceiver::new();
    assert!(receiver.receive(&keys, m.as_bytes(), NOW).is_ok());
    assert_eq!(
        receiver
            .receive(&keys, m.as_bytes(), NOW + (10 << 32))
            .err(),
        Some(Refused::Replayed)
    );
    // The same CSB ID with another T, or another CSB ID with the same T,
    // is another message.
    let other_t = message(&keys[1], NOW + 1, CSB);
    assert!(receiver.receive(&keys, other_t.as_bytes(), NOW).is_ok());
    let other_csb = message(&keys[1], NOW, CSB + 1);
    assert!(receiver.receive(&keys, other_csb.as_bytes(), NOW).is_ok());
    // A message that failed is not remembered: only one that verified
    // (RFC 3830 5.3).
    let fresh = message(&keys[1], NOW, 99);
    let mut wrong = fresh.as_bytes().to_vec();
    let last = wrong.len() - 1;
    wrong[last] ^= 1;
    assert_eq!(
        receiver.receive(&keys, &wrong, NOW).err(),
        Some(Refused::BadMac)
    );
    assert!(receiver.receive(&keys, fresh.as_bytes(), NOW).is_ok());
}

/// A message of the stream `ssrc` under `key`.
fn of_stream(key: &Psk, ssrc: u32, t: u64, csb: u32) -> Message {
    build_with(key, &master(), ssrc, ROC, t, csb, &RAND, POLICY)
}

#[test]
fn one_stream_s_replay_list_is_bounded_and_blocks_only_that_stream() {
    let keys = keys();
    let mut receiver = MikeyReceiver::new();
    for i in 0..PER_STREAM as u32 {
        let m = message(&keys[1], NOW, 1000 + i);
        assert!(receiver.receive(&keys, m.as_bytes(), NOW).is_ok(), "{i}");
    }
    // Full of messages still inside the window: that stream is refused
    // (RFC 3830 5.4: reject until the skew interval has passed), and a
    // replay of one held is still a replay.
    let next = message(&keys[1], NOW, 1);
    assert_eq!(
        receiver.receive(&keys, next.as_bytes(), NOW).err(),
        Some(Refused::CacheFull)
    );
    let held = message(&keys[1], NOW, 1000);
    assert_eq!(
        receiver.receive(&keys, held.as_bytes(), NOW).err(),
        Some(Refused::Replayed)
    );
    // Another stream of the same key, and a stream of another key, are not.
    let other = of_stream(&keys[1], SSRC + 1, NOW, 1);
    assert!(receiver.receive(&keys, other.as_bytes(), NOW).is_ok());
    let other_key = of_stream(&keys[2], SSRC, NOW, 1);
    assert!(receiver.receive(&keys, other_key.as_bytes(), NOW).is_ok());
    // Once the window has passed them, there is room again.
    let later = NOW + ((2 * SKEW_SECS + 1) << 32);
    let fresh = message(&keys[1], later, 1);
    assert!(receiver.receive(&keys, fresh.as_bytes(), later).is_ok());
}

#[test]
fn a_hundred_announcing_streams_do_not_block_a_new_one() {
    let keys = keys();
    let mut receiver = MikeyReceiver::new();
    let first = of_stream(&keys[1], 0, NOW, 7);
    assert!(receiver.receive(&keys, first.as_bytes(), NOW).is_ok());
    // A hundred streams announcing every 30 s for the whole window.
    let mut csb = 100;
    for round in 0..=(2 * SKEW_SECS / 30) {
        let now = NOW + ((30 * round) << 32);
        for ssrc in 1..=100u32 {
            csb += 1;
            let m = of_stream(&keys[1 + (ssrc % 2) as usize], ssrc, now, csb);
            assert!(
                receiver.receive(&keys, m.as_bytes(), now).is_ok(),
                "{round} {ssrc}"
            );
        }
        // Stream 0 announces too, and its first message stays a replay
        // for as long as it is inside the window.
        let m = of_stream(&keys[1], 0, now, 50_000 + round as u32);
        assert!(receiver.receive(&keys, m.as_bytes(), now).is_ok());
        if 30 * round <= SKEW_SECS {
            assert_eq!(
                receiver.receive(&keys, first.as_bytes(), now).err(),
                Some(Refused::Replayed),
                "{round}"
            );
        }
        // A new stream (a restarted sender: new SSRC) is taken at once.
        let new = of_stream(&keys[2], 0x1_0000 + round as u32, now, 1);
        assert!(
            receiver.receive(&keys, new.as_bytes(), now).is_ok(),
            "{round}"
        );
    }
}

#[test]
fn a_full_stream_table_forgets_the_stream_silent_longest() {
    let keys = keys();
    let mut receiver = MikeyReceiver::new();
    for ssrc in 0..MAX_STREAMS as u32 {
        let now = NOW + (u64::from(ssrc) << 32);
        let m = of_stream(&keys[1], ssrc, now, ssrc);
        assert!(receiver.receive(&keys, m.as_bytes(), now).is_ok());
    }
    let late = NOW + ((MAX_STREAMS as u64 + 10) << 32);
    // Stream 0 is heard again: stream 1 is now the one silent longest.
    let zero = of_stream(&keys[1], 0, late, 9_000);
    assert!(receiver.receive(&keys, zero.as_bytes(), late).is_ok());
    let new = of_stream(&keys[1], 0xffff, late, 1);
    assert!(receiver.receive(&keys, new.as_bytes(), late).is_ok());
    // Stream 0 kept its list; stream 1's was dropped (the cost of the
    // bound: a stream silent longest can have a message replayed within
    // the window, carrying its own key again).
    assert_eq!(
        receiver.receive(&keys, zero.as_bytes(), late).err(),
        Some(Refused::Replayed)
    );
    let one = of_stream(&keys[1], 1, NOW + (1 << 32), 1);
    assert!(receiver.receive(&keys, one.as_bytes(), late).is_ok());
}

#[test]
fn the_key_transport_cipher_refuses_more_than_its_keystream() {
    let key = psk("k", 9);
    let mut long = [0x5au8; MAX_KEY_DATA + 1];
    assert!(!kemac_cipher(&key, CSB, &RAND, NOW, &mut long));
    assert_eq!(long, [0x5a; MAX_KEY_DATA + 1], "left as it was");
    let mut fits = [0x5au8; MAX_KEY_DATA];
    assert!(kemac_cipher(&key, CSB, &RAND, NOW, &mut fits));
    assert!(fits.iter().any(|&b| b != 0x5a));
}

#[test]
fn fuzz_the_structure_reader_with_any_bytes() {
    // The parser alone, as a fuzz target would drive it: arbitrary bytes,
    // and payload chains built from valid type numbers with random
    // lengths.
    let mut rng = Rng(0xf022_3830);
    for case in 0..300_000u32 {
        let r = rng.next();
        let len = (r % 300) as usize;
        let mut b: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        if case % 2 == 0 && b.len() > 12 {
            b[0] = 1;
            b[2] = [T, super::RAND, ID, SP, KEMAC, LAST][(r >> 40) as usize % 6];
            b[8] = (r >> 48) as u8 % 3;
            b[9] = 0;
        }
        if let Ok(p) = structure(&b) {
            assert!(p.mac_at + MAC_LEN == b.len());
            assert!(p.rand.len() <= 255 && p.encr.len() <= b.len());
        }
    }
}

/// The message with its policy parameters replaced, the MAC made again.
fn with_policy(params: &[u8]) -> Message {
    build_with(
        &psk("studio-a", 1),
        &master(),
        SSRC,
        ROC,
        NOW,
        CSB,
        &RAND,
        params,
    )
}

fn refusal(m: &Message) -> Refused {
    MikeyReceiver::new()
        .receive(&keys(), m.as_bytes(), NOW)
        .err()
        .expect("refused")
}

#[test]
fn any_other_security_policy_is_refused_by_name() {
    let cases: [(&[u8], &str); 12] = [
        // AES-CM, the SRTP default, and the others of RFC 3830 6.10.1.b.
        (&[0, 1, 1], "AES-CM"),
        (&[0, 1, 0], "NULL"),
        (&[0, 1, 2], "AES-F8"),
        (&[0, 1, 7], "encryption algorithm 7"),
        // AEAD_AES_256_GCM (RFC 7714 15): a 32-byte key.
        (&[0, 1, 6, 1, 1, 32], "session encryption key length 32"),
        (&[0, 1, 6, 20, 1, 8], "AEAD authentication tag length 8"),
        (&[0, 1, 6, 5, 1, 1], "SRTP PRF 1"),
        (&[0, 1, 6, 6, 1, 16], "key derivation rate 16"),
        (&[0, 1, 6, 7, 1, 0], "SRTP encryption off"),
        (&[0, 1, 6, 2, 1, 1], "authentication algorithm HMAC-SHA-1"),
        (&[0, 1, 6, 11, 1, 10], "authentication tag length 10"),
        // No encryption algorithm: the default is AES-CM.
        (&[1, 1, 16], "no encryption algorithm"),
    ];
    for (params, name) in cases {
        let got = refusal(&with_policy(params));
        assert!(matches!(got, Refused::Policy(_)), "{params:?}: {got:?}");
        let text = got.to_string();
        assert!(text.contains(name), "{params:?}: {text}");
        assert!(text.contains("AEAD_AES_128_GCM"), "{text}");
    }
    // The parameters this build takes, in another order and with the
    // optional ones (salt length, encryption and authentication on).
    // Without the salt length (as messages before it was sent): taken.
    let no_salt = with_policy(&[0, 1, 6, 1, 1, 16, 20, 1, 16, 5, 1, 0, 6, 4, 0, 0, 0, 0]);
    assert!(MikeyReceiver::new()
        .receive(&keys(), no_salt.as_bytes(), NOW)
        .is_ok());
    // RFC 3711's 14-byte (112-bit) salt is not this transform's: refused.
    let got = refusal(&with_policy(&[0, 1, 6, 4, 1, 14]));
    assert_eq!(
        got,
        Refused::Policy(PolicyRefusal::Param { kind: 4, value: 14 })
    );
    assert!(
        got.to_string().contains("session salt key length 14"),
        "{got}"
    );
    let ok = with_policy(&[20, 1, 16, 0, 1, 6, 4, 1, 12, 7, 1, 1, 10, 1, 1, 6, 1, 0]);
    assert!(MikeyReceiver::new()
        .receive(&keys(), ok.as_bytes(), NOW)
        .is_ok());
    // A parameter whose length runs past the payload.
    let got = refusal(&with_policy(&[0, 9, 6]));
    assert!(matches!(got, Refused::Malformed(_)), "{got:?}");
}

/// Changes a byte of a good message, then makes its MAC again, so the
/// change reaches the checks after the MAC.
fn changed(at: usize, value: u8) -> Vec<u8> {
    let key = psk("studio-a", 1);
    let mut b = message(&key, NOW, CSB).as_bytes().to_vec();
    b[at] = value;
    assert!(remac(&key, &mut b));
    b
}

#[test]
fn header_fields_other_than_this_subset_are_refused_after_the_mac() {
    let keys = keys();
    for (at, value, what) in [
        (0, 2, "version"),
        (1, 2, "data type"),
        (3, 0x80, "verification"),
        (3, 1, "PRF"),
        (20, 1, "timestamp type"),
        (48, 1, "ID type"),
        (61, 1, "security protocol"),
        (60, 1, "policy number"),
    ] {
        let got = MikeyReceiver::new().receive(&keys, &changed(at, value), NOW);
        let e = got.err().unwrap_or_else(|| panic!("{what} accepted"));
        assert!(
            matches!(e, Refused::Unsupported(_) | Refused::Policy(_)),
            "{what}: {e:?}"
        );
    }
}

#[test]
fn key_data_other_than_a_tek_and_salt_is_refused() {
    let key = psk("studio-a", 1);
    let keys = Keyring::new(vec![psk("studio-a", 1)]).unwrap();
    let base = message(&key, NOW, CSB);
    let k = base.as_bytes().len() - 20 - 1 - 34;
    for (at, value) in [
        (1, 0x00),
        (1, 0x10),
        (1, 0x20),
        (1, 0x31),
        (0, 20),
        (3, 15),
        (21, 11),
    ] {
        let mut b = base.as_bytes().to_vec();
        // Decrypt, change, encrypt, MAC again.
        assert!(kemac_cipher(&key, CSB, &RAND, NOW, &mut b[k..k + 34]));
        b[k + at] = value;
        assert!(kemac_cipher(&key, CSB, &RAND, NOW, &mut b[k..k + 34]));
        assert!(remac(&key, &mut b));
        let got = MikeyReceiver::new().receive(&keys, &b, NOW);
        assert!(got.is_err(), "{at} {value:#x}");
    }
    // NULL key transport encryption (RFC 3830 4.2.3) is refused.
    let mut b = base.as_bytes().to_vec();
    b[k - 3] = 0;
    assert!(remac(&key, &mut b));
    assert!(MikeyReceiver::new().receive(&keys, &b, NOW).is_err());
}

#[test]
fn a_null_mac_is_refused_before_anything_else() {
    let keys = keys();
    let m = message(&keys[1], NOW, CSB);
    let mut b = m.as_bytes().to_vec();
    let at = b.len() - 21;
    b[at] = 0;
    b.truncate(at + 1);
    assert!(matches!(
        MikeyReceiver::new().receive(&keys, &b, NOW),
        Err(Refused::Unsupported(_) | Refused::Malformed(_))
    ));
}

// ---------------------------------------------------------------------
// Hostile input: every cut, random bytes, and changes the MAC covers.

#[test]
fn every_truncation_is_refused_without_panic() {
    let keys = keys();
    let m = message(&keys[1], NOW, CSB);
    let b = m.as_bytes();
    for cut in 0..b.len() {
        assert!(
            MikeyReceiver::new().receive(&keys, &b[..cut], NOW).is_err(),
            "{cut}"
        );
    }
    let text = m.base64();
    for cut in 0..text.len() {
        assert!(MikeyReceiver::new()
            .receive_base64(&keys, &text[..cut], NOW)
            .is_err());
    }
}

#[test]
fn random_bytes_and_random_changes_never_panic() {
    let keys = keys();
    let key = &keys[1];
    let good = message(key, NOW, CSB).as_bytes().to_vec();
    let mut rng = Rng(0x5eed_3830);
    let mut receiver = MikeyReceiver::new();
    for case in 0..200_000u32 {
        let r = rng.next();
        let bytes: Vec<u8> = match case % 4 {
            // Random bytes of a random length, some past the limit.
            0 => (0..(r % 320) as usize).map(|_| rng.next() as u8).collect(),
            // A real header and random rest.
            1 => {
                let mut b = good[..19].to_vec();
                b.extend((0..(r % 200) as usize).map(|_| rng.next() as u8));
                b
            }
            // One to four bytes of a good message changed, MAC made again
            // when the structure still allows.
            _ => {
                let mut b = good.clone();
                for _ in 0..1 + r % 4 {
                    let at = (rng.next() % b.len() as u64) as usize;
                    b[at] = rng.next() as u8;
                }
                if case % 4 == 3 {
                    remac(key, &mut b);
                }
                b
            }
        };
        let _ = receiver.receive(&keys, &bytes, NOW);
        if case % 64 == 0 {
            let text = String::from_utf8_lossy(&bytes);
            let _ = receiver.receive_base64(&keys, &text, NOW);
        }
    }
}

#[test]
fn length_fields_promising_more_than_is_there_are_refused() {
    let keys = keys();
    let good = message(&keys[1], NOW, CSB).as_bytes().to_vec();
    // Each length or count field set to its largest value.
    for at in [8usize, 30, 49, 50, 62, 63] {
        let mut b = good.clone();
        b[at] = 0xff;
        assert!(
            MikeyReceiver::new().receive(&keys, &b, NOW).is_err(),
            "{at}"
        );
    }
    // Longer than the longest message: refused unread.
    let long = vec![0u8; MAX_MESSAGE + 1];
    assert_eq!(
        MikeyReceiver::new().receive(&keys, &long, NOW).err(),
        Some(Refused::TooLong)
    );
    let text = "A".repeat(MAX_BASE64 + 4);
    assert_eq!(
        MikeyReceiver::new().receive_base64(&keys, &text, NOW).err(),
        Some(Refused::TooLong)
    );
}

#[test]
fn receiving_allocates_nothing() {
    use crate::send_session::tests::counting::{COUNTING, EVENTS};
    let keys = keys();
    let messages: Vec<Message> = (0..50)
        .map(|i| of_stream(&keys[1], i, NOW, 500 + i))
        .collect();
    let texts: Vec<String> = messages.iter().map(Message::base64).collect();
    let mut bad = messages[0].as_bytes().to_vec();
    bad[40] ^= 1;
    let mut receiver = MikeyReceiver::new();
    let before = EVENTS.with(Cell::get);
    COUNTING.with(|c| c.set(true));
    let mut ok = 0;
    for (m, text) in messages.iter().zip(&texts) {
        ok += receiver.receive(&keys, m.as_bytes(), NOW).is_ok() as u32;
        ok += receiver.receive_base64(&keys, text, NOW).is_ok() as u32;
        ok += receiver.receive(&keys, &bad, NOW).is_ok() as u32;
    }
    COUNTING.with(|c| c.set(false));
    assert_eq!(EVENTS.with(Cell::get) - before, 0, "allocated");
    // Each verified once; its base64 copy is the same message, a replay.
    assert_eq!(ok, 50);
}
