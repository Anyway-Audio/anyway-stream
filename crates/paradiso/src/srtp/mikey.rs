// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The subset of MIKEY (RFC 3830) that carries a protected stream's
//! master key to its receivers: the pre-shared key method (3.1), one way
//! (no verification message), one message shape, built and read with no
//! I/O and no clock of its own (the caller gives the time).
//!
//! The initiator's message (I_MESSAGE), in this order:
//!
//! * HDR (6.1): version 1, data type pre-shared (0), V 0 (no answer
//!   wanted), PRF MIKEY-1 (0), a fresh random CSB ID, one crypto session
//!   mapped by SRTP-ID (6.1.1): policy 0, the stream's SSRC and its
//!   current ROC, so a receiver can join a stream already running.
//! * T (6.6): NTP-UTC, the time of building (4.2.8).
//! * RAND (6.11): 16 fresh random bytes.
//! * ID (6.7): the key's name as an NAI, so a receiver holding several
//!   keys picks the one meant.
//! * SP (6.10): SRTP policy 0 with AES-GCM (RFC 7714 14.3), a 16-byte
//!   session key and a 16-byte AEAD tag (RFC 7714 15), PRF AES-CM, key
//!   derivation rate 0: `AEAD_AES_128_GCM`, the transform of the parent
//!   module.
//! * KEMAC (6.2): one key data sub-payload (6.13) of type TEK+SALT, KV
//!   Null, holding the master key and master salt, encrypted with AES-CM
//!   (4.2.3) under keys derived from the pre-shared key (4.1.4), then
//!   HMAC-SHA-1-160 over the whole message (4.2.4, 5.2).
//!
//! A sender builds a new message, with a new CSB ID, RAND and T, for each
//! announcement, carrying the same master key: a receiver that missed the
//! first can read any later one. (An update message, 4.5, could not be
//! read by such a late joiner.)
//!
//! A receiver ([`MikeyReceiver`]) reads the payloads' lengths and types
//! only as far as needed to find the key's name, the CSB ID, the RAND and
//! the MAC, all bounded by [`MAX_MESSAGE`]; checks the MAC in constant
//! time; and only then trusts any field: the header's values, the
//! timestamp against its clock within [`SKEW_SECS`], a replay list of
//! (CSB ID, T) for that window (5.4) kept per stream (key name and SSRC),
//! the security policy (anything but `AEAD_AES_128_GCM` is refused by
//! name), then decrypts the key. Nothing it does allocates.
//!
//! No test vectors exist for MIKEY (RFC 3830 publishes none), and no
//! independent implementation has yet decoded a message built here: the
//! check against Wireshark's MIKEY dissector (`tshark -V`) is still owed,
//! as the tool was not installed where this was written. The layout is
//! checked field by field against the figures of RFC 3830 section 6 only.
//!
//! The replay list alone does not stop an old key coming back: a key
//! holder that fills the stream table can have a stream's list forgotten,
//! then replay an older message of it inside the window. So whoever
//! installs a verified message's key (Stage 4) must accept, per (key
//! name, SSRC), only a message whose T is newer than the newest T already
//! installed, and keep that T in the SRTP context, which outlives
//! eviction from the replay table; otherwise an old key and rollover
//! counter can be reinstalled.

#![cfg_attr(not(test), allow(dead_code))]

use std::fmt;
use std::time::{Duration, SystemTime};

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use zeroize::Zeroize;

use super::base64;
use super::keyfile::{valid_name, Psk, MAX_NAME_LEN};
use super::{aes_cm_keystream, MasterKey, MASTER_KEY_LEN, MASTER_SALT_LEN};

/// The longest message built or read, in bytes: the message built with
/// the longest key name is 197.
pub(crate) const MAX_MESSAGE: usize = 256;
/// The longest base64 text read: [`MAX_MESSAGE`] bytes encoded.
pub(crate) const MAX_BASE64: usize = base64::encoded_len(MAX_MESSAGE);
/// The clock skew allowed between a message's T and the receiver's clock,
/// either way, in seconds (RFC 3830 5.4 leaves it to local policy).
pub(crate) const SKEW_SECS: u64 = 600;
/// The (CSB ID, T) pairs remembered per stream (RFC 3830 5.4). A sender
/// announces every 30 s, so at most 41 of its messages fall in the
/// window of twice [`SKEW_SECS`]. A stream whose list is full of messages
/// still inside the window is refused until they leave it; no other
/// stream is.
pub(crate) const PER_STREAM: usize = 48;
/// The streams (key name and SSRC) a receiver keeps a replay list for.
/// A new stream when all are taken replaces the one not heard from for
/// longest, whose list is forgotten: a message of that stream could then
/// be replayed within the window (it carries that stream's own key and
/// SSRC again, no other).
pub(crate) const MAX_STREAMS: usize = 128;
/// The RAND built (RFC 3830 6.11: at least 16 bytes SHOULD be used); a
/// shorter one is refused.
pub(crate) const RAND_LEN: usize = 16;
/// Seconds from the NTP epoch (1900) to the Unix epoch (1970).
pub(crate) const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
/// 2026-01-01 00:00:00 UTC. A clock before it is taken as unset, and every
/// message is refused: freshness rests on the clock.
pub(crate) const CLOCK_FLOOR_UNIX: u64 = 1_767_225_600;

