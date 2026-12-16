// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The published vectors first (RFC 3711 Appendix B.2 and B.3, RFC 7714
//! 16.1), byte for byte; then the sender's guards, the receiver's index,
//! replay and join handling, hostile packets, and allocation.

use super::*;
use std::cell::Cell;

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    assert_eq!(s.len() % 2, 0, "odd hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn arr<const N: usize>(s: &str) -> [u8; N] {
    hex(s).try_into().expect("length")
}

// ---------------------------------------------------------------------
// RFC 3711 Appendix B.2: AES-CM keystream (the PRF of 4.3.3 is this).
// B.2 prints six of the 65,282 blocks; each is checked, copied from the
// RFC text.

#[test]
fn rfc3711_b2_aes_cm_keystream() {
    let key: [u8; 16] = arr("2B7E151628AED2A6ABF7158809CF4F3C");
    // Session salt "already shifted": the IV for ROC 0, SEQ 0, SSRC 0.
    let iv: [u8; 16] = arr("F0F1F2F3F4F5F6F7F8F9FAFBFCFD0000");
    let blocks = 65_282;
    let mut out = vec![0u8; blocks * 16];
    aes_cm_keystream(&key, &iv, &mut out);
    assert_eq!(out.len(), 1_044_512);
    let block = |i: usize| &out[i * 16..i * 16 + 16];
    assert_eq!(block(0), hex("E03EAD0935C95E80E166B16DD92B4EB4"));
    assert_eq!(block(1), hex("D23513162B02D0F72A43A2FE4A5F97AB"));
    assert_eq!(block(2), hex("41E95B3BB0A2E8DD477901E4FCA894C0"));
    // Counters ...FEFF, ...FF00, ...FF01: blocks 0xFEFF, 0xFF00, 0xFF01.
    assert_eq!(block(0xFEFF), hex("EC8CDF7398607CB0F2D21675EA9EA1E4"));
    assert_eq!(block(0xFF00), hex("362B7C3C6773516318A077D7FC5073AE"));
    assert_eq!(block(0xFF01), hex("6A2CC3787889374FBEB4C81B17BA6C44"));
}

// ---------------------------------------------------------------------
// RFC 3711 Appendix B.3: key derivation (AES-128, 112-bit master salt).

