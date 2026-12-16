// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The SRTP packet transform `AEAD_AES_128_GCM` (RFC 3711 with RFC 7714),
//! on its own: plain state over a caller's buffer, no I/O, no clock, and
//! no allocation per packet. A sender makes its own master key; a receiver
//! is given it (key management is a later stage). Nothing in a session uses
//! this module yet.
//!
//! What it does, by clause:
//!
//! * Session keys from a master key and a 96-bit master salt with the
//!   AES-CM PRF key derivation of RFC 3711 4.3.1 and 4.3.3, as RFC 7714
//!   section 11 requires, at key derivation rate 0 (derived once). The
//!   96-bit salt is padded on the right to the 112 bits that derivation
//!   expects, as RFC 7714 verified erratum 4938 says.
//! * The 12-octet IV of RFC 7714 8.1: the session salt XOR
//!   (0x0000 || SSRC || ROC || SEQ).
//! * The packet split of RFC 7714 8.2: the RTP header with its CSRCs and
//!   any header extension is associated data (authenticated, sent in
//!   clear); payload, padding and pad count are encrypted; the 16-octet
//!   tag follows (13.2: never truncated). No MKI, no SRTP auth tag, and no
//!   authentication-only mode: 8.2 says every SRTP packet is encrypted.
//!   Header extensions are not encrypted (RFC 6904 is not used).
//! * The 48-bit packet index `2^16 * ROC + SEQ` of RFC 3711 3.3.1: the
//!   sender keeps it; the receiver estimates it from ROC, the highest
//!   sequence number and SEQ with the algorithm of RFC 3711 Appendix A.
//! * A replay list of [`REPLAY_WINDOW`] indices as RFC 3711 3.3.2 asks
//!   (at least 64), as a fixed bitmap, moved only after a packet is
//!   authenticated.
//!
//! # A sender cannot use an IV twice
//!
//! GCM under one key must never see one IV twice (RFC 7714 8.4; RFC 3711
//! 9.1). [`SrtpSender`] makes that impossible rather than asking for care:
//!
//! * It draws its own master key and salt from the system's random source
//!   when it is made. No sender is made from key bytes (only a receiver
//!   is, from what key management carries), so no two senders share a key
//!   (barring a 2^-128 coincidence).
//! * It owns the stream's one SSRC and refuses a packet with another.
//! * It owns the packet index. The first packet fixes it (ROC 0, RFC 3711
//!   3.3.1); each later one must carry exactly the next sequence number
//!   (ROC moves on when it wraps), or it is refused untouched.
//! * It stops at index 2^48 - 1, the last one: RFC 7714 sections 10 and 12
//!   give 2^48 SRTP packets as the most one key may protect, and
//!   13.1 says processing stops before the index cycles. Since the index
//!   starts below 2^16 and only rises, it never cycles and never exceeds
//!   2^48 packets.
//!
//! # Copies from two legs, replays and forgeries
//!
//! [`SrtpReceiver::unprotect`] checks the tag before it judges a replay,
//! so its refusals say what a packet was: [`Refused::Forged`] (the tag
//! failed), [`Refused::Duplicate`] (authentic, and its index was already
//! accepted), [`Refused::TooOld`] (authentic, behind the window). RFC 3711
//! 3.3 step 5 checks the replay list first; the packet is discarded either
//! way, and the order here only costs a tag check on a replayed packet. So one receiver can
//! be fed the copies of an ST 2022-7 pair from both legs: the first copy
//! of each packet is accepted, the second is a `Duplicate`, and a forgery
//! on either leg is `Forged`, never a duplicate, even when it carries an
//! index already seen. (An attacker who replays a genuine packet inside
//! the window gets `Duplicate`: the same bytes as a second leg's copy, and
//! as harmless.) A receiver per leg works as well: each accepts its own
//! copy once and the merger counts the second as a copy.
//!
//! # Finding the index: the highest verified index wins
//!
//! A receiver joining a running stream is given the stream's index at the
//! time (ROC and SEQ) by key management (RFC 3711 3.3.1): its floor. Each
//! packet is tried under the floor's ROC and a few after it, never below
//! the floor. A packet that verifies is held ([`Refused::Unconfirmed`]);
//! the index is fixed only when a second packet continues it (within
//! [`CONFIRM_WITHIN`]), and of two that do not, the higher is held.
//!
//! That alone does not stop a replay: an attacker with no key can send two
//! consecutive old packets above a stale floor, and then the rest of the
//! old stream in order, all of it genuine. So the rule once following is
//! that the highest verified index wins. A packet that fails the ordinary
//! estimate (RFC 3711 Appendix A) is also tried under the 6 ROCs ahead of
//! the receiver's (a forward search) with probability 1/16, decided by
//! the receiver's own secret coin (AES-128 under a key from the system's
//! random source, on a counter), so an attacker can neither predict nor
//! steer which packets are searched: sending failing packets of its own
//! around each live one only uses up tosses, each an independent coin.
//! Accepted packets and junk (malformed datagrams, other SSRCs,
//! duplicates) toss nothing. One that verifies ahead is held; the next
//! packet that continues it moves the receiver forward, and the replayed
//! stream then falls behind and no longer verifies. For the first
//! [`JOIN_EAGER_PACKETS`] failing packets after a join the probability is
//! 1/2.
//!
//! What it costs, and what it does not do:
//!
//! * A real gap of more than 2^15 packets (4 s at 8000 packets per
//!   second, 33 s at 1000; tested at 40,000), or a stream replayed to a
//!   following receiver, costs `n` live packets before it follows the
//!   live stream again, `n` geometric: each live packet is searched with
//!   probability 1/16, the one found is held and the next is accepted. So
//!   the expectation is 16 lost (2 ms at 8000 packets per second, 16 ms at
//!   1000), P(n > k) = (15/16)^k (about 0.2 % past 96), whatever an
//!   attacker sends meanwhile. After a join, with no attacker's packets
//!   using up the eager tosses: expectation 2, P(n > k) = 2^-k for k up to
//!   32; with them, no worse than the 1/16 case after the eager span.
//! * Cost: any packet costs at most [`MAX_TAG_CHECKS_PER_PACKET`] = 8
//!   AES-GCM tag checks. A following receiver flooded with forgeries
//!   spends on each one check (the estimate), plus one while a packet
//!   ahead is held (its continuation), plus the rest up to 8 on the 1 in
//!   16 searched: expected 23 per 16 forgeries (about 1.44 each) with
//!   nothing held, 38 per 16 (about 2.4 each) while something is held, and
//!   for the 32 eager packets after a join at most 8 each. The coin costs
//!   one AES block per failing packet. The index only moves forward, and
//!   only on verified packets.
//! * An attacker who can delay or drop traffic can always deny service;
//!   none of this helps against that.
//! * Freshness: SRTP does not provide it. A receiver that hears no live
//!   packet at all (the sender is off, or its packets are dropped) will
//!   accept a whole old stream replayed to it. The receive session that
//!   wires this in (Stage 4) MUST check each accepted packet's
//!   authenticated RTP timestamp against PTP time and refuse packets
//!   outside its bound, as it already refuses packets whose timestamps
//!   disagree with the description by more than its bound.
//!
//! The wiring stage should also count `Forged` and `Unconfirmed` apart,
//! and call [`SrtpReceiver::rejoin`] with each fresh floor from key
//! management.