// Payload types (RFC 3830 6.1, Table 6.1.b).
const LAST: u8 = 0;
const KEMAC: u8 = 1;
const T: u8 = 5;
const ID: u8 = 6;
const SP: u8 = 10;
const RAND: u8 = 11;

// Constants of the PRF's label for keys derived from a pre-shared key
// (RFC 3830 4.1.4, Table 4.1.4).
const ENCR_KEY: u32 = 0x1505_33E1;
const AUTH_KEY: u32 = 0x2D22_AC75;
const SALT_KEY: u32 = 0x29B8_8916;

/// HMAC-SHA-1-160's length (RFC 3830 4.2.4, Table 6.2.b).
const MAC_LEN: usize = 20;
/// The key data sub-payload's length: head, key, salt length, salt.
const KEY_DATA_LEN: usize = 4 + MASTER_KEY_LEN + 2 + MASTER_SALT_LEN;

/// The SRTP policy this build sends: (type, length, value) of RFC 3830
/// 6.10.1, with RFC 7714 14.3's AES-GCM (6) and AEAD tag length (20).
const POLICY: &[u8] = &[
    0, 1, 6, // encryption algorithm: AES-GCM
    1, 1, 16, // session encryption key length: 16
    20, 1, 16, // AEAD authentication tag length: 16
    4, 1, 12, // session salt key length: 12 (RFC 7714 12; RFC 3711's default is 14)
    5, 1, 0, // SRTP PRF: AES-CM
    6, 4, 0, 0, 0, 0, // key derivation rate: 0, in four bytes (RFC 3711 4.3.1: up to 2^24)
];

/// The most key data the key transport cipher takes: its keystream.
const MAX_KEY_DATA: usize = 64;

/// The pre-shared keys a receiver holds, no two of one name (a message
/// names the key it was made with, RFC 3830 6.7).
pub(crate) struct Keyring(Vec<Psk>);

/// Two keys given have this name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DuplicateName(pub(crate) String);

impl fmt::Display for DuplicateName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "two keys are named {}: each key needs its own name",
            self.0
        )
    }
}

impl Keyring {
    /// The keys, refused if two share a name.
    pub(crate) fn new(keys: Vec<Psk>) -> Result<Self, DuplicateName> {
        for (i, k) in keys.iter().enumerate() {
            if keys[..i].iter().any(|o| o.name() == k.name()) {
                return Err(DuplicateName(k.name().to_owned()));
            }
        }
        Ok(Self(keys))
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.0.iter().position(|k| k.name() == name)
    }
}

impl std::ops::Index<usize> for Keyring {
    type Output = Psk;
    fn index(&self, i: usize) -> &Psk {
        &self.0[i]
    }
}

/// An NTP timestamp (RFC 3830 4.2.8): seconds since 1900 in the high 32
/// bits, the fraction in the low 32.
pub(crate) fn ntp_from_unix(since_unix_epoch: Duration) -> u64 {
    let seconds = (since_unix_epoch.as_secs() + NTP_UNIX_OFFSET) & 0xffff_ffff;
    let fraction = (u64::from(since_unix_epoch.subsec_nanos()) << 32) / 1_000_000_000;
    (seconds << 32) | fraction
}

/// The system clock as an NTP timestamp (a clock before 1970 reads as
/// 1970, which [`MikeyReceiver`] refuses as unset).
pub(crate) fn ntp_now() -> u64 {
    let since = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    ntp_from_unix(since)
}

/// The Unix seconds of an NTP timestamp: era 0 up to 2036, era 1 after
/// (the seconds wrap, RFC 3830 4.2.8).
pub(crate) fn unix_seconds(ntp: u64) -> u64 {
    let seconds = ntp >> 32;
    if seconds >= NTP_UNIX_OFFSET {
        seconds - NTP_UNIX_OFFSET
    } else {
        seconds + (1 << 32) - NTP_UNIX_OFFSET
    }
}

/// HMAC-SHA-1 of the concatenated `parts` under `key`.
fn hmac_sha1(key: &[u8], parts: &[&[u8]], out: &mut [u8; 20]) {
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(key).expect("HMAC takes any key length");
    for part in parts {
        mac.update(part);
    }
    out.copy_from_slice(&mac.finalize().into_bytes());
}