#[test]
fn rfc3711_b3_key_derivation() {
    let master_key: [u8; 16] = arr("E1F97A0D3E018BE0D64FA32C06DE4139");
    let master_salt: [u8; 14] = arr("0EC675AD498AFEEBB6960B3AABE6");

    let mut cipher_key = [0u8; 16];
    kdf(&master_key, &master_salt, 0x00, &mut cipher_key);
    assert_eq!(cipher_key.to_vec(), hex("C61E7A93744F39EE10734AFE3FF7A087"));

    let mut cipher_salt = [0u8; 14];
    kdf(&master_key, &master_salt, 0x02, &mut cipher_salt);
    assert_eq!(cipher_salt.to_vec(), hex("30CBBC08863D8C85D49DB34A9AE1"));

    let mut auth_key = [0u8; 94];
    kdf(&master_key, &master_salt, 0x01, &mut auth_key);
    assert_eq!(
        auth_key.to_vec(),
        hex("CEBE321F6FF7716B6FD4AB49AF256A15
             6D38BAA48F0A0ACF3C34E2359E6CDBCE
             E049646C43D9327AD175578EF7227098
             6371C10C9A369AC2F94A8C5FBCDDDC25
             6D6E919A48B610EF17C2041E47403576
             6B68642C59BBFC2F34DB60DBDFB2")
    );
}

// ---------------------------------------------------------------------
// RFC 7714 16 and 16.1: AEAD_AES_128_GCM. The vectors give the session
// key and salt directly (no key derivation).

const RFC7714_KEY: &str = "000102030405060708090a0b0c0d0e0f";
const RFC7714_SALT: &str = "517569642070726f2071756f"; // "Quid pro quo"
const RFC7714_PLAIN: &str = "8040f17b 8041f8d3 5501a0b2 47616c6c
                             69612065 7374206f 6d6e6973 20646976
                             69736120 696e2070 61727465 73207472
                             6573";
const RFC7714_SEALED: &str = "8040f17b 8041f8d3 5501a0b2 f24de3a3
                              fb34de6c acba861c 9d7e4bca be633bd5
                              0d294e6f 42a5f47a 51c7d19b 36de3adf
                              8833899d 7f27beb1 6a9152cf 765ee439
                              0cce";
const RFC7714_TAGGED: &str = "8040f17b 8041f8d3 5501a0b2 47616c6c
                              69612065 7374206f 6d6e6973 20646976
                              69736120 696e2070 61727465 73207472
                              65732249 3f82d2bc e397e9d7 9e3b19aa
                              4216";
const RFC7714_SSRC: u32 = 0x5501_a0b2;

fn rfc7714_keys() -> SessionKeys {
    SessionKeys::from_session(&arr(RFC7714_KEY), &arr(RFC7714_SALT))
}

#[test]
fn rfc7714_8_1_iv_formation() {
    // RFC 7714 16 (and each of 16.1.1-16.1.4): SSRC 5501a0b2, ROC 0,
    // SEQ f17b.
    let iv = iv(&arr(RFC7714_SALT), RFC7714_SSRC, 0xf17b);
    assert_eq!(iv.to_vec(), hex("51 75 3c 65 80 c2 72 6f 20 71 84 14"));
    // The ROC sits in octets 6..10 and SEQ in 10..12 (RFC 7714 8.1).
    let salt = [0u8; 12];
    assert_eq!(
        super::iv(&salt, 0x0102_0304, 0x0506_0708_090a).to_vec(),
        hex("0000 01020304 05060708 090a")
    );
}

#[test]
fn rfc7714_16_1_1_encryption() {
    let keys = rfc7714_keys();
    let plain = hex(RFC7714_PLAIN);
    let mut buf = plain.clone();
    buf.resize(plain.len() + TAG_LEN, 0);
    assert!(keys.seal(RFC7714_SSRC, 0xf17b, &mut buf, 12, plain.len()));
    assert_eq!(buf, hex(RFC7714_SEALED));

    // And through the sender, with the vector's keys put in place.
    let mut sender = SrtpSender::from_parts(
        MasterKey::from_bytes(&[0; 16], &[0; 12]),
        rfc7714_keys(),
        RFC7714_SSRC,
    );
    let mut buf = plain.clone();
    buf.resize(plain.len() + TAG_LEN, 0);
    assert_eq!(sender.protect(&mut buf, plain.len()), Ok(plain.len() + 16));
    assert_eq!(buf, hex(RFC7714_SEALED));
}

#[test]
fn rfc7714_16_1_2_decryption() {
    let keys = rfc7714_keys();
    let mut buf = hex(RFC7714_SEALED);
    assert!(keys.open(RFC7714_SSRC, 0xf17b, &mut buf, 12));
    assert_eq!(buf[..buf.len() - TAG_LEN], hex(RFC7714_PLAIN)[..]);

    // And through a receiver given ROC 0.
    let mut receiver = following(
        SrtpReceiver::from_keys(rfc7714_keys(), RFC7714_SSRC, 0xf17b, 0, &[0; 16]),
        0xf17b,
    );
    let mut buf = hex(RFC7714_SEALED);
    let got = receiver.unprotect(&mut buf).expect("verifies");
    assert_eq!(
        got,
        Unprotected {
            len: 50,
            index: 0xf17b
        }
    );
    assert_eq!(buf[..got.len], hex(RFC7714_PLAIN)[..]);
}

// 16.1.3 and 16.1.4 tag a packet without encrypting it: the whole packet is
// associated data and the plaintext is empty. That is SRTCP's unencrypted
// form; RFC 7714 8.2 says every SRTP packet is encrypted, so the transform
// has no such mode. The vectors are checked here on the AEAD the transform
// uses, with the IV the transform forms, and the transform is shown to
// refuse the tagged-only packet.
#[test]
fn rfc7714_16_1_3_authentication_tagging() {
    let aead = Aes128Gcm::new((&arr::<16>(RFC7714_KEY)).into());
    let iv = iv(&arr(RFC7714_SALT), RFC7714_SSRC, 0xf17b);
    let packet = hex(RFC7714_PLAIN);
    let mut empty: [u8; 0] = [];
    let tag = aead
        .encrypt_inout_detached((&iv).into(), &packet, (&mut empty[..]).into())
        .unwrap();
    assert_eq!(tag.to_vec(), hex("22493f82 d2bce397 e9d79e3b 19aa4216"));
    let mut tagged = packet.clone();
    tagged.extend_from_slice(&tag);
    assert_eq!(tagged, hex(RFC7714_TAGGED));
}

#[test]
fn rfc7714_16_1_4_tag_verification() {
    let aead = Aes128Gcm::new((&arr::<16>(RFC7714_KEY)).into());
    let iv = iv(&arr(RFC7714_SALT), RFC7714_SSRC, 0xf17b);
    let tagged = hex(RFC7714_TAGGED);
    let (packet, tag) = tagged.split_at(tagged.len() - 16);
    let tag: [u8; 16] = tag.try_into().unwrap();
    let mut empty: [u8; 0] = [];
    assert!(aead
        .decrypt_inout_detached((&iv).into(), packet, (&mut empty[..]).into(), (&tag).into())
        .is_ok());
    let mut bad = tag;
    bad[15] ^= 1;
    assert!(aead
        .decrypt_inout_detached((&iv).into(), packet, (&mut empty[..]).into(), (&bad).into())
        .is_err());

    // The transform reads the same bytes as an encrypted packet: refused.
    let mut receiver = following(
        SrtpReceiver::from_keys(rfc7714_keys(), RFC7714_SSRC, 0xf17b, 0, &[0; 16]),
        0xf17b,
    );
    let mut buf = tagged.clone();
    assert_eq!(receiver.unprotect(&mut buf), Err(Refused::Forged));
    assert_eq!(buf, tagged, "untouched");
}

// ---------------------------------------------------------------------
// Key derivation for RFC 7714's 96-bit salt (RFC 7714 11 and verified
// erratum 4938: the salt padded on the right to 112 bits). No RFC gives a
// vector for it; the expected packet below is an interoperability check
// against libsrtp, not a published vector.
//
// How it was made (by hand, 2026-12-16): libsrtp 2.8.0 as Fedora 45 ships
// it (libsrtp-2.8.0-3.fc45, built on OpenSSL), driven from Python through
// ctypes: srtp_init; an srtp_policy_t with ssrc {ssrc_specific,
// 0x5501a0b2}, rtp and rtcp both set by
// srtp_crypto_policy_set_aes_gcm_128_16_auth, key = master key || master
// salt (28 octets, below), window_size 1024, everything else zero;
// srtp_create; then srtp_protect on RFC 7714 16's 50-octet packet. The
// program is not committed, so the value cannot be reproduced from this
// repository alone; the same steps in C against any libsrtp 2.x with
// AES-GCM should give the same 66 octets.

#[test]
fn key_derivation_for_a_96_bit_salt_matches_libsrtp() {
    let master = MasterKey::from_bytes(
        &arr("E1F97A0D3E018BE0D64FA32C06DE4139"),
        &arr("0EC675AD498AFEEBB6960B3A"),
    );
    let mut sender = SrtpSender::from_parts(
        MasterKey::from_bytes(master.key(), master.salt()),
        SessionKeys::derive(&master),
        RFC7714_SSRC,
    );
    let plain = hex(RFC7714_PLAIN);
    let mut buf = plain.clone();
    buf.resize(plain.len() + TAG_LEN, 0);
    assert_eq!(sender.protect(&mut buf, plain.len()), Ok(66));
    assert_eq!(buf, hex(LIBSRTP_SEALED));

    let mut receiver = following(receiver_for(&master, RFC7714_SSRC, 0xf17b, 0), 0xf17b);
    let mut buf = hex(LIBSRTP_SEALED);
    assert_eq!(receiver.unprotect(&mut buf).map(|u| u.len), Ok(50));
    assert_eq!(buf[..50], plain[..]);
}

// libsrtp 2.8.0's srtp_protect of RFC 7714 16's packet under the master
// key and salt above (key derivation rate 0, ROC 0).
const LIBSRTP_SEALED: &str = "8040f17b 8041f8d3 5501a0b2 01b8be2f
                              a69386b0 391f3316 d85e2955 9875821b
                              0a2f9b5c 6ca63a2c c563d1a3 e234095d
                              7b348b20 6eefe51e b4497c56 7d75d7dc
                              3abe";

// ---------------------------------------------------------------------
// Helpers for the rest.

const SSRC: u32 = 0x1234_5678;

/// An RTP packet (RFC 3550 5.1) in a buffer with room for the tag.
fn rtp(seq: u16, payload: &[u8], csrcs: &[u32], extension: Option<&[u8]>) -> (Vec<u8>, usize) {
    let mut p = vec![
        0x80 | csrcs.len() as u8 | if extension.is_some() { 0x10 } else { 0 },
        97,
    ];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&(u32::from(seq) * 48).to_be_bytes());
    p.extend_from_slice(&SSRC.to_be_bytes());
    for c in csrcs {
        p.extend_from_slice(&c.to_be_bytes());
    }
    if let Some(ext) = extension {
        assert_eq!(ext.len() % 4, 0);
        p.extend_from_slice(&[0xBE, 0xDE]);
        p.extend_from_slice(&((ext.len() / 4) as u16).to_be_bytes());
        p.extend_from_slice(ext);
    }
    p.extend_from_slice(payload);
    let len = p.len();
    p.resize(len + TAG_LEN, 0);
    (p, len)
}

