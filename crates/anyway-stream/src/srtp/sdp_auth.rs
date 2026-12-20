// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Authentication of a protected stream's format lines.
//!
//! The MIKEY message's MAC covers only the MIKEY message: the rest of the
//! description (encoding, rate, channels, packet time, media clock offset,
//! reference clock, source filter, address and port) could be rewritten by
//! anyone in a forged copy of the announcement. A media-level attribute,
//! [`SDP_AUTH_ATTRIBUTE`] (a Anyway Stream extension), carries an HMAC-SHA-256
//! (RFC 2104 with SHA-256) over a canonical form of those lines and of the
//! `a=key-mgmt` line itself, under a key derived from the pre-shared key
//! with HKDF-SHA-256 (RFC 5869) and a fixed label. HMAC and HKDF are used
//! as specified; the choice of lines, and their canonical form, are
//! Anyway Stream's.
//!
//! The canonical form is built from the parsed description, so the
//! writer and a reader agree whatever the line endings or spacing: the
//! media line (type, port, profile, formats), the connection that applies
//! (the section's, else the session's), then for each covered attribute
//! name every occurrence in the section and every occurrence at session
//! level, in order. Each piece is length-prefixed, so no two descriptions
//! give the same form by moving text from one piece to the next. Lines
//! not covered (`s=`, `o=`, `i=`, `a=recvonly`, ...) may change freely.

#![cfg_attr(not(test), allow(dead_code))]

use std::fmt;

use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::Zeroize;

use anyway_stream_proto::sdp::{Media, Sdp, StreamInfo, SDP_AUTH_ATTRIBUTE};

use super::base64;
use super::keyfile::Psk;

/// The HKDF `info` that makes the description authentication key (RFC
/// 5869 section 2.3), with no salt (2.2: a string of zeros). The label keeps
/// its pre-rename text on purpose: changing it would make old and new
/// implementations derive different keys, for no gain.
const INFO: &[u8] = b"paradiso sdp-auth 1";
/// The tag: HMAC-SHA-256, not truncated.
pub(crate) const TAG_LEN: usize = 32;
/// The attributes covered, besides the media and connection lines.
pub(crate) const COVERED: [&str; 6] = [
    "rtpmap",
    "ptime",
    "ts-refclk",
    "mediaclk",
    "source-filter",
    "key-mgmt",
];

/// The key that authenticates descriptions, derived from a pre-shared key.
/// Wiped when dropped; never printed.
pub(crate) struct SdpAuthKey([u8; 32]);

impl Drop for SdpAuthKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl SdpAuthKey {
    /// HKDF-SHA-256 of the pre-shared key, no salt, [`INFO`], 32 bytes.
    pub(crate) fn derive(psk: &Psk) -> Self {
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(None, psk.key())
            .expand(INFO, &mut key)
            .expect("32 bytes is within HKDF-SHA-256's 8160");
        Self(key)
    }
}

/// Why a description's authentication failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SdpAuthError {
    /// The stream is not one this description offers.
    NoSuchStream,
    /// The description has no [`SDP_AUTH_ATTRIBUTE`] for the stream.
    Missing,
    /// Its value is not base64 of [`TAG_LEN`] bytes.
    Malformed,
    /// The tag does not verify: another key, or a changed line.
    Mismatch,
    /// The description could not be written (a value that is not base64).
    Write,
}

impl fmt::Display for SdpAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SdpAuthError::NoSuchStream => "the stream is not in this description",
            SdpAuthError::Missing => "the description is not authenticated (no a=x-anyway-sdp-auth)",
            SdpAuthError::Malformed => "the description's authentication tag cannot be read",
            SdpAuthError::Mismatch => {
                "the description's format lines failed their authentication: another key, or changed"
            }
            SdpAuthError::Write => "the description could not be written",
        })
    }
}