// Built and tested on its own in this stage (Stage 1 of the authenticated
// audio work). The send session takes it in Stage 3 and the receive
// session in Stage 4; until then nothing outside the tests calls it.
#![cfg_attr(not(test), allow(dead_code))]

use aes::cipher::BlockCipherEncrypt;
use aes_gcm::{AeadInOut, Aes128Gcm, KeyInit};
use zeroize::Zeroize;

/// Master key length for `AEAD_AES_128_GCM` (RFC 7714 12, Table 2).
pub(crate) const MASTER_KEY_LEN: usize = 16;
/// Master salt length (RFC 7714 12, Table 2: 96 bits).
pub(crate) const MASTER_SALT_LEN: usize = 12;
/// The AEAD tag (RFC 7714 10 and 13.2: 16 octets, never truncated).
pub(crate) const TAG_LEN: usize = 16;
/// The last packet index one key may protect (RFC 3711 3.3.1; RFC 7714
/// 10 and 12, Table 2: at most 2^48 SRTP packets).
pub(crate) const MAX_INDEX: u64 = (1 << 48) - 1;
/// The replay window, in packets (RFC 3711 3.3.2: at least 64): 128 ms at
/// 8000 packets per second, 1 s at 1000.
pub(crate) const REPLAY_WINDOW: u64 = 1024;
/// The most AES-GCM tag checks one received packet may cost.
pub(crate) const MAX_TAG_CHECKS_PER_PACKET: u64 = 8;
/// A following receiver searches ahead on a packet that fails the
/// ordinary estimate with probability 1 in this, by its secret coin.
pub(crate) const SEARCH_ONE_IN: u8 = 16;
/// After a join, the next this-many packets that fail the estimate are
/// searched with probability 1 in [`JOIN_SEARCH_ONE_IN`] instead.
pub(crate) const JOIN_EAGER_PACKETS: u32 = 32;
/// See [`JOIN_EAGER_PACKETS`].
pub(crate) const JOIN_SEARCH_ONE_IN: u8 = 2;

/// The fixed RTP header (RFC 3550 5.1).
const RTP_HEADER_LEN: usize = 12;

/// Why a packet's RTP header could not be read (RFC 3550 5.1, 5.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Malformed {
    /// Shorter than the 12-octet fixed header.
    ShorterThanHeader,
    /// The version field is not 2.
    NotVersion2,
    /// The CSRC count reaches past the end of the packet.
    CsrcsBeyondPacket,
    /// The header extension (its 4-octet head or its length) reaches past
    /// the end of the packet.
    ExtensionBeyondPacket,
    /// Too short to hold the header and a 16-octet tag.
    NoRoomForTag,
}

/// A master key and master salt. Wiped when dropped; never printed (no
/// `Debug`, no `Display`).
pub(crate) struct MasterKey {
    key: [u8; MASTER_KEY_LEN],
    salt: [u8; MASTER_SALT_LEN],
}