/// RFC 3830 4.1.2's PRF(inkey, label), its first `out.len()` bytes:
/// `inkey` cut into 256-bit blocks, each giving P(s_i, label, m) with
/// HMAC-SHA-1, all XORed.
fn prf(inkey: &[u8], label: &[u8], out: &mut [u8]) {
    out.fill(0);
    let mut a = [0u8; 20];
    let mut block = [0u8; 20];
    for s in inkey.chunks(32) {
        // A_1 = HMAC(s, A_0) with A_0 = label.
        hmac_sha1(s, &[label], &mut a);
        for chunk in out.chunks_mut(20) {
            hmac_sha1(s, &[&a, label], &mut block);
            for (o, b) in chunk.iter_mut().zip(&block) {
                *o ^= b;
            }
            let previous = a;
            hmac_sha1(s, &[&previous], &mut a);
        }
    }
    a.zeroize();
    block.zeroize();
}

/// A key derived from the pre-shared key for this message (RFC 3830
/// 4.1.4): label `constant || 0xFF || CSB ID || RAND`.
fn derive(psk: &Psk, constant: u32, csb_id: u32, rand: &[u8], out: &mut [u8]) {
    let mut label = [0u8; 9 + 255];
    label[..4].copy_from_slice(&constant.to_be_bytes());
    label[4] = 0xff;
    label[5..9].copy_from_slice(&csb_id.to_be_bytes());
    let rand = &rand[..rand.len().min(255)];
    label[9..9 + rand.len()].copy_from_slice(rand);
    prf(psk.key(), &label[..9 + rand.len()], out);
}

/// Encrypts or decrypts `data` in place with the key transport
/// encryption of RFC 3830 4.2.3: AES-CM-128 under the derived encryption
/// key, IV = (S XOR (0x0000 || CSB ID || T)) || 0x0000, S the derived
/// 112-bit salt. Refuses (false, `data` untouched) more than
/// [`MAX_KEY_DATA`] bytes, rather than leave any unencrypted.
#[must_use]
fn kemac_cipher(psk: &Psk, csb_id: u32, rand: &[u8], t: u64, data: &mut [u8]) -> bool {
    if data.len() > MAX_KEY_DATA {
        return false;
    }
    let mut key = [0u8; 16];
    let mut salt = [0u8; 14];
    derive(psk, ENCR_KEY, csb_id, rand, &mut key);
    derive(psk, SALT_KEY, csb_id, rand, &mut salt);
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(&salt);
    for (i, b) in csb_id.to_be_bytes().iter().enumerate() {
        iv[2 + i] ^= b;
    }
    for (i, b) in t.to_be_bytes().iter().enumerate() {
        iv[6 + i] ^= b;
    }
    let mut stream = [0u8; MAX_KEY_DATA];
    let n = data.len();
    aes_cm_keystream(&key, &iv, &mut stream[..n]);
    for (d, s) in data.iter_mut().zip(&stream[..n]) {
        *d ^= s;
    }
    key.zeroize();
    salt.zeroize();
    iv.zeroize();
    stream.zeroize();
    true
}

/// A built message.
pub(crate) struct Message {
    bytes: [u8; MAX_MESSAGE],
    len: usize,
}

impl Message {
    /// The message's bytes.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// The message in base64, for `a=key-mgmt:mikey` (RFC 4567 3.1).
    pub(crate) fn base64(&self) -> String {
        let mut out = [0u8; MAX_BASE64];
        let n = base64::encode(self.as_bytes(), &mut out).expect("room for the longest message");
        String::from_utf8_lossy(&out[..n]).into_owned()
    }
}

/// The system's random source failed to give a CSB ID or RAND.
#[derive(Debug)]
pub(crate) struct RandomError;

/// Builds a message carrying `master` for the stream `ssrc`, whose
/// rollover counter is now `roc`, at NTP time `now`, with a fresh CSB ID
/// and RAND from the system's random source.
pub(crate) fn build(
    psk: &Psk,
    master: &MasterKey,
    ssrc: u32,
    roc: u32,
    now: u64,
) -> Result<Message, RandomError> {
    let mut csb = [0u8; 4];
    let mut rand = [0u8; RAND_LEN];
    getrandom::fill(&mut csb).map_err(|_| RandomError)?;
    getrandom::fill(&mut rand).map_err(|_| RandomError)?;
    Ok(build_with(
        psk,
        master,
        ssrc,
        roc,
        now,
        u32::from_be_bytes(csb),
        &rand,
        POLICY,
    ))
}

/// A message writer into a fixed buffer.
struct Writer {
    bytes: [u8; MAX_MESSAGE],
    len: usize,
}

impl Writer {
    fn put(&mut self, data: &[u8]) {
        self.bytes[self.len..self.len + data.len()].copy_from_slice(data);
        self.len += data.len();
    }
}