fn payload(i: u64) -> Vec<u8> {
    (0..24u64)
        .map(|j| ((i.wrapping_mul(2_654_435_761) >> (j % 8)) ^ j) as u8)
        .collect()
}

/// A sender with a fresh key and a receiver for it that already follows
/// the stream from index `first` on (as after a confirmed join), so that
/// the tests of everything else need not join first.
fn pair(first: u64) -> (SrtpSender, SrtpReceiver) {
    let sender = SrtpSender::new(SSRC).expect("random key");
    let receiver = following(receiver_for(sender.master_key(), SSRC, first, 0), first);
    (sender, receiver)
}

/// A receiver whose coin is seeded, so that each test repeats.
fn receiver_for(key: &MasterKey, ssrc: u32, floor: u64, rocs_ahead: u32) -> SrtpReceiver {
    SrtpReceiver::seeded(key, ssrc, floor, rocs_ahead, 1)
}

/// `receiver` as if its join had been confirmed just below `first`.
fn following(mut receiver: SrtpReceiver, first: u64) -> SrtpReceiver {
    receiver.search = None;
    receiver.window.highest = Some(first);
    receiver
}

fn sealed(sender: &mut SrtpSender, seq: u16, i: u64) -> Vec<u8> {
    let (mut buf, len) = rtp(seq, &payload(i), &[], None);
    let n = sender.protect(&mut buf, len).expect("protect");
    buf.truncate(n);
    buf
}

/// A small seeded generator (xorshift64*), so failures repeat.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

// ---------------------------------------------------------------------
// Keys.

#[test]
fn every_sender_draws_its_own_key() {
    let a = SrtpSender::new(SSRC).unwrap();
    let b = SrtpSender::new(SSRC).unwrap();
    assert_eq!((a.ssrc(), b.ssrc()), (SSRC, SSRC));
    assert!(SrtpReceiver::new(a.master_key(), SSRC, 0, 0).is_ok());
    assert_ne!(a.master_key().key(), b.master_key().key());
    assert_ne!(a.master_key().salt(), b.master_key().salt());
    assert_ne!(a.master_key().key(), &[0; 16]);
}

#[test]
fn a_wrong_key_makes_every_packet_forged() {
    let (mut sender, _) = pair(0);
    let other = SrtpSender::new(SSRC).unwrap();
    let mut receiver = receiver_for(other.master_key(), SSRC, 0, 0);
    for i in 0..200u64 {
        let mut p = sealed(&mut sender, 100 + i as u16, i);
        assert_eq!(receiver.unprotect(&mut p), Err(Refused::Forged));
    }
}

// ---------------------------------------------------------------------
// The sender's guards: no index twice, none skipped, none past the limit.

#[test]
fn the_sender_takes_only_the_next_sequence_number() {
    let (mut sender, _) = pair(0);
    let _ = sealed(&mut sender, 500, 0);
    let _ = sealed(&mut sender, 501, 1);
    for (seq, why) in [(501, "repeated"), (500, "backwards"), (503, "skipped")] {
        let (mut buf, len) = rtp(seq, &payload(9), &[], None);
        let before = buf.clone();
        assert_eq!(
            sender.protect(&mut buf, len),
            Err(ProtectError::NotNext {
                expected: 502,
                found: seq
            }),
            "{why}"
        );
        assert_eq!(buf, before, "{why}: untouched");
    }
    let _ = sealed(&mut sender, 502, 2);
    assert_eq!(sender.last, Some(502));
}

#[test]
fn the_sender_refuses_another_ssrc_and_a_buffer_without_room() {
    let (mut sender, _) = pair(0);
    let (mut buf, len) = rtp(7, &payload(0), &[], None);
    buf[8..12].copy_from_slice(&0xdead_beefu32.to_be_bytes());
    let before = buf.clone();
    assert_eq!(
        sender.protect(&mut buf, len),
        Err(ProtectError::WrongSsrc {
            expected: SSRC,
            found: 0xdead_beef
        })
    );
    assert_eq!(buf, before);
    let (mut buf, len) = rtp(7, &payload(0), &[], None);
    let before = buf.clone();
    assert_eq!(
        sender.protect(&mut buf[..len + 15], len),
        Err(ProtectError::NoRoomForTag)
    );
    assert_eq!(
        sender.protect(&mut buf, len + 17),
        Err(ProtectError::NoRoomForTag)
    );
    assert_eq!(buf, before);
    // Nothing was protected, so the stream may still start anywhere.
    assert_eq!(sender.last, None);
    let _ = sealed(&mut sender, 9, 0);
}

#[test]
fn the_sender_carries_roc_across_sequence_wraps() {
    let (mut sender, mut receiver) = pair(65534);
    let mut seq = 65_534u16;
    for i in 0..5u64 {
        let mut p = sealed(&mut sender, seq, i);
        let got = receiver.unprotect(&mut p).unwrap();
        assert_eq!(got.index, 65_534 + i);
        seq = seq.wrapping_add(1);
    }
    assert_eq!(sender.roc(), 1);
    assert_eq!(receiver.roc(), Some(1));
}

#[test]
fn the_sender_stops_at_the_last_index_a_key_may_protect() {
    let (mut sender, _) = pair(0);
    // Two packets short of RFC 7714's 2^48.
    sender.last = Some(MAX_INDEX - 2);
    let seq = (MAX_INDEX - 1) as u16;
    let _ = sealed(&mut sender, seq, 0);
    let _ = sealed(&mut sender, seq.wrapping_add(1), 1);
    assert_eq!(sender.last, Some(MAX_INDEX));
    assert_eq!(sender.roc(), u32::MAX);
    let (mut buf, len) = rtp(seq.wrapping_add(2), &payload(2), &[], None);
    let before = buf.clone();
    assert_eq!(
        sender.protect(&mut buf, len),
        Err(ProtectError::KeyExhausted)
    );
    assert_eq!(buf, before);
    assert_eq!(
        sender.protect(&mut buf, len),
        Err(ProtectError::KeyExhausted)
    );
}