/// The canonical form of `media` in `sdp` (see the module's text).
pub(crate) fn canonical(sdp: &Sdp, media: &Media) -> Vec<u8> {
    let mut form = Vec::new();
    // A piece: its length (32 bits), then its bytes; an absent value is
    // the length 0xffffffff alone.
    let mut piece = |bytes: Option<&[u8]>| match bytes {
        Some(b) => {
            form.extend_from_slice(&(b.len() as u32).to_be_bytes());
            form.extend_from_slice(b);
        }
        None => form.extend_from_slice(&u32::MAX.to_be_bytes()),
    };
    piece(Some(INFO));
    piece(Some(b"m"));
    piece(Some(media.kind.as_bytes()));
    piece(Some(media.port.to_string().as_bytes()));
    piece(Some(media.protocol.as_bytes()));
    piece(Some(media.formats.len().to_string().as_bytes()));
    for format in &media.formats {
        piece(Some(format.as_bytes()));
    }
    piece(Some(b"c"));
    match media.connection.or(sdp.connection) {
        Some(c) => {
            piece(Some(c.address.to_string().as_bytes()));
            piece(c.ttl.map(|t| t.to_string()).as_deref().map(str::as_bytes));
        }
        None => piece(None),
    }
    for name in COVERED {
        for (level, attributes) in [
            (&b"media"[..], &media.attributes),
            (b"session", &sdp.attributes),
        ] {
            let lines: Vec<_> = attributes.iter().filter(|a| a.name == name).collect();
            piece(Some(b"a"));
            piece(Some(name.as_bytes()));
            piece(Some(level));
            piece(Some(lines.len().to_string().as_bytes()));
            for a in lines {
                piece(a.value.as_deref().map(str::as_bytes));
            }
        }
    }
    form
}

/// The tag of `media` in `sdp` under `key`.
pub(crate) fn tag(key: &SdpAuthKey, sdp: &Sdp, media: &Media) -> [u8; TAG_LEN] {
    mac(key, sdp, media).finalize().into_bytes().into()
}

fn mac(key: &SdpAuthKey, sdp: &Sdp, media: &Media) -> Hmac<Sha256> {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(&key.0).expect("HMAC takes any key length");
    mac.update(&canonical(sdp, media));
    mac
}

/// The protected description of `stream`, with the MIKEY message
/// `mikey_base64` and the tag over its format lines under `psk`'s key.
pub(crate) fn describe(
    psk: &Psk,
    stream: &StreamInfo,
    mikey_base64: &str,
) -> Result<String, SdpAuthError> {
    // Written once with a stand-in tag (the tag line is not covered) and
    // read back, so the tag is over exactly what a receiver will read.
    let mut draft = String::new();
    stream
        .write_sdp_secure(&mut draft, mikey_base64, "AA==")
        .map_err(|_| SdpAuthError::Write)?;
    let sdp = Sdp::parse(&draft).map_err(|_| SdpAuthError::Write)?;
    let media = sdp.media.first().ok_or(SdpAuthError::Write)?;
    let tag = tag(&SdpAuthKey::derive(psk), &sdp, media);
    let mut text = [0u8; base64::encoded_len(TAG_LEN)];
    let n = base64::encode(&tag, &mut text).ok_or(SdpAuthError::Write)?;
    let text = std::str::from_utf8(&text[..n]).map_err(|_| SdpAuthError::Write)?;
    let mut out = String::new();
    stream
        .write_sdp_secure(&mut out, mikey_base64, text)
        .map_err(|_| SdpAuthError::Write)?;
    Ok(out)
}

