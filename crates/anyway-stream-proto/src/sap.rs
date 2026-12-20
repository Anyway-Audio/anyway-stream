// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Session Announcement Protocol (RFC 2974), IPv4 and IPv6 origins,
//! without authentication, encryption or compression.

use alloc::vec::Vec;
use core::fmt;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The UDP port announcements are sent to.
pub const PORT: u16 = 9875;
/// The administratively scoped group AES67 devices announce on.
pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 255);

const SDP_MIME: &str = "application/sdp";

/// Why a SAP packet could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SapError {
    /// Shorter than its header, or than the lengths it declares.
    Truncated,
    /// The version field is not 1.
    BadVersion(u8),
    /// Encrypted or compressed payloads are not supported.
    Unsupported,
    /// Payload is not valid UTF-8.
    NotText,
}

impl fmt::Display for SapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SapError::Truncated => write!(f, "SAP packet truncated"),
            SapError::BadVersion(v) => write!(f, "SAP version {v}, expected 1"),
            SapError::Unsupported => write!(f, "SAP packet is encrypted or compressed"),
            SapError::NotText => write!(f, "SAP payload is not UTF-8 text"),
        }
    }
}

impl core::error::Error for SapError {}

/// A SAP packet (RFC 2974).
///
/// Its `Debug` output shows the payload with the keys of any `a=crypto`
/// line (RFC 4568 `inline:` key and salt) left out.
#[derive(Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SapPacket<'a> {
    /// True when this packet withdraws a session rather than announcing it.
    pub deletion: bool,
    /// With the origin, identifies one version of one announcement.
    pub id_hash: u16,
    /// The address of the announcing host, as the packet states it.
    pub origin: IpAddr,
    /// MIME type if the packet carried one; absent means SDP.
    pub payload_type: Option<&'a str>,
    /// The payload text (an SDP description, for the usual MIME type).
    pub payload: &'a str,
}

impl fmt::Debug for SapPacket<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SapPacket")
            .field("deletion", &self.deletion)
            .field("id_hash", &self.id_hash)
            .field("origin", &self.origin)
            .field("payload_type", &self.payload_type)
            .field(
                "payload",
                &crate::sdp::text_without_inline_keys(self.payload),
            )
            .finish()
    }
}

impl<'a> SapPacket<'a> {
    /// Reads a SAP packet from a datagram.
    pub fn parse(buf: &'a [u8]) -> Result<Self, SapError> {
        if buf.len() < 4 {
            return Err(SapError::Truncated);
        }
        let flags = buf[0];
        let version = flags >> 5;
        if version != 1 {
            return Err(SapError::BadVersion(version));
        }
        if flags & 0x03 != 0 {
            return Err(SapError::Unsupported);
        }
        let ipv6 = flags & 0x10 != 0;
        let deletion = flags & 0x04 != 0;
        let auth_len = buf[1] as usize * 4;
        let id_hash = u16::from_be_bytes([buf[2], buf[3]]);

        let origin_len = if ipv6 { 16 } else { 4 };
        let body_start = 4 + origin_len + auth_len;
        if buf.len() < body_start {
            return Err(SapError::Truncated);
        }
        let origin = if ipv6 {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[4..20]);
            IpAddr::V6(Ipv6Addr::from(octets))
        } else {
            IpAddr::V4(Ipv4Addr::new(buf[4], buf[5], buf[6], buf[7]))
        };

        let body = &buf[body_start..];
        // The payload type is optional; SDP always starts with "v=0".
        let (payload_type, payload) = if body.starts_with(b"v=0") {
            (None, body)
        } else {
            match body.iter().position(|&b| b == 0) {
                Some(nul) => {
                    let mime = core::str::from_utf8(&body[..nul]).map_err(|_| SapError::NotText)?;
                    (Some(mime), &body[nul + 1..])
                }
                None => (None, body),
            }
        };
        let payload = core::str::from_utf8(payload).map_err(|_| SapError::NotText)?;

        Ok(SapPacket {
            deletion,
            id_hash,
            origin,
            payload_type,
            payload,
        })
    }
}

/// The bytes before the SDP in an IPv4 announcement written by this
/// crate: the four of the header, the origin, and the payload type
/// ("application/sdp", ended by a zero byte).
pub const HEADER_LEN: usize = 4 + 4 + SDP_MIME.len() + 1;

/// Writes the first [`HEADER_LEN`] bytes of an announcement (or deletion)
/// of the session whose description will follow them, into `out`.
///
/// # Panics
///
/// If `out` is shorter than [`HEADER_LEN`].
pub fn write_header(out: &mut [u8], deletion: bool, id_hash: u16, origin: Ipv4Addr) {
    out[0] = 0x20 | if deletion { 0x04 } else { 0 };
    out[1] = 0;
    out[2..4].copy_from_slice(&id_hash.to_be_bytes());
    out[4..8].copy_from_slice(&origin.octets());
    out[8..8 + SDP_MIME.len()].copy_from_slice(SDP_MIME.as_bytes());
    out[HEADER_LEN - 1] = 0;
}