// ---------------------------------------------------------------------
// The receiver: index estimate (RFC 3711 Appendix A), replay list, join.

#[test]
fn appendix_a_estimate() {
    // Around the wrap: a packet after it, and a late one from before it.
    assert_eq!(estimate_roc(5, 65_535, 0), 6);
    assert_eq!(estimate_roc(5, 65_000, 10), 6);
    assert_eq!(estimate_roc(6, 10, 65_000), 5);
    assert_eq!(estimate_roc(6, 0, 65_535), 5);
    // Within half the space: same ROC.
    assert_eq!(estimate_roc(6, 100, 32_868), 6);
    assert_eq!(estimate_roc(6, 100, 32_869), 5);
    assert_eq!(estimate_roc(6, 40_000, 7_232), 6);
    assert_eq!(estimate_roc(6, 40_000, 7_231), 7);
    // Modulo 2^32, as the RFC's pseudocode is.
    assert_eq!(estimate_roc(0, 10, 65_000), u32::MAX);
    assert_eq!(estimate_roc(u32::MAX, 65_000, 10), 0);
}

#[test]
fn packets_across_two_wraps() {
    let (mut sender, mut receiver) = pair(65000);
    let first = 65_000u16;
    let n = 100_000u64;
    let (mut buf, len) = rtp(0, &[0u8; 8], &[], None);
    for i in 0..n {
        let seq = first.wrapping_add(i as u16);
        buf[2..4].copy_from_slice(&seq.to_be_bytes());
        buf[12..20].copy_from_slice(&i.to_be_bytes());
        let m = sender.protect(&mut buf, len).unwrap();
        let got = receiver.unprotect(&mut buf[..m]).unwrap();
        assert_eq!(got.index, u64::from(first) + i);
        assert_eq!(buf[12..20], i.to_be_bytes());
    }
    assert_eq!(sender.roc(), 2);
    assert_eq!(receiver.roc(), Some(2));
}

#[test]
fn every_flipped_bit_is_refused_and_payload_and_tag_flips_leave_the_buffer() {
    let (mut sender, mut receiver) = pair(40);
    let (mut buf, len) = rtp(40, &payload(1), &[7, 8], Some(&[1, 2, 3, 4, 5, 6, 7, 8]));
    let n = sender.protect(&mut buf, len).unwrap();
    let good = buf[..n].to_vec();
    let header = len - 24;
    for bit in 0..n * 8 {
        let mut p = good.clone();
        p[bit / 8] ^= 1 << (bit % 8);
        let flipped = p.clone();
        let got = receiver.unprotect(&mut p);
        assert!(got.is_err(), "bit {bit} accepted");
        if bit / 8 >= header {
            assert_eq!(got, Err(Refused::Forged), "bit {bit}");
        }
        assert_eq!(p, flipped, "bit {bit}: buffer changed");
    }
    // The genuine one still passes, once.
    let mut p = good.clone();
    assert!(receiver.unprotect(&mut p).is_ok());
}

#[test]
fn csrcs_and_header_extension_are_authenticated_and_left_in_clear() {
    let (mut sender, mut receiver) = pair(9);
    let ext = [0x10, 0xAA, 0xBB, 0xCC, 0x21, 1, 2, 0];
    let (mut buf, len) = rtp(9, &payload(3), &[0x0101_0101, 0x0202_0202], Some(&ext));
    let plain = buf[..len].to_vec();
    let header = 12 + 8 + 4 + 8;
    let n = sender.protect(&mut buf, len).unwrap();
    assert_eq!(n, len + 16);
    assert_eq!(buf[..header], plain[..header], "header in clear");
    assert_ne!(buf[header..len], plain[header..], "payload encrypted");
    let mut p = buf[..n].to_vec();
    let got = receiver.unprotect(&mut p).unwrap();
    assert_eq!(p[..got.len], plain[..]);
}

#[test]
fn an_empty_payload_is_still_tagged() {
    let (mut sender, mut receiver) = pair(9);
    let (mut buf, len) = rtp(9, &[], &[], None);
    let n = sender.protect(&mut buf, len).unwrap();
    assert_eq!(n, 28);
    let got = receiver.unprotect(&mut buf[..n]).unwrap();
    assert_eq!(got.len, 12);
}

#[test]
fn replays_old_packets_and_reordering() {
    let (mut sender, mut receiver) = pair(0);
    let packets: Vec<Vec<u8>> = (0..1100u64)
        .map(|i| sealed(&mut sender, i as u16, i))
        .collect();
    // Packet 0, then 1025 onward, then 0 again and 1 (1024 behind 1025,
    // just outside), then 2 (1023 behind: inside).
    let mut p = packets[0].clone();
    assert!(receiver.unprotect(&mut p).is_ok());
    let mut p = packets[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Duplicate));
    let mut p = packets[1025].clone();
    assert!(receiver.unprotect(&mut p).is_ok());
    let mut p = packets[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::TooOld));
    let mut p = packets[1].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::TooOld));
    let mut p = packets[2].clone();
    assert!(receiver.unprotect(&mut p).is_ok());
    // Reordered within the window: each accepted once.
    for i in (3..1025).rev() {
        let mut p = packets[i].clone();
        assert!(receiver.unprotect(&mut p).is_ok(), "{i}");
    }
    for (i, packet) in packets.iter().enumerate().take(1026).skip(2) {
        let mut p = packet.clone();
        assert_eq!(receiver.unprotect(&mut p), Err(Refused::Duplicate), "{i}");
    }
}

#[test]
fn two_legs_into_one_receiver_give_duplicates_and_forgeries_apart() {
    let (mut sender, mut receiver) = pair(1000);
    let mut duplicates = 0;
    let mut forged = 0;
    for i in 0..300u64 {
        let p = sealed(&mut sender, 1000 + i as u16, i);
        // Leg B forges the next packet before either leg's copy arrives,
        // every third packet: the genuine header, other bytes.
        if i % 3 == 0 {
            let mut f = p.clone();
            f[20] ^= 0x40;
            assert_eq!(receiver.unprotect(&mut f), Err(Refused::Forged));
            forged += 1;
        }
        let mut a = p.clone();
        assert!(receiver.unprotect(&mut a).is_ok(), "{i}");
        let mut b = p.clone();
        assert_eq!(receiver.unprotect(&mut b), Err(Refused::Duplicate));
        duplicates += 1;
        // A forgery carrying an index already accepted is still a forgery.
        if i % 3 == 1 {
            let mut f = p.clone();
            let last = f.len() - 1;
            f[last] ^= 1;
            assert_eq!(receiver.unprotect(&mut f), Err(Refused::Forged));
            forged += 1;
        }
    }
    assert_eq!((duplicates, forged), (300, 200));
}