/// Checks the tag of `stream`'s media section in `sdp` under `psk`'s key,
/// in constant time.
pub(crate) fn verify(psk: &Psk, sdp: &Sdp, stream: &StreamInfo) -> Result<(), SdpAuthError> {
    let media = sdp.media_of(stream).ok_or(SdpAuthError::NoSuchStream)?;
    // The section's own line: one at session level would not say which
    // section it is for.
    let value = media
        .attributes
        .iter()
        .find(|a| a.name == SDP_AUTH_ATTRIBUTE)
        .ok_or(SdpAuthError::Missing)?
        .value
        .as_deref()
        .unwrap_or("");
    if value.len() > base64::encoded_len(TAG_LEN) {
        return Err(SdpAuthError::Malformed);
    }
    let mut given = [0u8; TAG_LEN];
    match base64::decode(value.as_bytes(), &mut given) {
        Ok(TAG_LEN) => {}
        _ => return Err(SdpAuthError::Malformed),
    }
    mac(&SdpAuthKey::derive(psk), sdp, media)
        .verify_slice(&given)
        .map_err(|_| SdpAuthError::Mismatch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream_proto::pcm::Encoding;
    use anyway_stream_proto::sdp::RefClock;
    use std::net::Ipv4Addr;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn rfc5869_hkdf_sha256_test_cases_1_and_3() {
        let ikm = [0x0b; 22];
        let mut okm = [0u8; 42];
        Hkdf::<Sha256>::new(Some(&hex("000102030405060708090a0b0c")), &ikm)
            .expand(&hex("f0f1f2f3f4f5f6f7f8f9"), &mut okm)
            .unwrap();
        assert_eq!(
            okm[..],
            hex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865")[..]
        );
        // A.3: no salt and no info, as this module derives with no salt.
        Hkdf::<Sha256>::new(None, &ikm)
            .expand(&[], &mut okm)
            .unwrap();
        assert_eq!(
            okm[..],
            hex("8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8")[..]
        );
    }

    #[test]
    fn rfc4231_hmac_sha256_test_case_1() {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&[0x0b; 20]).unwrap();
        mac.update(b"Hi There");
        assert_eq!(
            mac.finalize().into_bytes()[..],
            hex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7")[..]
        );
    }

    #[test]
    fn the_key_is_hkdf_of_the_psk_with_the_fixed_label() {
        let psk = Psk::from_bytes("k", &[0x42; 32]).unwrap();
        let mut want = [0u8; 32];
        Hkdf::<Sha256>::new(None, &[0x42; 32])
            .expand(b"paradiso sdp-auth 1", &mut want)
            .unwrap();
        assert_eq!(SdpAuthKey::derive(&psk).0, want);
        let other = Psk::from_bytes("k", &[0x43; 32]).unwrap();
        assert_ne!(SdpAuthKey::derive(&other).0, want);
    }

    fn stream() -> StreamInfo {
        StreamInfo {
            name: "Studio A".into(),
            origin: Ipv4Addr::new(192, 0, 2, 10),
            session_id: 7,
            session_version: 9,
            destination: Ipv4Addr::new(239, 69, 1, 2),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: 48_000,
            channels: 2,
            frames_per_packet: 48,
            ref_clock: RefClock::PtpTraceable,
            media_clock_offset: Some(1234),
            source: Some(Ipv4Addr::new(192, 0, 2, 10)),
        }
    }

    const MIKEY: &str = "AQAFgBEiM0QBAA==";

    fn psk() -> Psk {
        Psk::from_bytes("studio-a", &[7; 32]).unwrap()
    }

    /// The description of [`stream`], as written.
    fn text() -> String {
        describe(&psk(), &stream(), MIKEY).unwrap()
    }

    /// Parses `text` and verifies its one protected stream.
    fn check(text: &str, key: &Psk) -> Result<(), SdpAuthError> {
        let sdp = Sdp::parse(text).map_err(|_| SdpAuthError::NoSuchStream)?;
        let stream = sdp
            .protected_streams()
            .into_iter()
            .next()
            .ok_or(SdpAuthError::NoSuchStream)?;
        verify(key, &sdp, &stream)
    }

    #[test]
    fn a_written_description_verifies() {
        let text = text();
        assert!(text.contains("RTP/SAVP"));
        assert!(text.contains(&format!("a=key-mgmt:mikey {MIKEY}\r\n")));
        assert!(text.contains(SDP_AUTH_ATTRIBUTE));
        assert_eq!(check(&text, &psk()), Ok(()));
        // Line ends and spacing are not part of the form.
        assert_eq!(check(&text.replace("\r\n", "\n"), &psk()), Ok(()));
    }

    #[test]
    fn another_key_fails() {
        let other = Psk::from_bytes("studio-a", &[8; 32]).unwrap();
        assert_eq!(check(&text(), &other), Err(SdpAuthError::Mismatch));
    }

    #[test]
    fn a_change_to_any_covered_line_fails() {
        let text = text();
        let changes: [(&str, &str); 12] = [
            ("L24/48000/2", "L24/48000/1"),
            ("L24/48000/2", "L24/44100/2"),
            ("L24/48000/2", "L16/48000/2"),
            ("a=ptime:1\r\n", "a=ptime:0.125\r\n"),
            ("direct=1234", "direct=1235"),
            ("traceable", "00-1D-C1-FF-FE-12-34-56:0"),
            ("239.69.1.2/32", "239.69.1.3/32"),
            ("239.69.1.2/32", "239.69.1.2/31"),
            ("m=audio 5004", "m=audio 5006"),
            ("RTP/SAVP", "RTP/AVP"),
            ("AQAFgBEiM0QBAA==", "AQAFgBEiM0QBAB=="),
            ("192.0.2.10\r\na=key", "192.0.2.11\r\na=key"),
        ];
        for (from, to) in changes {
            assert!(text.contains(from), "{from}");
            let changed = text.replacen(from, to, 1);
            assert_eq!(
                check(&changed, &psk()),
                Err(SdpAuthError::Mismatch),
                "{from} -> {to}"
            );
        }
        // A covered line added, at session level or in the section.
        for (after, line) in [
            ("t=0 0\r\n", "a=ptime:4\r\n"),
            ("t=0 0\r\n", "a=key-mgmt:mikey QUJD\r\n"),
            (
                "a=ptime:1\r\n",
                "a=source-filter: incl IN IP4 239.69.1.2 192.0.2.99\r\n",
            ),
            ("a=ptime:1\r\n", "a=rtpmap:98 L16/48000/2\r\n"),
            // A connection added in the section, which would govern.
            ("RTP/SAVP 97\r\n", "c=IN IP4 239.69.1.3/32\r\n"),
        ] {
            let changed = text.replacen(after, &format!("{after}{line}"), 1);
            assert_eq!(
                check(&changed, &psk()),
                Err(SdpAuthError::Mismatch),
                "{line}"
            );
        }
    }

    #[test]
    fn a_change_to_a_line_not_covered_passes() {
        let text = text();
        for (from, to) in [
            ("s=Studio A", "s=Studio B"),
            ("o=- 7 9", "o=- 7 10"),
            ("a=recvonly\r\n", ""),
        ] {
            assert!(text.contains(from), "{from}");
            assert_eq!(check(&text.replacen(from, to, 1), &psk()), Ok(()), "{from}");
        }
    }

    #[test]
    fn a_missing_or_unreadable_tag_is_said() {
        let text = text();
        let line_start = text.find("a=x-anyway-sdp-auth:").unwrap();
        let line_end = line_start + text[line_start..].find("\r\n").unwrap() + 2;
        let without = format!("{}{}", &text[..line_start], &text[line_end..]);
        assert_eq!(check(&without, &psk()), Err(SdpAuthError::Missing));
        for value in ["QUJD", "!!!!", "", &"A".repeat(400)] {
            let changed = format!(
                "{}a=x-anyway-sdp-auth:{value}\r\n{}",
                &text[..line_start],
                &text[line_end..]
            );
            assert_eq!(
                check(&changed, &psk()),
                Err(SdpAuthError::Malformed),
                "{value}"
            );
        }
    }

    #[test]
    fn the_canonical_form_is_unambiguous() {
        let base = "v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\ns=x\r\nc=IN IP4 239.69.1.1/32\r\nt=0 0\r\n\
                    m=audio 5004 RTP/SAVP 97\r\na=rtpmap:97 L24/48000/2\r\n";
        let a = Sdp::parse(&format!("{base}a=ptime:1 2\r\na=mediaclk:3\r\n")).unwrap();
        let b = Sdp::parse(&format!("{base}a=ptime:1\r\na=mediaclk:2 3\r\n")).unwrap();
        let c = Sdp::parse(&format!("{base}a=ptime\r\na=mediaclk:2 3\r\n")).unwrap();
        let d = Sdp::parse(&format!("{base}a=ptime:\r\na=mediaclk:2 3\r\n")).unwrap();
        let forms: Vec<Vec<u8>> = [&a, &b, &c, &d]
            .iter()
            .map(|s| canonical(s, &s.media[0]))
            .collect();
        for i in 0..forms.len() {
            for j in i + 1..forms.len() {
                assert_ne!(forms[i], forms[j], "{i} {j}");
            }
        }
    }

    #[test]
    fn the_stream_must_be_in_the_description() {
        let sdp = Sdp::parse(&text()).unwrap();
        let mut other = stream();
        other.port = 6000;
        assert_eq!(
            verify(&psk(), &sdp, &other),
            Err(SdpAuthError::NoSuchStream)
        );
        // A value that is not base64 is not written.
        assert_eq!(
            describe(&psk(), &stream(), "not base64").err(),
            Some(SdpAuthError::Write)
        );
    }

    #[test]
    fn hostile_descriptions_never_panic() {
        let good = text().into_bytes();
        let key = psk();
        for cut in 0..=good.len() {
            let _ = check(&String::from_utf8_lossy(&good[..cut]), &key);
        }
        let mut x = 0x5eed_05d9_u64;
        for _ in 0..20_000 {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
            let mut bytes = good.clone();
            for k in 0..1 + (r % 4) as usize {
                let at = ((r >> (8 * k)) as usize) % bytes.len();
                bytes[at] = (r >> (16 + k)) as u8;
            }
            let _ = check(&String::from_utf8_lossy(&bytes), &key);
        }
    }
}