/// [`build`] with the CSB ID, RAND and policy parameters given.
#[allow(clippy::too_many_arguments)]
fn build_with(
    psk: &Psk,
    master: &MasterKey,
    ssrc: u32,
    roc: u32,
    t: u64,
    csb_id: u32,
    rand: &[u8; RAND_LEN],
    policy: &[u8],
) -> Message {
    let name = psk.name().as_bytes();
    debug_assert!(name.len() <= MAX_NAME_LEN && policy.len() <= 40);
    let mut w = Writer {
        bytes: [0; MAX_MESSAGE],
        len: 0,
    };
    // HDR: version, data type, next payload, V | PRF, CSB ID, #CS, map
    // type, and the SRTP-ID entry.
    w.put(&[1, 0, T, 0]);
    w.put(&csb_id.to_be_bytes());
    w.put(&[1, 0, 0]);
    w.put(&ssrc.to_be_bytes());
    w.put(&roc.to_be_bytes());
    // T: NTP-UTC.
    w.put(&[RAND, 0]);
    w.put(&t.to_be_bytes());
    // RAND.
    w.put(&[ID, RAND_LEN as u8]);
    w.put(rand);
    // ID: NAI.
    w.put(&[SP, 0]);
    w.put(&(name.len() as u16).to_be_bytes());
    w.put(name);
    // SP: policy 0, SRTP.
    w.put(&[KEMAC, 0, 0]);
    w.put(&(policy.len() as u16).to_be_bytes());
    w.put(policy);
    // KEMAC: AES-CM-128, the encrypted key data, HMAC-SHA-1-160.
    w.put(&[LAST, 1]);
    w.put(&(KEY_DATA_LEN as u16).to_be_bytes());
    let at = w.len;
    w.put(&[LAST, 3 << 4, 0, MASTER_KEY_LEN as u8]);
    w.put(master.key());
    w.put(&[0, MASTER_SALT_LEN as u8]);
    w.put(master.salt());
    let sealed = kemac_cipher(psk, csb_id, rand, t, &mut w.bytes[at..at + KEY_DATA_LEN]);
    debug_assert!(sealed, "KEY_DATA_LEN is within MAX_KEY_DATA");
    w.put(&[1]);
    let mut mac = [0u8; MAC_LEN];
    sign(psk, csb_id, rand, &w.bytes[..w.len], &mut mac);
    w.put(&mac);
    Message {
        bytes: w.bytes,
        len: w.len,
    }
}

/// The MAC of `covered` (RFC 3830 5.2: the whole message before the MAC
/// field) under the derived authentication key (160 bits, 4.2.4).
fn sign(psk: &Psk, csb_id: u32, rand: &[u8], covered: &[u8], mac: &mut [u8; MAC_LEN]) {
    let mut auth = [0u8; 20];
    derive(psk, AUTH_KEY, csb_id, rand, &mut auth);
    hmac_sha1(&auth, &[covered], mac);
    auth.zeroize();
}

/// Makes the MAC of a test's changed message again, if it can still be
/// found. Returns whether it was.
#[cfg(test)]
fn remac(psk: &Psk, message: &mut [u8]) -> bool {
    let Ok(p) = structure(message) else {
        return false;
    };
    let (csb_id, at) = (p.csb_id, p.mac_at);
    let mut rand = [0u8; 255];
    let n = p.rand.len();
    rand[..n].copy_from_slice(p.rand);
    let mut mac = [0u8; MAC_LEN];
    sign(psk, csb_id, &rand[..n], &message[..at], &mut mac);
    message[at..].copy_from_slice(&mac);
    true
}

/// A key name as a message gave it (checked with
/// [`super::keyfile::valid_name`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Name {
    bytes: [u8; MAX_NAME_LEN],
    len: u8,
}