#[test]
fn the_replay_window_agrees_with_a_list_of_every_index() {
    let mut rng = Rng(0x5eed_0001);
    let mut window = ReplayWindow::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut highest: Option<u64> = None;
    let mut base = 1_000_000u64;
    for _ in 0..200_000 {
        // Mostly forward, sometimes jumps, sometimes behind.
        let index = match rng.below(10) {
            0 => base.saturating_sub(rng.below(1200)),
            1 => base + rng.below(3000),
            _ => base + rng.below(4),
        };
        let expected = match highest {
            Some(h) if index <= h && h - index >= REPLAY_WINDOW => Err(Refused::TooOld),
            Some(_) if seen.contains(&index) => Err(Refused::Duplicate),
            _ => Ok(()),
        };
        assert_eq!(
            window.check(index),
            expected,
            "index {index}, highest {highest:?}"
        );
        if expected.is_ok() {
            window.accept(index);
            seen.insert(index);
            highest = Some(highest.map_or(index, |h| h.max(index)));
            base = base.max(index);
        }
    }
}

/// Packets `from..from + n` of `sender`'s stream, protected.
fn stream(sender: &mut SrtpSender, n: u64) -> Vec<Vec<u8>> {
    (0..n)
        .map(|k| {
            let next = sender.index().map_or(0, |i| i + 1);
            sealed(sender, next as u16, k)
        })
        .collect()
}

#[test]
fn a_late_joiner_is_confirmed_by_a_second_packet() {
    let (mut sender, _) = pair(0);
    // Key management said the stream was at (3, 100); a wrap or two may
    // have passed since.
    sender.last = Some((3 << 16) + 100);
    let floor = sender.index().unwrap();
    sender.last = Some((4 << 16) + 7);
    let mut receiver = receiver_for(sender.master_key(), SSRC, floor, 2);
    let live = stream(&mut sender, 3);
    let mut p = live[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Unconfirmed));
    // Its second leg's copy confirms nothing.
    let mut p = live[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Duplicate));
    let mut p = live[1].clone();
    assert_eq!(receiver.unprotect(&mut p).unwrap().index, (4 << 16) + 9);
    assert_eq!(receiver.roc(), Some(4));
    // The held packet is now in the replay list.
    let mut p = live[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Duplicate));
    let mut p = live[2].clone();
    assert!(receiver.unprotect(&mut p).is_ok());
}

#[test]
fn a_replayed_old_packet_does_not_capture_a_joiner() {
    let (mut sender, _) = pair(0);
    sender.last = Some(99);
    let old = stream(&mut sender, 2);
    sender.last = Some((3 << 16) + 50);
    let floor = sender.index().unwrap();
    let live = stream(&mut sender, 4);

    // Below the floor key management gave: never even tried.
    let mut receiver = receiver_for(sender.master_key(), SSRC, floor, 1);
    for o in &old {
        let mut p = o.clone();
        assert_eq!(receiver.unprotect(&mut p), Err(Refused::Forged));
    }
    let mut p = live[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Unconfirmed));
    let mut p = live[1].clone();
    assert_eq!(receiver.unprotect(&mut p).unwrap().index, (3 << 16) + 52);

    // Given a stale floor (0) the old packet verifies, but one packet does
    // not commit, and the live stream, higher, wins.
    let mut receiver = receiver_for(sender.master_key(), SSRC, 0, 4);
    let mut p = old[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Unconfirmed));
    for (k, l) in live.iter().enumerate() {
        let mut p = l.clone();
        let got = receiver.unprotect(&mut p);
        if k == 0 {
            assert_eq!(got, Err(Refused::Unconfirmed));
        } else {
            assert_eq!(got.unwrap().index, (3 << 16) + 51 + k as u64);
        }
    }
    // The other old packet, replayed now: three wraps behind, so read under
    // the live ROC, it does not verify.
    let mut p = old[1].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Forged));
}

#[test]
fn a_joiner_given_a_wrong_floor_refuses_until_given_the_right_one() {
    let (mut sender, _) = pair(0);
    sender.last = Some((40 << 16) + 7);
    let mut receiver = receiver_for(sender.master_key(), SSRC, 2 << 16, 4);
    for p in stream(&mut sender, 50) {
        let mut p = p;
        assert_eq!(receiver.unprotect(&mut p), Err(Refused::Forged));
    }
    assert_eq!(receiver.roc(), None);
    receiver.rejoin(sender.index().unwrap(), 0);
    let live = stream(&mut sender, 2);
    let mut p = live[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Unconfirmed));
    let mut p = live[1].clone();
    assert_eq!(receiver.unprotect(&mut p).unwrap().index, (40 << 16) + 59);
}

#[test]
fn a_duplicate_does_not_cancel_a_rejoin() {
    let (mut sender, mut receiver) = pair(10);
    let seen = sealed(&mut sender, 10, 0);
    let mut p = seen.clone();
    assert!(receiver.unprotect(&mut p).is_ok());
    // The stream jumps on five wraps; key management is late and gives an
    // old floor, so the packet already seen verifies during the search.
    sender.last = Some((5 << 16) + 10);
    receiver.rejoin(0, 6);
    let mut p = seen.clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Duplicate));
    let live = stream(&mut sender, 2);
    let mut p = live[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Unconfirmed));
    let mut p = live[1].clone();
    assert_eq!(receiver.unprotect(&mut p).unwrap().index, (5 << 16) + 12);
}

#[test]
fn a_gap_of_40000_packets_is_recovered_from_by_itself() {
    let (mut sender, mut receiver) = pair(1000);
    sender.last = Some(999);
    for p in stream(&mut sender, 10) {
        let mut p = p;
        assert!(receiver.unprotect(&mut p).is_ok());
    }
    // 40,000 packets lost (5 s at 8000 packets per second): more than 2^15,
    // so Appendix A's estimate is wrong for what comes next.
    sender.last = Some(sender.index().unwrap() + 40_000);
    let mut refused = 0;
    let mut accepted = Vec::new();
    for p in stream(&mut sender, LOST_BOUND as u64 + 20) {
        let mut p = p;
        match receiver.unprotect(&mut p) {
            Ok(u) => accepted.push(u.index),
            Err(Refused::Forged | Refused::IndexOutOfRange | Refused::Unconfirmed) => refused += 1,
            Err(e) => panic!("{e:?}"),
        }
    }
    // Each live packet is searched with probability 1/16; the one found
    // is held, the next confirms it.
    assert!((1..=LOST_BOUND).contains(&refused), "{refused} lost");
    assert_eq!(
        accepted.first(),
        Some(&(1009 + 40_000 + refused as u64 + 1))
    );
    assert_eq!(accepted.last(), sender.index().as_ref());
    assert!(accepted.windows(2).all(|w| w[1] == w[0] + 1));
}