/// Turns the announcement in `packet` (as [`write_header`] made it) into a
/// deletion of the same session, or back: for a withdrawal that is sent
/// from the buffer the announcement was, with no copy.
///
/// # Panics
///
/// If `packet` is empty.
pub fn set_deletion(packet: &mut [u8], deletion: bool) {
    packet[0] = (packet[0] & !0x04) | if deletion { 0x04 } else { 0 };
}

/// Builds an announcement (or deletion) carrying `payload` as SDP.
///
/// For a deletion, send the description being withdrawn, as Dante devices
/// do; Dante Controller ignores a deletion that carries only the `o=` line.
pub fn write(deletion: bool, id_hash: u16, origin: Ipv4Addr, payload: &str) -> Vec<u8> {
    let mut out = vec![0; HEADER_LEN];
    write_header(&mut out, deletion, id_hash, origin);
    out.extend_from_slice(payload.as_bytes());
    out
}

/// A 16-bit hash of a session description, never zero, for the message
/// identifier field. It changes whenever the description changes.
pub fn id_hash(sdp: &str) -> u16 {
    id_hash_of_bytes(sdp.as_bytes())
}

/// [`id_hash`] of a description held as bytes.
pub fn id_hash_of_bytes(sdp: &[u8]) -> u16 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in sdp.iter().copied() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let folded = ((hash >> 16) ^ hash) as u16;
    if folded == 0 {
        1
    } else {
        folded
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn debug_output_leaves_out_inline_keys() {
        let key = "d0RmdmcmVCspeEc3QGZiNWpVLFJhQX1cfHAwJSoj";
        let sdp = format!(
            "v=0\r\no=- 9 1 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\n\
             m=audio 5004 RTP/SAVP 97\r\n\
             a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key}|2^20\r\n"
        );
        let packet = super::SapPacket {
            deletion: false,
            id_hash: 1,
            origin: core::net::IpAddr::from([192, 0, 2, 1]),
            payload_type: None,
            payload: &sdp,
        };
        for shown in [format!("{packet:?}"), format!("{packet:#?}")] {
            assert!(!shown.contains(key), "{shown}");
            assert!(shown.contains("inline:<redacted>|2^20"), "{shown}");
        }
    }

    use super::*;

    const SDP: &str = "v=0\r\no=- 1 1 IN IP4 192.0.2.5\r\ns=Test\r\n";

    #[test]
    fn round_trip() {
        let origin = Ipv4Addr::new(192, 0, 2, 5);
        let bytes = write(false, 0xabcd, origin, SDP);
        let p = SapPacket::parse(&bytes).unwrap();
        assert!(!p.deletion);
        assert_eq!(p.id_hash, 0xabcd);
        assert_eq!(p.origin, IpAddr::V4(origin));
        assert_eq!(p.payload_type, Some("application/sdp"));
        assert_eq!(p.payload, SDP);

        let bytes = write(true, 0xabcd, origin, "o=- 1 1 IN IP4 192.0.2.5\r\n");
        assert!(SapPacket::parse(&bytes).unwrap().deletion);
    }

    #[test]
    fn payload_type_is_optional() {
        let mut bytes = vec![0x20, 0, 0, 1, 192, 0, 2, 5];
        bytes.extend_from_slice(SDP.as_bytes());
        let p = SapPacket::parse(&bytes).unwrap();
        assert_eq!(p.payload_type, None);
        assert_eq!(p.payload, SDP);
    }

    #[test]
    fn skips_authentication_data() {
        let mut bytes = vec![0x20, 1, 0, 1, 192, 0, 2, 5, 0xaa, 0xbb, 0xcc, 0xdd];
        bytes.extend_from_slice(SDP.as_bytes());
        assert_eq!(SapPacket::parse(&bytes).unwrap().payload, SDP);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(SapPacket::parse(&[0x20, 0]), Err(SapError::Truncated));
        assert_eq!(
            SapPacket::parse(&[0x40, 0, 0, 0, 0, 0, 0, 0]),
            Err(SapError::BadVersion(2))
        );
        assert_eq!(
            SapPacket::parse(&[0x21, 0, 0, 0, 0, 0, 0, 0]),
            Err(SapError::Unsupported)
        );
        assert_eq!(
            SapPacket::parse(&[0x20, 9, 0, 0, 0, 0, 0, 0]),
            Err(SapError::Truncated)
        );
    }

    #[test]
    fn hash_tracks_content() {
        assert_ne!(id_hash(SDP), 0);
        assert_ne!(
            id_hash(SDP),
            id_hash("v=0\r\no=- 1 2 IN IP4 192.0.2.5\r\ns=Test\r\n")
        );
    }
}