impl Name {
    /// The name.
    pub(crate) fn as_str(&self) -> &str {
        // Only names that passed `valid_name`, ASCII, are made.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

/// Which security policy parameter was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PolicyRefusal {
    /// A security protocol other than SRTP (RFC 3830 Table 6.10).
    Protocol(u8),
    /// No encryption algorithm given: the SRTP default, AES-CM.
    NoEncryptionAlgorithm,
    /// A parameter (RFC 3830 Table 6.10.1.a; RFC 7714 14.3) with a value
    /// other than this build's, or one it does not take.
    Param { kind: u8, value: u64 },
}

/// Why a message was refused. None holds key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The receiver's clock is before 2026: unset; nothing is fresh.
    ClockUnset,
    /// Longer than [`MAX_MESSAGE`] (or its base64 than [`MAX_BASE64`]).
    TooLong,
    /// Not base64.
    Base64,
    /// The payloads' lengths or types do not hold together.
    Malformed(&'static str),
    /// Something outside this subset of RFC 3830.
    Unsupported(&'static str),
    /// No key of the name the message gives.
    UnknownKey(Name),
    /// The MAC did not verify: another key, or a changed message.
    BadMac,
    /// T is more than [`SKEW_SECS`] from the receiver's clock.
    Stale { seconds: i64 },
    /// This (CSB ID, T) verified before.
    Replayed,
    /// The replay cache is full of messages still inside the window.
    CacheFull,
    /// A security policy other than `AEAD_AES_128_GCM`.
    Policy(PolicyRefusal),
}

fn param_name(kind: u8) -> &'static str {
    match kind {
        0 => "SRTP encryption algorithm",
        1 => "session encryption key length",
        2 => "authentication algorithm",
        3 => "session authentication key length",
        4 => "session salt key length",
        5 => "SRTP PRF",
        6 => "key derivation rate",
        7 => "SRTP encryption",
        8 => "SRTCP encryption",
        9 => "FEC order",
        10 => "SRTP authentication",
        11 => "authentication tag length",
        12 => "SRTP prefix length",
        20 => "AEAD authentication tag length",
        _ => "parameter of type",
    }
}

impl fmt::Display for PolicyRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            PolicyRefusal::Protocol(p) => write!(f, "security protocol {p}, not SRTP (0)")?,
            PolicyRefusal::NoEncryptionAlgorithm => write!(
                f,
                "no encryption algorithm given (the SRTP default is AES-CM)"
            )?,
            PolicyRefusal::Param { kind, value } => {
                write!(f, "{} ", param_name(kind))?;
                match (kind, value) {
                    (0, 0) | (2, 0) => write!(f, "NULL ({value})")?,
                    (0, 1) => write!(f, "AES-CM ({value})")?,
                    (0, 2) => write!(f, "AES-F8 ({value})")?,
                    (0, 6) => write!(f, "AES-GCM ({value})")?,
                    (2, 1) => write!(f, "HMAC-SHA-1 ({value})")?,
                    (7 | 8 | 10, 0) => write!(f, "off")?,
                    (7 | 8 | 10, 1) => write!(f, "on")?,
                    (k, _) if param_name(k) == "parameter of type" => write!(f, "{k}")?,
                    (_, u64::MAX) => write!(f, "of a length not taken (0, or over 8 bytes)")?,
                    _ => write!(f, "{value}")?,
                }
            }
        }
        write!(f, "; only AEAD_AES_128_GCM (RFC 7714) is supported")
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::ClockUnset => write!(
                f,
                "this machine's clock is before 2026, so unset: no key message can be judged fresh"
            ),
            Refused::TooLong => write!(f, "key message longer than {MAX_MESSAGE} bytes"),
            Refused::Base64 => write!(f, "key message is not base64"),
            Refused::Malformed(what) => write!(f, "key message malformed: {what}"),
            Refused::Unsupported(what) => write!(f, "key message not supported: {what}"),
            Refused::UnknownKey(name) => write!(f, "no key named {} was given", name.as_str()),
            Refused::BadMac => write!(f, "key message failed its MAC: another key, or changed"),
            Refused::Stale { seconds } => write!(
                f,
                "key message timestamp {seconds} s from this machine's clock (more than {SKEW_SECS} s)"
            ),
            Refused::Replayed => write!(f, "key message replayed"),
            Refused::CacheFull => write!(f, "too many key messages of this stream within the clock skew: refused until they leave it"),
            Refused::Policy(p) => write!(f, "security policy refused: {p}"),
        }
    }
}

/// The payloads of a message as far as their lengths and types go:
/// nothing in it is trusted until the MAC is checked.
struct Parsed<'a> {
    version: u8,
    data_type: u8,
    v_prf: u8,
    csb_id: u32,
    cs_count: u8,
    map_type: u8,
    /// The SRTP-ID map's entries.
    map: &'a [u8],
    ts_type: u8,
    t: u64,
    rand: &'a [u8],
    id_type: u8,
    name: Name,
    /// (policy number, protocol type, parameters).
    sp: Option<(u8, u8, &'a [u8])>,
    encr_alg: u8,
    encr: &'a [u8],
    /// Where the MAC starts: what comes before is what it covers.
    mac_at: usize,
    mac: &'a [u8],
}

/// A bounds-checked reader over a message.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], Refused> {
        let end = self.at.checked_add(n).ok_or(Refused::Malformed(what))?;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or(Refused::Malformed(what))?;
        self.at = end;
        Ok(slice)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, Refused> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &'static str) -> Result<usize, Refused> {
        let b = self.take(2, what)?;
        Ok(usize::from(u16::from_be_bytes([b[0], b[1]])))
    }
}