impl MasterKey {
    /// A key received from key management, for a receiver. A sender never
    /// takes one: it makes its own ([`SrtpSender::new`]).
    pub(crate) fn from_bytes(key: &[u8; MASTER_KEY_LEN], salt: &[u8; MASTER_SALT_LEN]) -> Self {
        Self {
            key: *key,
            salt: *salt,
        }
    }

    /// A fresh key and salt from the system's random source (RFC 3711
    /// 4.3.1: the master key and salt MUST be random).
    fn generate() -> Result<Self, KeyError> {
        let mut key = Self {
            key: [0; MASTER_KEY_LEN],
            salt: [0; MASTER_SALT_LEN],
        };
        getrandom::fill(&mut key.key).map_err(KeyError)?;
        getrandom::fill(&mut key.salt).map_err(KeyError)?;
        Ok(key)
    }

    /// The key's bytes, for key management to carry.
    pub(crate) fn key(&self) -> &[u8; MASTER_KEY_LEN] {
        &self.key
    }

    /// The salt's bytes, for key management to carry.
    pub(crate) fn salt(&self) -> &[u8; MASTER_SALT_LEN] {
        &self.salt
    }
}

impl Drop for MasterKey {
    fn drop(&mut self) {
        // RFC 7714 13.1: keys erased when no longer needed.
        self.key.zeroize();
        self.salt.zeroize();
    }
}

/// The system's random source failed to give a key.
#[derive(Debug)]
pub(crate) struct KeyError(getrandom::Error);

impl core::fmt::Display for KeyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "no random master key: {}", self.0)
    }
}

/// Why [`SrtpSender::protect`] refused a packet. The buffer is untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtectError {
    /// The RTP header could not be read.
    Malformed(Malformed),
    /// The packet's SSRC is not this sender's.
    WrongSsrc { expected: u32, found: u32 },
    /// The packet's sequence number is not the next one.
    NotNext { expected: u16, found: u16 },
    /// The key has protected its last index (2^48 - 1).
    KeyExhausted,
    /// The buffer has no room for the 16-octet tag after the packet.
    NoRoomForTag,
}

/// The sending side of one SRTP stream (one SSRC, one key of its own).
pub(crate) struct SrtpSender {
    master: MasterKey,
    keys: SessionKeys,
    ssrc: u32,
    /// The index of the last packet protected.
    last: Option<u64>,
}

impl SrtpSender {
    /// A sender for `ssrc` with a fresh master key and salt from the
    /// system's random source, its session keys derived once (key
    /// derivation rate 0).
    pub(crate) fn new(ssrc: u32) -> Result<Self, KeyError> {
        let master = MasterKey::generate()?;
        let keys = SessionKeys::derive(&master);
        Ok(Self::from_parts(master, keys, ssrc))
    }

    fn from_parts(master: MasterKey, keys: SessionKeys, ssrc: u32) -> Self {
        Self {
            master,
            keys,
            ssrc,
            last: None,
        }
    }

    /// The master key, for key management to give the receivers.
    pub(crate) fn master_key(&self) -> &MasterKey {
        &self.master
    }

    /// The SSRC this sender protects.
    pub(crate) fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// The rollover counter of the last packet protected (0 before the
    /// first), for key management to give a joining receiver.
    pub(crate) fn roc(&self) -> u32 {
        (self.last.unwrap_or(0) >> 16) as u32
    }

    /// The index of the last packet protected, for key management to give
    /// a joining receiver as its floor.
    pub(crate) fn index(&self) -> Option<u64> {
        self.last
    }

    /// Protects the RTP packet `buf[..len]` in place: the payload is
    /// encrypted and the tag written at `buf[len..len + 16]`. Returns the
    /// SRTP packet's length, `len + 16`. On error nothing is written.
    pub(crate) fn protect(&mut self, buf: &mut [u8], len: usize) -> Result<usize, ProtectError> {
        let total = match len.checked_add(TAG_LEN) {
            Some(total) if total <= buf.len() => total,
            _ => return Err(ProtectError::NoRoomForTag),
        };
        let header = parse_header(&buf[..len]).map_err(ProtectError::Malformed)?;
        if header.ssrc != self.ssrc {
            return Err(ProtectError::WrongSsrc {
                expected: self.ssrc,
                found: header.ssrc,
            });
        }
        // RFC 3711 3.3.1: ROC starts at 0 and moves on when SEQ wraps, so
        // the index is the last one plus one; RFC 7714 8.4: the SRTP
        // implementation checks the (ROC, SEQ) it is given.
        let index = match self.last {
            None => u64::from(header.seq),
            Some(MAX_INDEX) => return Err(ProtectError::KeyExhausted),
            Some(last) => {
                let next = last + 1;
                if header.seq != next as u16 {
                    return Err(ProtectError::NotNext {
                        expected: next as u16,
                        found: header.seq,
                    });
                }
                next
            }
        };
        if !self
            .keys
            .seal(self.ssrc, index, &mut buf[..total], header.len, len)
        {
            // Only a length beyond GCM's limits (RFC 7714 10) gets here,
            // and nothing was written.
            return Err(ProtectError::NoRoomForTag);
        }
        self.last = Some(index);
        Ok(total)
    }
}