#[test]
fn a_flood_of_forgeries_moves_nothing_and_stays_within_the_cost_bound() {
    let (mut sender, mut receiver) = pair(20_000);
    sender.last = Some(19_999);
    let mut rng = Rng(0xf100d);
    let mut forgery_checks = 0;
    for round in 0..20_000u64 {
        if round % 1000 == 0 {
            // The genuine stream goes on underneath, unharmed.
            let mut p = stream(&mut sender, 1).remove(0);
            let before = receiver.tag_checks();
            assert!(receiver.unprotect(&mut p).is_ok(), "round {round}");
            assert!(receiver.tag_checks() - before <= MAX_TAG_CHECKS_PER_PACKET);
        }
        let seq = rng.next() as u16;
        let (mut buf, len) = rtp(seq, &payload(round), &[], None);
        for b in &mut buf[len..] {
            *b = rng.next() as u8;
        }
        let highest = receiver.window.highest;
        let before = receiver.tag_checks();
        let got = receiver.unprotect(&mut buf);
        let cost = receiver.tag_checks() - before;
        assert!(
            matches!(got, Err(Refused::Forged | Refused::IndexOutOfRange)),
            "{got:?}"
        );
        assert!(cost <= MAX_TAG_CHECKS_PER_PACKET, "round {round}: {cost}");
        assert!(cost >= 1 || got == Err(Refused::IndexOutOfRange));
        assert_eq!(receiver.window.highest, highest);
        forgery_checks += cost;
    }
    // Expected: 1 check each, and 7 more for the 1 in 16 searched: 23 per
    // 16 forgeries.
    let per_16 = forgery_checks as f64 * 16.0 / 20_000.0;
    assert!(per_16 <= 23.0 * 1.05, "{per_16} checks per 16 forgeries");
}

#[test]
fn a_flood_while_a_packet_ahead_is_held_costs_at_most_38_per_16() {
    let (mut sender, mut receiver) = pair(20_000);
    sender.last = Some(19_999);
    let mut p = stream(&mut sender, 1).remove(0);
    assert!(receiver.unprotect(&mut p).is_ok());
    // As if a packet four wraps ahead had verified and were held.
    receiver.ahead = Some(20_000 + (4 << 16));
    let mut rng = Rng(0xf100d2);
    let mut checks = 0;
    for round in 0..20_000u64 {
        // Sequence numbers the estimate reads in the receiver's own ROC.
        let seq = 20_001u16.wrapping_add(rng.below(30_000) as u16);
        let (mut buf, len) = rtp(seq, &payload(round), &[], None);
        for b in &mut buf[len..] {
            *b = rng.next() as u8;
        }
        let before = receiver.tag_checks();
        assert_eq!(receiver.unprotect(&mut buf), Err(Refused::Forged));
        let cost = receiver.tag_checks() - before;
        assert!(cost <= MAX_TAG_CHECKS_PER_PACKET);
        checks += cost;
    }
    // Expected: the estimate and the held one's continuation for each, and
    // 6 more for the 1 in 16 searched: 2 * 16 + 6 = 38 per 16 forgeries.
    let per_16 = checks as f64 * 16.0 / 20_000.0;
    assert!(per_16 <= 38.0 * 1.05, "{per_16} checks per 16 forgeries");
    assert!(per_16 >= 32.0, "{per_16}");
    assert_eq!(receiver.ahead, Some(20_000 + (4 << 16)));
}

/// Feeds `replays` and `live` interleaved (one replay, then one live
/// packet), and returns the position in `live` of the first live packet
/// accepted, checking that every later one is accepted too and that no
/// replay is accepted once live packets are.
fn live_wins(receiver: &mut SrtpReceiver, replays: &[Vec<u8>], live: &[Vec<u8>]) -> usize {
    let mut first = None;
    for (k, l) in live.iter().enumerate() {
        let mut r = replays[k].clone();
        let replay = receiver.unprotect(&mut r);
        if first.is_some() {
            assert!(replay.is_err(), "replay {k} accepted after the live stream");
        }
        let mut p = l.clone();
        match receiver.unprotect(&mut p) {
            Ok(_) => {
                first.get_or_insert(k);
            }
            Err(e) => assert!(first.is_none(), "live {k} refused after recovery: {e:?}"),
        }
    }
    first.expect("never moved to the live stream")
}

#[test]
fn two_old_packets_replayed_at_a_join_do_not_hold_the_receiver() {
    let (mut sender, _) = pair(0);
    sender.last = Some(99);
    let old = stream(&mut sender, 300);
    // Thirty seconds on at 8000 packets per second.
    sender.last = Some(240_000);
    let live = stream(&mut sender, 200);
    // Key management's floor is stale (0); two consecutive old packets
    // confirm each other and the receiver commits there.
    let mut receiver = receiver_for(sender.master_key(), SSRC, 0, 6);
    let mut p = old[0].clone();
    assert_eq!(receiver.unprotect(&mut p), Err(Refused::Unconfirmed));
    let mut p = old[1].clone();
    assert_eq!(receiver.unprotect(&mut p).unwrap().index, 101);
    // The attacker goes on replaying in order; the live stream arrives.
    let n = live_wins(&mut receiver, &old[2..], &live);
    assert!(n <= JOIN_LOST_BOUND, "{n} live packets lost");
    assert_eq!(receiver.roc(), Some((240_200 >> 16) as u32));
}

#[test]
fn the_missed_packets_replayed_after_a_gap_do_not_hold_the_receiver() {
    let (mut sender, mut receiver) = pair(1000);
    sender.last = Some(999);
    for p in stream(&mut sender, 10) {
        let mut p = p;
        assert!(receiver.unprotect(&mut p).is_ok());
    }
    // 40,000 packets the receiver never got, captured by an attacker.
    let missed = stream(&mut sender, 40_000);
    let live = stream(&mut sender, 200);
    let n = live_wins(&mut receiver, &missed, &live);
    assert!(n <= LOST_BOUND, "{n} live packets lost");
}