/// Reads the payloads' lengths and types (RFC 3830 6): the structure
/// only, enough to find the key name, CSB ID, RAND and MAC.
fn structure(message: &[u8]) -> Result<Parsed<'_>, Refused> {
    if message.len() > MAX_MESSAGE {
        return Err(Refused::TooLong);
    }
    let mut r = Reader {
        bytes: message,
        at: 0,
    };
    let head = r.take(4, "common header")?;
    let (version, data_type, mut next, v_prf) = (head[0], head[1], head[2], head[3]);
    let csb = r.take(4, "common header")?;
    let csb_id = u32::from_be_bytes([csb[0], csb[1], csb[2], csb[3]]);
    let cs_count = r.u8("common header")?;
    let map_type = r.u8("common header")?;
    if map_type != 0 {
        return Err(Refused::Unsupported(
            "a crypto session map other than SRTP-ID",
        ));
    }
    let map = r.take(9 * usize::from(cs_count), "SRTP-ID map")?;

    let mut t = None;
    let mut rand = None;
    let mut id = None;
    let mut sp = None;
    // At most the five payloads this subset has, then KEMAC ends it.
    for _ in 0..5 {
        match next {
            T => {
                if t.is_some() {
                    return Err(Refused::Malformed("two T payloads"));
                }
                next = r.u8("T")?;
                let ts_type = r.u8("T")?;
                let value = match ts_type {
                    0 | 1 => {
                        let b = r.take(8, "T")?;
                        u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
                    }
                    2 => {
                        let b = r.take(4, "T")?;
                        u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    }
                    _ => return Err(Refused::Unsupported("a timestamp type other than NTP-UTC")),
                };
                t = Some((ts_type, value));
            }
            RAND => {
                if rand.is_some() {
                    return Err(Refused::Malformed("two RAND payloads"));
                }
                next = r.u8("RAND")?;
                let n = usize::from(r.u8("RAND")?);
                rand = Some(r.take(n, "RAND")?);
            }
            ID => {
                if id.is_some() {
                    return Err(Refused::Unsupported("a responder's ID"));
                }
                next = r.u8("ID")?;
                let id_type = r.u8("ID")?;
                let n = r.u16("ID")?;
                let data = r.take(n, "ID")?;
                let name = std::str::from_utf8(data)
                    .ok()
                    .filter(|s| valid_name(s))
                    .ok_or(Refused::Malformed("key name"))?;
                let mut bytes = [0u8; MAX_NAME_LEN];
                bytes[..name.len()].copy_from_slice(name.as_bytes());
                id = Some((
                    id_type,
                    Name {
                        bytes,
                        len: name.len() as u8,
                    },
                ));
            }
            SP => {
                if sp.is_some() {
                    return Err(Refused::Unsupported("more than one security policy"));
                }
                next = r.u8("SP")?;
                let policy_no = r.u8("SP")?;
                let prot = r.u8("SP")?;
                let n = r.u16("SP")?;
                sp = Some((policy_no, prot, r.take(n, "SP")?));
            }
            KEMAC => {
                let last = r.u8("KEMAC")?;
                let encr_alg = r.u8("KEMAC")?;
                let n = r.u16("KEMAC")?;
                let encr = r.take(n, "KEMAC")?;
                match r.u8("KEMAC")? {
                    1 => {}
                    0 => return Err(Refused::Unsupported("the NULL MAC")),
                    _ => return Err(Refused::Unsupported("a MAC other than HMAC-SHA-1-160")),
                }
                let mac_at = r.at;
                let mac = r.take(MAC_LEN, "MAC")?;
                if last != LAST {
                    return Err(Refused::Malformed("a payload after KEMAC"));
                }
                if r.at != message.len() {
                    return Err(Refused::Malformed("bytes after the MAC"));
                }
                let (Some((ts_type, t)), Some(rand), Some((id_type, name))) = (t, rand, id) else {
                    return Err(Refused::Malformed("T, RAND or ID missing"));
                };
                return Ok(Parsed {
                    version,
                    data_type,
                    v_prf,
                    csb_id,
                    cs_count,
                    map_type,
                    map,
                    ts_type,
                    t,
                    rand,
                    id_type,
                    name,
                    sp,
                    encr_alg,
                    encr,
                    mac_at,
                    mac,
                });
            }
            LAST => return Err(Refused::Malformed("no KEMAC payload")),
            2 => return Err(Refused::Unsupported("a PKE payload (public-key method)")),
            3 => return Err(Refused::Unsupported("a DH payload")),
            4 => return Err(Refused::Unsupported("a SIGN payload")),
            7 => return Err(Refused::Unsupported("a CERT payload")),
            8 => return Err(Refused::Unsupported("a CHASH payload")),
            9 => return Err(Refused::Unsupported("a V payload")),
            12 => return Err(Refused::Unsupported("an ERR payload")),
            21 => return Err(Refused::Unsupported("a general extension payload")),
            _ => return Err(Refused::Unsupported("an unknown payload type")),
        }
    }
    Err(Refused::Malformed("more payloads than this subset has"))
}

/// Checks the SRTP policy parameters (RFC 3830 6.10.1; RFC 7714 14.3,
/// 15): every one given must have this build's value, and the encryption
/// algorithm must be given.
fn check_policy(params: &[u8]) -> Result<(), Refused> {
    let mut r = Reader {
        bytes: params,
        at: 0,
    };
    let mut algorithm = false;
    while r.at < params.len() {
        let kind = r.u8("policy parameter")?;
        let n = usize::from(r.u8("policy parameter")?);
        let v = r.take(n, "policy parameter")?;
        let value = if n == 0 || n > 8 {
            u64::MAX
        } else {
            v.iter().fold(0u64, |a, &b| a << 8 | u64::from(b))
        };
        let want: Option<u64> = match kind {
            0 => {
                algorithm = true;
                Some(6)
            }
            1 => Some(MASTER_KEY_LEN as u64),
            4 => Some(MASTER_SALT_LEN as u64),
            5 | 6 => Some(0),
            7 | 10 => Some(1),
            20 => Some(super::TAG_LEN as u64),
            _ => None,
        };
        if want != Some(value) || value == u64::MAX {
            return Err(Refused::Policy(PolicyRefusal::Param { kind, value }));
        }
    }
    if !algorithm {
        return Err(Refused::Policy(PolicyRefusal::NoEncryptionAlgorithm));
    }
    Ok(())
}