/// A packet [`SrtpReceiver::unprotect`] authenticated, decrypted in place
/// and accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unprotected {
    /// The RTP packet's length: `buf[..len]` is the plain RTP packet.
    pub(crate) len: usize,
    /// Its 48-bit packet index.
    pub(crate) index: u64,
}

/// Why [`SrtpReceiver::unprotect`] refused a packet. Each is discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The RTP header could not be read. Buffer untouched.
    Malformed(Malformed),
    /// Another SSRC than this receiver's. Buffer untouched.
    UnknownSsrc(u32),
    /// The tag did not verify: not from a holder of the key, or altered.
    /// Buffer untouched.
    Forged,
    /// Authentic, and its index was already accepted: a second leg's
    /// copy, or a replay inside the window. The buffer holds its
    /// decrypted payload, to be ignored.
    Duplicate,
    /// Authentic, but behind the replay window. Decrypted, to be ignored.
    TooOld,
    /// The estimated index would take the ROC across 0 (RFC 7714 13.1):
    /// never one this key protects. Buffer untouched.
    IndexOutOfRange,
    /// Authentic, but found while the index is being searched for, and
    /// held until a second packet confirms it. Decrypted, to be ignored.
    Unconfirmed,
}

/// The receiving side of one SRTP stream.
pub(crate) struct SrtpReceiver {
    keys: SessionKeys,
    ssrc: u32,
    window: ReplayWindow,
    /// While set, the receiver is joining: the index is searched for from
    /// a floor (on [`Self::new`] and [`Self::rejoin`]).
    search: Option<Search>,
    /// Packets failing the estimate that are still searched with the
    /// join's higher probability.
    eager: u32,
    /// While following: a verified index ahead of the stream, held until
    /// a second packet continues it.
    ahead: Option<u64>,
    /// AES-GCM tag checks made, all packets together.
    opens: u64,
    /// The receiver's own secret coin: AES-128 under a key from the
    /// system's random source, never shown (wiped on drop by `aes`'s
    /// `zeroize` feature), encrypting a counter.
    coin: aes::Aes128,
    /// Coins tossed so far: the counter the coin encrypts.
    tosses: u64,
}

/// A join: candidate indices carry the packet's SEQ under a ROC from
/// `floor`'s up to `rocs_ahead` after it, and are never below `floor`. One
/// that verifies is held (`held`) until a second packet confirms it by
/// continuing it; of two that do not, the higher is held.
#[derive(Clone, Copy)]
struct Search {
    floor: u64,
    rocs_ahead: u32,
    held: Option<u64>,
}

/// How far past a held index a packet may be and still confirm it.
pub(crate) const CONFIRM_WITHIN: u64 = 64;
/// ROCs past the current one a forward search tries: with the ordinary
/// estimate and the held continuation, within
/// [`MAX_TAG_CHECKS_PER_PACKET`]. Covers a jump of at least 5 * 2^16
/// packets (41 s at 8000 packets per second, 327 s at 1000).
const FORWARD_ROCS: u32 = 6;

impl SrtpReceiver {
    /// A receiver for `ssrc` under `key`. Key management gives the
    /// stream's index at the time (`floor`: its ROC and SEQ, RFC 3711
    /// 3.3.1) and how many wraps may have passed since (`rocs_ahead`).
    /// Packets are tried under the floor's ROC and those after it (within
    /// [`MAX_TAG_CHECKS_PER_PACKET`]), never below the floor; the first
    /// that verifies is held ([`Refused::Unconfirmed`]) and the index is
    /// fixed when a second one continues it. Of two that verify and do not
    /// continue each other, the higher is held.
    ///
    /// TODO(stage 4): SRTP gives no freshness. A receiver that hears no
    /// live packet (the sender is off) accepts a replayed old stream. The
    /// receive session must check each accepted packet's authenticated
    /// RTP timestamp against PTP time and refuse what is out of its bound
    /// (as it already does for timestamps that disagree with the
    /// description), and count those apart.
    pub(crate) fn new(
        key: &MasterKey,
        ssrc: u32,
        floor: u64,
        rocs_ahead: u32,
    ) -> Result<Self, KeyError> {
        let mut coin_key = [0u8; 16];
        getrandom::fill(&mut coin_key).map_err(KeyError)?;
        let receiver =
            Self::from_keys(SessionKeys::derive(key), ssrc, floor, rocs_ahead, &coin_key);
        coin_key.zeroize();
        Ok(receiver)
    }

    /// As [`Self::new`], with the coin's key given: for tests only, so
    /// that a test's coin tosses repeat.
    #[cfg(test)]
    fn seeded(key: &MasterKey, ssrc: u32, floor: u64, rocs_ahead: u32, seed: u64) -> Self {
        let mut coin_key = [0u8; 16];
        coin_key[8..].copy_from_slice(&seed.to_be_bytes());
        Self::from_keys(SessionKeys::derive(key), ssrc, floor, rocs_ahead, &coin_key)
    }