#[test]
fn junk_every_15_packets_does_not_stop_recovery_from_a_gap() {
    let (mut sender, mut receiver) = pair(1000);
    sender.last = Some(999);
    let before_gap = stream(&mut sender, 10);
    for p in &before_gap {
        let mut p = p.clone();
        assert!(receiver.unprotect(&mut p).is_ok());
    }
    sender.last = Some(sender.index().unwrap() + 40_000);
    let live = stream(&mut sender, 2 * LOST_BOUND as u64);
    let mut first = None;
    for (k, l) in live.iter().enumerate() {
        if k % 15 == 14 {
            // A duplicate, a malformed datagram, a stranger's SSRC, in turn.
            let mut junk = match (k / 15) % 3 {
                0 => before_gap[9].clone(),
                1 => vec![0x40; 30],
                _ => {
                    let mut j = l.clone();
                    j[8] ^= 0xFF;
                    j
                }
            };
            assert!(receiver.unprotect(&mut junk).is_err());
        }
        let mut p = l.clone();
        if receiver.unprotect(&mut p).is_ok() {
            first.get_or_insert(k);
        }
    }
    assert!(first.is_some_and(|n| n <= LOST_BOUND), "{first:?}");
}

/// Live packets lost before a stream 1 << 16 packets on is followed. Bound
/// used with fixed seeds: P(more) = (15/16)^96, about 0.2 %.
const LOST_BOUND: usize = 96;
/// The same at a join (searched with probability 1/2 at first).
const JOIN_LOST_BOUND: usize = 32;

/// A receiver following a stream (a replayed one if `captured`, else the
/// real one, which then has a 40,000-packet gap), and an attacker who sends
/// 15 failing packets after each live one: garbage under the stream's SSRC,
/// and genuine packets from an older ROC. Returns the live packets lost.
fn interleaving_attack(seed: u64, captured: bool) -> usize {
    let mut sender = SrtpSender::new(SSRC).unwrap();
    sender.last = Some(99);
    let older = stream(&mut sender, 8);
    sender.last = Some((1 << 16) + 5_000);
    let followed = stream(&mut sender, 2);
    let replay = stream(&mut sender, 300);
    let jump = if captured { 210_000 } else { 40_000 };
    sender.last = Some(sender.index().unwrap() + jump);
    let live = stream(&mut sender, 300);
    // Following from the stream's packet 5,002 of ROC 1 (not just joined).
    assert_eq!(followed.len(), 2);
    let mut receiver = following(
        SrtpReceiver::seeded(sender.master_key(), SSRC, 0, 0, seed),
        (1 << 16) + 5_002,
    );
    let mut rng = Rng(seed | 1);
    let mut first = None;
    for (k, l) in live.iter().enumerate() {
        if captured {
            let mut r = replay[k].clone();
            let _ = receiver.unprotect(&mut r);
        }
        let mut p = l.clone();
        if receiver.unprotect(&mut p).is_ok() {
            first = Some(k);
            break;
        }
        for j in 0..15 {
            let mut junk = if j % 2 == 0 {
                let (mut buf, len) = rtp(rng.next() as u16, &payload(j), &[], None);
                for b in &mut buf[len..] {
                    *b = rng.next() as u8;
                }
                buf
            } else {
                older[(j % 8) as usize].clone()
            };
            let got = receiver.unprotect(&mut junk);
            assert!(
                matches!(got, Err(Refused::Forged | Refused::IndexOutOfRange)),
                "{got:?}"
            );
        }
    }
    first.expect("never recovered")
}

#[test]
fn the_interleaving_attack_does_not_prevent_recovery() {
    for captured in [true, false] {
        let lost = interleaving_attack(7, captured);
        assert!(lost <= LOST_BOUND, "captured {captured}: {lost} lost");
    }
}

#[test]
fn live_packets_lost_to_the_attack_average_16_over_many_seeds() {
    // Geometric with p = 1/16 (the searched packet held and counted):
    // mean 16, standard deviation about 15.5; over 200 seeds the mean's is
    // about 1.1, so 16 +- 4 holds but for a 1-in-10^4 chance (and the seeds
    // are fixed, so the outcome never changes).
    let n = 200;
    let total: usize = (0..n)
        .map(|seed| interleaving_attack(1000 + seed, false))
        .sum();
    let mean = total as f64 / n as f64;
    assert!((12.0..=20.0).contains(&mean), "mean {mean}");
}

#[test]
fn a_joiner_given_many_rocs_still_stays_within_the_cost_bound() {
    let (mut sender, _) = pair(0);
    sender.last = Some((90 << 16) + 1);
    let mut receiver = receiver_for(sender.master_key(), SSRC, 0, 1000);
    for p in stream(&mut sender, 20) {
        let mut p = p;
        let before = receiver.tag_checks();
        assert_eq!(receiver.unprotect(&mut p), Err(Refused::Forged));
        let cost = receiver.tag_checks() - before;
        assert!((1..=MAX_TAG_CHECKS_PER_PACKET).contains(&cost), "{cost}");
    }
}

#[test]
fn a_failed_tag_check_leaves_the_buffer_untouched() {
    // The join and forward searches try one packet under several indices:
    // they rely on aes-gcm (0.11.1) checking the tag before it decrypts.
    let keys = rfc7714_keys();
    let sealed = hex(RFC7714_SEALED);
    for index in [0xf17b_u64, 0x1_f17b, 0x2_f17b] {
        let mut buf = sealed.clone();
        let ok = keys.open(RFC7714_SSRC, index, &mut buf, 12);
        assert_eq!(ok, index == 0xf17b);
        if !ok {
            assert_eq!(buf, sealed, "index {index:#x}: bytes changed");
        }
    }
}

#[test]
fn an_index_across_roc_zero_is_out_of_range() {
    let (mut sender, mut receiver) = pair(10);
    let mut p = sealed(&mut sender, 10, 0);
    assert!(receiver.unprotect(&mut p).is_ok());
    // SEQ far "behind" s_l = 10 in ROC 0 would be ROC 2^32 - 1.
    let (mut buf, len) = rtp(65_000, &payload(1), &[], None);
    buf.truncate(len + 16);
    let before = buf.clone();
    assert_eq!(receiver.unprotect(&mut buf), Err(Refused::IndexOutOfRange));
    assert_eq!(buf, before);
}

// ---------------------------------------------------------------------
// Hostile packets: defined errors, never a panic.