/// What a verified message carried.
pub(crate) struct Keyed {
    /// Which of the keys given verified it (its index).
    pub(crate) key: usize,
    /// The stream's SSRC.
    pub(crate) ssrc: u32,
    /// The stream's rollover counter when the message was built.
    pub(crate) roc: u32,
    /// The stream's master key and salt.
    pub(crate) master: MasterKey,
    /// The message's CSB ID.
    pub(crate) csb_id: u32,
    /// The message's timestamp.
    pub(crate) t: u64,
}

/// One stream's replay list.
#[derive(Clone)]
struct StreamSeen {
    name: Name,
    ssrc: u32,
    /// NTP time of the last message of it that verified.
    heard: u64,
    /// (CSB ID, T) of its messages that verified, `used` of them.
    seen: [(u32, u64); PER_STREAM],
    used: usize,
}

/// A receiver of key messages: its replay lists, made when it is (so
/// receiving allocates nothing): at most [`MAX_STREAMS`] streams of
/// [`PER_STREAM`] messages each.
pub(crate) struct MikeyReceiver {
    streams: Vec<StreamSeen>,
}

/// Seconds from `now` to `t`, if within the skew; else the seconds.
fn skew(t: u64, now: u64) -> Result<(), i64> {
    // Differences of NTP timestamps wrap with the era (RFC 3830 4.2.8).
    let diff = t.wrapping_sub(now) as i64;
    let limit = (SKEW_SECS << 32) as i64;
    if diff.unsigned_abs() <= limit as u64 {
        Ok(())
    } else {
        Err(diff >> 32)
    }
}

impl MikeyReceiver {
    pub(crate) fn new() -> Self {
        Self {
            streams: Vec::with_capacity(MAX_STREAMS),
        }
    }

    /// The replay list of (`name`, `ssrc`), if kept.
    fn stream(&self, name: &Name, ssrc: u32) -> Option<usize> {
        self.streams
            .iter()
            .position(|s| s.ssrc == ssrc && s.name == *name)
    }

    /// Records a verified message of (`name`, `ssrc`): in its list, in a
    /// free slot or one whose T has left the window; for a new stream, in
    /// a new list, or the list of the stream silent longest when all are
    /// taken.
    fn remember(
        &mut self,
        name: Name,
        ssrc: u32,
        entry: (u32, u64),
        now: u64,
    ) -> Result<(), Refused> {
        let i = match self.stream(&name, ssrc) {
            Some(i) => i,
            None => {
                let fresh = StreamSeen {
                    name,
                    ssrc,
                    heard: now,
                    seen: [(0, 0); PER_STREAM],
                    used: 0,
                };
                if self.streams.len() < MAX_STREAMS {
                    self.streams.push(fresh);
                    self.streams.len() - 1
                } else {
                    // Longest silent: the furthest behind `now`, with the
                    // era's wrap (RFC 3830 4.2.8).
                    let i = (0..self.streams.len())
                        .max_by_key(|&i| now.wrapping_sub(self.streams[i].heard) as i64)
                        .unwrap_or(0);
                    self.streams[i] = fresh;
                    i
                }
            }
        };
        let s = &mut self.streams[i];
        if s.used < PER_STREAM {
            s.seen[s.used] = entry;
            s.used += 1;
        } else {
            let slot = s
                .seen
                .iter()
                .position(|&(_, t)| skew(t, now).is_err())
                .ok_or(Refused::CacheFull)?;
            s.seen[slot] = entry;
        }
        s.heard = now;
        Ok(())
    }

    /// [`MikeyReceiver::receive`] of the base64 text of `a=key-mgmt:mikey`.
    pub(crate) fn receive_base64(
        &mut self,
        keys: &Keyring,
        text: &str,
        now: u64,
    ) -> Result<Keyed, Refused> {
        if text.len() > MAX_BASE64 {
            return Err(Refused::TooLong);
        }
        let mut message = [0u8; MAX_MESSAGE];
        let n = base64::decode(text.as_bytes(), &mut message).map_err(|_| Refused::Base64)?;
        self.receive(keys, &message[..n], now)
    }