    fn from_keys(
        keys: SessionKeys,
        ssrc: u32,
        floor: u64,
        rocs_ahead: u32,
        coin_key: &[u8; 16],
    ) -> Self {
        let mut receiver = Self {
            keys,
            ssrc,
            window: ReplayWindow::new(),
            search: None,
            eager: 0,
            ahead: None,
            opens: 0,
            coin: aes::Aes128::new(coin_key.into()),
            tosses: 0,
        };
        receiver.rejoin(floor, rocs_ahead);
        receiver
    }

    /// Searches for the index again, from a new floor (fresh key
    /// management), keeping the replay list.
    pub(crate) fn rejoin(&mut self, floor: u64, rocs_ahead: u32) {
        self.search = Some(Search {
            floor: floor.min(MAX_INDEX),
            rocs_ahead,
            held: None,
        });
    }

    /// AES-GCM tag checks made so far, for the cost bound.
    pub(crate) fn tag_checks(&self) -> u64 {
        self.opens
    }

    /// The ROC of the highest index accepted, once one has been.
    pub(crate) fn roc(&self) -> Option<u32> {
        self.window.highest.map(|h| (h >> 16) as u32)
    }

    /// Authenticates and decrypts the SRTP packet `buf` (the whole
    /// datagram) in place (RFC 3711 3.3, receiver steps; RFC 7714 8). At
    /// most [`MAX_TAG_CHECKS_PER_PACKET`] tag checks, whatever the packet.
    pub(crate) fn unprotect(&mut self, buf: &mut [u8]) -> Result<Unprotected, Refused> {
        let header = parse_header(buf).map_err(Refused::Malformed)?;
        if buf.len() < header.len + TAG_LEN {
            return Err(Refused::Malformed(Malformed::NoRoomForTag));
        }
        if header.ssrc != self.ssrc {
            return Err(Refused::UnknownSsrc(header.ssrc));
        }
        match self.search {
            Some(search) => self.joining(search, header, buf),
            None => self.following(header, buf),
        }
    }

    /// Following the stream: RFC 3711 Appendix A's estimate, one tag check.
    /// For a packet that fails it: while a verified index ahead is held,
    /// its continuation is tried (one more check); and on a toss of the
    /// secret coin (1 in 16, or 1 in 2 just after a join) it is also tried
    /// under the ROCs ahead (a forward search). The highest verified index
    /// wins: a stream ahead of the one followed, confirmed by two packets,
    /// is moved to, whatever was accepted meanwhile.
    fn following(&mut self, header: Header, buf: &mut [u8]) -> Result<Unprotected, Refused> {
        let mut tried = [u64::MAX; MAX_TAG_CHECKS_PER_PACKET as usize];
        let mut checks = 0usize;
        let estimate = self.estimate(header);
        if let Some(index) = estimate {
            tried[checks] = index;
            checks += 1;
            if self.open(index, header, buf) {
                let result = self.commit(index, buf.len());
                if result.is_ok() && self.ahead.is_some_and(|a| index >= a) {
                    self.ahead = None;
                }
                return result;
            }
        }
        let highest = self.window.highest.unwrap_or(0);
        if let Some(held) = self.ahead {
            let roc = (held >> 16) as u32;
            if let Some(index) =
                index_of(roc, estimate_roc(roc, held as u16, header.seq), header.seq)
            {
                if !tried.contains(&index) && index > highest && index <= MAX_INDEX {
                    tried[checks] = index;
                    checks += 1;
                    if self.open(index, header, buf) {
                        return self.found_ahead(index, held, buf.len());
                    }
                }
            }
        }
        let one_in = if self.eager > 0 {
            self.eager -= 1;
            JOIN_SEARCH_ONE_IN
        } else {
            SEARCH_ONE_IN
        };
        if self.toss(one_in) {
            let roc = (highest >> 16) as u32;
            let candidates = (0..=FORWARD_ROCS)
                .map_while(|k| roc.checked_add(k))
                .map(|v| (u64::from(v) << 16) | u64::from(header.seq));
            for index in candidates {
                if checks >= MAX_TAG_CHECKS_PER_PACKET as usize {
                    break;
                }
                if index <= highest || index > MAX_INDEX || tried.contains(&index) {
                    continue;
                }
                tried[checks] = index;
                checks += 1;
                if self.open(index, header, buf) {
                    return match self.ahead {
                        Some(held) => self.found_ahead(index, held, buf.len()),
                        None => {
                            self.ahead = Some(index);
                            Err(Refused::Unconfirmed)
                        }
                    };
                }
            }
        }
        Err(if estimate.is_none() && checks == 0 {
            Refused::IndexOutOfRange
        } else {
            Refused::Forged
        })
    }

    /// A verified `index` ahead of the stream while `held` is held: it
    /// confirms `held` if it continues it, and the receiver moves there;
    /// otherwise the higher of the two is held.
    fn found_ahead(&mut self, index: u64, held: u64, len: usize) -> Result<Unprotected, Refused> {
        if index == held {
            return Err(Refused::Duplicate);
        }
        if index > held && index - held <= CONFIRM_WITHIN {
            self.window.accept(held);
            self.ahead = None;
            return self.commit(index, len);
        }
        self.ahead = Some(held.max(index));
        Err(Refused::Unconfirmed)
    }