#[test]
fn malformed_packets_get_their_own_errors() {
    let (_, mut receiver) = pair(0);
    let ssrc = SSRC.to_be_bytes();
    let mut head = [
        0x80, 97, 0, 1, 0, 0, 0, 0, ssrc[0], ssrc[1], ssrc[2], ssrc[3],
    ];
    let cases: Vec<(Vec<u8>, Malformed)> = vec![
        (vec![], Malformed::ShorterThanHeader),
        (head[..11].to_vec(), Malformed::ShorterThanHeader),
        (
            {
                head[0] = 0x40;
                let v = head.to_vec();
                head[0] = 0x80;
                v
            },
            Malformed::NotVersion2,
        ),
        (
            {
                let mut v = head.to_vec();
                v[0] = 0x00;
                v.extend([0; 40]);
                v
            },
            Malformed::NotVersion2,
        ),
        (
            {
                let mut v = head.to_vec();
                v[0] = 0x8F;
                v.extend([0; 56]);
                v
            },
            Malformed::CsrcsBeyondPacket,
        ),
        (
            {
                let mut v = head.to_vec();
                v[0] = 0x90;
                v.extend([0xBE, 0xDE, 0]);
                v
            },
            Malformed::ExtensionBeyondPacket,
        ),
        (
            {
                let mut v = head.to_vec();
                v[0] = 0x90;
                v.extend([0xBE, 0xDE, 0xFF, 0xFF]);
                v.extend([0; 64]);
                v
            },
            Malformed::ExtensionBeyondPacket,
        ),
        (
            {
                let mut v = head.to_vec();
                v[0] = 0x90;
                v.extend([0xBE, 0xDE, 0, 2]);
                v.extend([0; 7]);
                v
            },
            Malformed::ExtensionBeyondPacket,
        ),
        (head.to_vec(), Malformed::NoRoomForTag),
        (
            {
                let mut v = head.to_vec();
                v.extend([0; 15]);
                v
            },
            Malformed::NoRoomForTag,
        ),
        (
            {
                let mut v = head.to_vec();
                v[0] = 0x81;
                v.extend([0; 19]);
                v
            },
            Malformed::NoRoomForTag,
        ),
    ];
    for (i, (mut p, why)) in cases.into_iter().enumerate() {
        let before = p.clone();
        assert_eq!(
            receiver.unprotect(&mut p),
            Err(Refused::Malformed(why)),
            "case {i}"
        );
        assert_eq!(p, before, "case {i}");
    }
    // A header and a tag, no payload, under a stranger's SSRC.
    let mut p = head.to_vec();
    p[8..12].copy_from_slice(&[9, 9, 9, 9]);
    p.extend([0; 16]);
    assert_eq!(
        receiver.unprotect(&mut p),
        Err(Refused::UnknownSsrc(0x0909_0909))
    );

    // The sender reads headers the same way.
    let (mut sender, _) = pair(0);
    let mut buf = [0u8; 64];
    buf[..12].copy_from_slice(&head);
    buf[0] = 0x8F;
    assert_eq!(
        sender.protect(&mut buf, 40),
        Err(ProtectError::Malformed(Malformed::CsrcsBeyondPacket))
    );
    assert_eq!(
        sender.protect(&mut buf, 11),
        Err(ProtectError::Malformed(Malformed::ShorterThanHeader))
    );
    assert_eq!(
        sender.protect(&mut buf, 65),
        Err(ProtectError::NoRoomForTag)
    );
}

#[test]
fn seeded_random_packets_never_panic_and_are_never_accepted() {
    let (mut sender, mut receiver) = pair(0);
    let good: Vec<Vec<u8>> = (0..64u64)
        .map(|i| {
            let ext = [1, 2, 3, 4];
            let (mut buf, len) = rtp(i as u16, &payload(i), &[5], Some(&ext));
            let n = sender.protect(&mut buf, len).unwrap();
            buf.truncate(n);
            buf
        })
        .collect();
    let mut rng = Rng(0x0dd_5eed);
    let mut accepted = 0;
    for round in 0..100_000u64 {
        let mut p = if round % 2 == 0 {
            // Bytes at random, with a likely-looking first octet now and then.
            let len = rng.below(120) as usize;
            let mut p: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            if len > 0 && rng.below(2) == 0 {
                p[0] = 0x80 | (p[0] & 0x3F);
            }
            if len >= 12 && rng.below(2) == 0 {
                p[8..12].copy_from_slice(&SSRC.to_be_bytes());
            }
            p
        } else {
            // A genuine packet cut short, lengthened, or with a few bytes
            // changed (CSRC count, extension length and all).
            let original = &good[rng.below(64) as usize];
            let mut p = original.clone();
            match rng.below(3) {
                0 => p.truncate(rng.below(p.len() as u64) as usize),
                1 => p.extend((0..1 + rng.below(8)).map(|_| rng.next() as u8)),
                _ => {
                    for _ in 0..1 + rng.below(3) {
                        let at = rng.below(p.len() as u64) as usize;
                        p[at] ^= 1 + rng.below(255) as u8;
                    }
                }
            }
            if p == *original {
                // Two changes that undid each other.
                continue;
            }
            p
        };
        if receiver.unprotect(&mut p).is_ok() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 0);
    // The genuine packets were never accepted before, so they pass now.
    for g in &good {
        let mut p = g.clone();
        assert!(receiver.unprotect(&mut p).is_ok());
    }
}

// ---------------------------------------------------------------------
// No allocation per packet.

#[test]
fn protect_and_unprotect_allocate_nothing() {
    use crate::send_session::tests::counting::{COUNTING, EVENTS};
    let (mut sender, mut receiver) = pair(65500);
    // Given a floor far off, so that every packet is tried under several.
    let mut joiner = receiver_for(sender.master_key(), SSRC, 100 << 16, 4);
    let (mut buf, len) = rtp(65_500, &[0x55; 1152], &[3], Some(&[9; 8]));
    let mut copy = [0u8; 2048];
    let mut copy2 = [0u8; 2048];
    let before = EVENTS.with(Cell::get);
    COUNTING.with(|c| c.set(true));
    for i in 0..3000u16 {
        buf[2..4].copy_from_slice(&65_500u16.wrapping_add(i).to_be_bytes());
        let n = sender.protect(&mut buf, len).unwrap();
        copy[..n].copy_from_slice(&buf[..n]);
        copy2[..n].copy_from_slice(&buf[..n]);
        let a = receiver.unprotect(&mut buf[..n]).is_ok();
        let b = receiver.unprotect(&mut copy[..n]) == Err(Refused::Duplicate);
        let c = joiner.unprotect(&mut copy2[..n]) == Err(Refused::Forged);
        if !(a && b && c) {
            COUNTING.with(|c| c.set(false));
            panic!("packet {i}: {a} {b} {c}");
        }
    }
    COUNTING.with(|c| c.set(false));
    assert_eq!(EVENTS.with(Cell::get) - before, 0, "allocated");
}