    /// Reads a message with one of `keys` (picked by the name it gives) at
    /// NTP time `now` (the system clock's, [`ntp_now`], in use).
    pub(crate) fn receive(
        &mut self,
        keys: &Keyring,
        message: &[u8],
        now: u64,
    ) -> Result<Keyed, Refused> {
        if unix_seconds(now) < CLOCK_FLOOR_UNIX {
            return Err(Refused::ClockUnset);
        }
        let p = structure(message)?;
        let key = keys
            .position(p.name.as_str())
            .ok_or(Refused::UnknownKey(p.name))?;
        let psk = &keys[key];

        // The MAC, in constant time, before anything else is believed.
        let mut auth = [0u8; 20];
        derive(psk, AUTH_KEY, p.csb_id, p.rand, &mut auth);
        let mut mac =
            <Hmac<Sha1> as KeyInit>::new_from_slice(&auth).expect("HMAC takes any key length");
        auth.zeroize();
        mac.update(&message[..p.mac_at]);
        mac.verify_slice(p.mac).map_err(|_| Refused::BadMac)?;

        // RFC 3830 6.1: version 1, a pre-shared key message, no answer
        // wanted, PRF MIKEY-1, one SRTP crypto session.
        if p.version != 1 {
            return Err(Refused::Unsupported("a MIKEY version other than 1"));
        }
        if p.data_type != 0 {
            return Err(Refused::Unsupported(
                "a method other than the pre-shared key",
            ));
        }
        if p.v_prf & 0x80 != 0 {
            return Err(Refused::Unsupported(
                "a verification message (this receiver does not answer)",
            ));
        }
        if p.v_prf & 0x7f != 0 {
            return Err(Refused::Unsupported("a PRF other than MIKEY-1"));
        }
        if p.cs_count != 1 || p.map_type != 0 {
            return Err(Refused::Unsupported("other than one SRTP crypto session"));
        }
        if p.ts_type != 0 {
            return Err(Refused::Unsupported("a timestamp type other than NTP-UTC"));
        }
        let policy_no = p.map[0];
        let ssrc = u32::from_be_bytes([p.map[1], p.map[2], p.map[3], p.map[4]]);
        let roc = u32::from_be_bytes([p.map[5], p.map[6], p.map[7], p.map[8]]);
        // Freshness, then the stream's replay list (RFC 3830 5.4).
        skew(p.t, now).map_err(|seconds| Refused::Stale { seconds })?;
        if let Some(i) = self.stream(&p.name, ssrc) {
            let s = &self.streams[i];
            if s.seen[..s.used].contains(&(p.csb_id, p.t)) {
                return Err(Refused::Replayed);
            }
        }
        if p.rand.len() < RAND_LEN {
            return Err(Refused::Unsupported("a RAND shorter than 16 bytes"));
        }
        if p.id_type != 0 {
            return Err(Refused::Unsupported("an ID type other than NAI"));
        }
        let Some((sp_no, prot, params)) = p.sp else {
            return Err(Refused::Policy(PolicyRefusal::NoEncryptionAlgorithm));
        };
        if sp_no != policy_no {
            return Err(Refused::Unsupported(
                "a crypto session whose policy is not given",
            ));
        }
        if prot != 0 {
            return Err(Refused::Policy(PolicyRefusal::Protocol(prot)));
        }
        check_policy(params)?;

        // The key data (RFC 3830 6.2, 6.13): AES-CM-128, one TEK+SALT.
        if p.encr_alg != 1 {
            return Err(Refused::Unsupported("key transport other than AES-CM-128"));
        }
        if p.encr.len() != KEY_DATA_LEN {
            return Err(Refused::Unsupported(
                "key data other than one 16-byte TEK and 12-byte salt",
            ));
        }
        let mut data = [0u8; KEY_DATA_LEN];
        data.copy_from_slice(p.encr);
        if !kemac_cipher(psk, p.csb_id, p.rand, p.t, &mut data) {
            return Err(Refused::Malformed("key data"));
        }
        let shape = data[0] == LAST
            && data[1] == 3 << 4
            && data[2..4] == (MASTER_KEY_LEN as u16).to_be_bytes()
            && data[20..22] == (MASTER_SALT_LEN as u16).to_be_bytes();
        let mut key_bytes = [0u8; MASTER_KEY_LEN];
        let mut salt = [0u8; MASTER_SALT_LEN];
        key_bytes.copy_from_slice(&data[4..20]);
        salt.copy_from_slice(&data[22..34]);
        data.zeroize();
        let master = MasterKey::from_bytes(&key_bytes, &salt);
        key_bytes.zeroize();
        salt.zeroize();
        if !shape {
            return Err(Refused::Unsupported(
                "key data other than one TEK+SALT with no key validity data",
            ));
        }

        // Remembered only once it verified (RFC 3830 5.3).
        self.remember(p.name, ssrc, (p.csb_id, p.t), now)?;
        // TODO(stage 4): the installer of this key must take it only if
        // `t` is newer than the newest T installed for (key name, SSRC),
        // and keep that T in the SRTP context (see the module docs).
        Ok(Keyed {
            key,
            ssrc,
            roc,
            master,
            csb_id: p.csb_id,
            t: p.t,
        })
    }
}

#[cfg(test)]
mod tests;