    /// The index Appendix A gives from the highest accepted, if any.
    fn estimate(&self, header: Header) -> Option<u64> {
        let highest = self.window.highest?;
        let roc = (highest >> 16) as u32;
        let v = estimate_roc(roc, highest as u16, header.seq);
        index_of(roc, v, header.seq)
    }

    /// Judged against the replay list, which only an authenticated packet
    /// moves (RFC 3711 3.3.2); RFC 3711 3.3.1's update of ROC and s_l is
    /// the highest index accepted.
    fn commit(&mut self, index: u64, len: usize) -> Result<Unprotected, Refused> {
        self.window.check(index)?;
        self.window.accept(index);
        Ok(Unprotected {
            len: len - TAG_LEN,
            index,
        })
    }

    /// A packet while joining. Tried, in order and within the cost bound:
    /// the estimate from the held index (the likely continuation), then
    /// each candidate from the floor's ROC on. Failed trials leave the
    /// buffer as it was (the AEAD checks the tag before it decrypts).
    fn joining(
        &mut self,
        mut search: Search,
        header: Header,
        buf: &mut [u8],
    ) -> Result<Unprotected, Refused> {
        let mut checks = 0u64;
        let mut tried = [u64::MAX; MAX_TAG_CHECKS_PER_PACKET as usize];
        let mut found = None;
        let continuation = search.held.and_then(|held| {
            let roc = (held >> 16) as u32;
            index_of(roc, estimate_roc(roc, held as u16, header.seq), header.seq)
        });
        let floor_roc = (search.floor >> 16) as u32;
        let candidates = continuation.into_iter().chain(
            (0..=search.rocs_ahead)
                .map_while(|k| floor_roc.checked_add(k))
                .map(|v| (u64::from(v) << 16) | u64::from(header.seq)),
        );
        for index in candidates {
            if checks >= MAX_TAG_CHECKS_PER_PACKET {
                break;
            }
            if index < search.floor || index > MAX_INDEX || tried.contains(&index) {
                continue;
            }
            tried[checks as usize] = index;
            checks += 1;
            if self.open(index, header, buf) {
                found = Some(index);
                break;
            }
        }
        let Some(index) = found else {
            return Err(if checks == 0 {
                Refused::IndexOutOfRange
            } else {
                Refused::Forged
            });
        };
        // Authentic. Already received (a second leg's copy, a replay)?
        self.window.check(index)?;
        match search.held {
            Some(held) if index == held => Err(Refused::Duplicate),
            Some(held) if index > held && index - held <= CONFIRM_WITHIN => {
                // Confirmed: both go into the replay list, the search ends
                // (only now, after the replay check passed). What was
                // confirmed may itself be a replay of old packets above a
                // stale floor, so packets that then fail the estimate are
                // searched ahead eagerly for a while.
                if self.window.check(held).is_ok() {
                    self.window.accept(held);
                }
                let result = self.commit(index, buf.len());
                self.search = None;
                self.ahead = None;
                self.eager = JOIN_EAGER_PACKETS;
                result
            }
            held => {
                // The first, or one that does not continue the held one:
                // the higher is held.
                search.held = Some(held.map_or(index, |held| held.max(index)));
                self.search = Some(search);
                Err(Refused::Unconfirmed)
            }
        }
    }

    /// The secret coin: true with probability 1 in `one_in` (16 or 2, so
    /// that it divides 256 and the octet is unbiased). AES-128 under the
    /// receiver's own random key, encrypting the count of tosses: the
    /// input is only a counter, so nothing in an attacker's packets enters
    /// it, and without the key its outputs cannot be predicted from the
    /// count or from earlier outcomes (AES as a pseudorandom permutation).
    /// An attacker can only choose how many tosses its packets use up, and
    /// each is an independent unknown coin.
    fn toss(&mut self, one_in: u8) -> bool {
        let mut block = u128::from(self.tosses).to_be_bytes();
        self.tosses += 1;
        self.coin.encrypt_block((&mut block).into());
        let heads = block[0] % one_in == 0;
        block.zeroize();
        heads
    }

    /// One tag check (and, on success, decryption) under `index`.
    fn open(&mut self, index: u64, header: Header, buf: &mut [u8]) -> bool {
        self.opens += 1;
        self.keys.open(self.ssrc, index, buf, header.len)
    }
}

/// The session encryption key (as an AES-GCM instance, wiped on drop by
/// the crate's `zeroize` feature) and session salt.
struct SessionKeys {
    aead: Aes128Gcm,
    salt: [u8; MASTER_SALT_LEN],
}

impl SessionKeys {
    /// RFC 3711 4.3.1 for RFC 7714 11: the session encryption key (label
    /// 0x00, 128 bits) and session salt (label 0x02, 96 bits). The 96-bit
    /// master salt is padded with 16 zero bits on the right to make the
    /// 112-bit salt the KDF expects (RFC 7714 verified erratum 4938).
    fn derive(master: &MasterKey) -> Self {
        let mut salt = [0u8; 14];
        salt[..MASTER_SALT_LEN].copy_from_slice(&master.salt);
        let mut key = [0u8; MASTER_KEY_LEN];
        let mut session_salt = [0u8; MASTER_SALT_LEN];
        kdf(&master.key, &salt, LABEL_ENCRYPTION, &mut key);
        kdf(&master.key, &salt, LABEL_SALT, &mut session_salt);
        let keys = Self::from_session(&key, &session_salt);
        salt.zeroize();
        key.zeroize();
        session_salt.zeroize();
        keys
    }

    /// From a session key and salt as they are, as RFC 7714 16 gives them.
    fn from_session(key: &[u8; 16], salt: &[u8; MASTER_SALT_LEN]) -> Self {
        Self {
            aead: Aes128Gcm::new(key.into()),
            salt: *salt,
        }
    }

    /// RFC 7714 8.2: `buf[..header]` is associated data, `buf[header..len]`
    /// is encrypted in place, and the tag goes to `buf[len..len + 16]`.
    /// The caller has checked `header <= len` and `len + 16 <= buf.len()`.
    fn seal(&self, ssrc: u32, index: u64, buf: &mut [u8], header: usize, len: usize) -> bool {
        let iv = iv(&self.salt, ssrc, index);
        let (packet, rest) = buf.split_at_mut(len);
        let (aad, plaintext) = packet.split_at_mut(header);
        match self
            .aead
            .encrypt_inout_detached((&iv).into(), aad, plaintext.into())
        {
            Ok(tag) => {
                rest[..TAG_LEN].copy_from_slice(&tag);
                true
            }
            Err(_) => false,
        }
    }

    /// The other way: the last 16 octets of `buf` are the tag; on success
    /// `buf[header..buf.len() - 16]` is decrypted in place, on failure
    /// nothing changes (the crate checks the tag, in constant time, before
    /// it decrypts). The caller has checked `header + 16 <= buf.len()`.
    fn open(&self, ssrc: u32, index: u64, buf: &mut [u8], header: usize) -> bool {
        let iv = iv(&self.salt, ssrc, index);
        let (packet, tag) = buf.split_at_mut(buf.len() - TAG_LEN);
        let (aad, ciphertext) = packet.split_at_mut(header);
        let Ok(tag) = <&[u8; TAG_LEN]>::try_from(&*tag) else {
            return false;
        };
        self.aead
            .decrypt_inout_detached((&iv).into(), aad, ciphertext.into(), tag.into())
            .is_ok()
    }
}

impl Drop for SessionKeys {
    fn drop(&mut self) {
        self.salt.zeroize();
    }
}

/// RFC 3711 4.3.1's labels for SRTP.
const LABEL_ENCRYPTION: u8 = 0x00;
const LABEL_SALT: u8 = 0x02;

/// RFC 3711 3.3.2's replay list as a sliding bitmap: bit `k` stands for
/// index `highest - k`. Fixed memory: 128 octets.
struct ReplayWindow {
    highest: Option<u64>,
    bits: [u64; (REPLAY_WINDOW / 64) as usize],
}

impl ReplayWindow {
    fn new() -> Self {
        Self {
            highest: None,
            bits: [0; (REPLAY_WINDOW / 64) as usize],
        }
    }

    /// Whether `index` may be accepted (RFC 3711 3.3.2): ahead of the
    /// window, or inside it and not yet received.
    fn check(&self, index: u64) -> Result<(), Refused> {
        let Some(highest) = self.highest else {
            return Ok(());
        };
        if index > highest {
            return Ok(());
        }
        let age = highest - index;
        if age >= REPLAY_WINDOW {
            return Err(Refused::TooOld);
        }
        if self.bits[(age / 64) as usize] & (1 << (age % 64)) != 0 {
            return Err(Refused::Duplicate);
        }
        Ok(())
    }

    /// Records `index` as received and authenticated, moving the window
    /// ahead first if it is the newest. Call only after [`Self::check`].
    fn accept(&mut self, index: u64) {
        let highest = match self.highest {
            Some(highest) if index <= highest => highest,
            Some(highest) => {
                self.shift(index - highest);
                index
            }
            None => index,
        };
        self.highest = Some(highest);
        let age = highest - index;
        self.bits[(age / 64) as usize] |= 1 << (age % 64);
    }

    /// Ages every entry by `n`.
    fn shift(&mut self, n: u64) {
        let words = self.bits.len();
        if n >= REPLAY_WINDOW {
            self.bits = [0; (REPLAY_WINDOW / 64) as usize];
            return;
        }
        let by_words = (n / 64) as usize;
        let by_bits = (n % 64) as u32;
        for i in (0..words).rev() {
            let mut word = 0;
            if i >= by_words {
                word = self.bits[i - by_words] << by_bits;
                if by_bits > 0 && i > by_words {
                    word |= self.bits[i - by_words - 1] >> (64 - by_bits);
                }
            }
            self.bits[i] = word;
        }
    }
}

/// What the transform needs of an RTP header.
#[derive(Clone, Copy)]
struct Header {
    /// Its length: the fixed header, the CSRCs and any extension.
    len: usize,
    seq: u16,
    ssrc: u32,
}

/// Reads the RTP header (RFC 3550 5.1; the extension, 5.3.1): bounds
/// checked against `packet`, so a hostile packet gets an error, never a
/// panic.
fn parse_header(packet: &[u8]) -> Result<Header, Malformed> {
    let Some(fixed) = packet.get(..RTP_HEADER_LEN) else {
        return Err(Malformed::ShorterThanHeader);
    };
    if fixed[0] >> 6 != 2 {
        return Err(Malformed::NotVersion2);
    }
    let csrcs = usize::from(fixed[0] & 0x0F);
    let mut len = RTP_HEADER_LEN + 4 * csrcs;
    if packet.len() < len {
        return Err(Malformed::CsrcsBeyondPacket);
    }
    if fixed[0] & 0x10 != 0 {
        let Some(ext) = packet.get(len..len + 4) else {
            return Err(Malformed::ExtensionBeyondPacket);
        };
        len += 4 + 4 * usize::from(u16::from_be_bytes([ext[2], ext[3]]));
        if packet.len() < len {
            return Err(Malformed::ExtensionBeyondPacket);
        }
    }
    Ok(Header {
        len,
        seq: u16::from_be_bytes([fixed[2], fixed[3]]),
        ssrc: u32::from_be_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]),
    })
}

/// RFC 7714 8.1: the 12-octet IV is the session salt XOR
/// (0x0000 || SSRC || ROC || SEQ); ROC || SEQ is the 48-bit index.
fn iv(salt: &[u8; MASTER_SALT_LEN], ssrc: u32, index: u64) -> [u8; 12] {
    let mut iv = [0u8; 12];
    iv[2..6].copy_from_slice(&ssrc.to_be_bytes());
    iv[6..12].copy_from_slice(&index.to_be_bytes()[2..8]);
    for (a, b) in iv.iter_mut().zip(salt) {
        *a ^= b;
    }
    iv
}

/// RFC 3711 4.1.1's keystream: E(k, IV) || E(k, IV + 1 mod 2^128) || ...,
/// truncated to `out`. At most 2^16 blocks for one IV (4.1.1), which the
/// callers keep to (key derivation takes one or two).
fn aes_cm_keystream(key: &[u8; 16], iv: &[u8; 16], out: &mut [u8]) {
    debug_assert!(out.len() <= 16 << 16, "RFC 3711 4.1.1: at most 2^16 blocks");
    let cipher = aes::Aes128::new(key.into());
    let start = u128::from_be_bytes(*iv);
    let mut block = [0u8; 16];
    for (j, chunk) in out.chunks_mut(16).enumerate() {
        block = start.wrapping_add(j as u128).to_be_bytes();
        cipher.encrypt_block((&mut block).into());
        chunk.copy_from_slice(&block[..chunk.len()]);
    }
    block.zeroize();
}

/// RFC 3711 4.3.1 at key derivation rate 0, with 4.3.3's PRF: `r` is 0,
/// `key_id = label || r` (56 bits), `x = key_id XOR master_salt` with
/// their least significant bits aligned, and the output is the AES-CM
/// keystream under the master key from IV `x * 2^16`, truncated to `out`.
fn kdf(master_key: &[u8; 16], master_salt: &[u8; 14], label: u8, out: &mut [u8]) {
    // x is 112 bits: the salt, with the label 7 octets from its end (6
    // octets of r, all 0, after it). x * 2^16 puts two zero octets after.
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(master_salt);
    iv[14 - 7] ^= label;
    aes_cm_keystream(master_key, &iv, out);
    iv.zeroize();
}

/// RFC 3711 Appendix A, with its signed arithmetic: the ROC `v` of a
/// packet with sequence number `seq`, from the receiver's ROC and highest
/// sequence number `s_l`, chosen from ROC - 1, ROC, ROC + 1 (mod 2^32).
fn estimate_roc(roc: u32, s_l: u16, seq: u16) -> u32 {
    let (s_l, seq) = (i32::from(s_l), i32::from(seq));
    if s_l < 32_768 {
        if seq - s_l > 32_768 {
            roc.wrapping_sub(1)
        } else {
            roc
        }
    } else if s_l - 32_768 > seq {
        roc.wrapping_add(1)
    } else {
        roc
    }
}

/// The index `2^16 * v + SEQ`, or `None` where `v` wrapped across 0 from
/// `roc`: the index would cycle, which RFC 7714 13.1 forbids, and no
/// packet of this key carries it.
fn index_of(roc: u32, v: u32, seq: u16) -> Option<u64> {
    let wrapped = (roc == 0 && v == u32::MAX) || (roc == u32::MAX && v == 0);
    (!wrapped).then(|| (u64::from(v) << 16) | u64::from(seq))
}

// Key management for it (Stage 2): not yet used by any session either.
mod base64;
pub(crate) mod keyfile;
pub(crate) mod mikey;
pub(crate) mod sdp_auth;

#[cfg(test)]
mod tests;
