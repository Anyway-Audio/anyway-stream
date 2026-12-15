// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! RTP fixed header (RFC 3550).

use core::fmt;

/// Length of the fixed header, without CSRC entries or extensions.
pub const HEADER_LEN: usize = 12;

/// Why an RTP packet could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtpError {
    /// Shorter than the fixed header, or than the lengths the header declares.
    Truncated,
    /// Version field is not 2.
    BadVersion(u8),
    /// Padding bit set but the padding count is zero or larger than the payload.
    BadPadding,
}

impl fmt::Display for RtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RtpError::Truncated => write!(f, "RTP packet truncated"),
            RtpError::BadVersion(v) => write!(f, "RTP version {v}, expected 2"),
            RtpError::BadPadding => write!(f, "RTP padding count invalid"),
        }
    }
}

impl std::error::Error for RtpError {}

/// The fixed fields of an RTP header (RFC 3550, 5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    /// The marker bit.
    pub marker: bool,
    /// The payload type (7 bits).
    pub payload_type: u8,
    /// The sequence number.
    pub sequence: u16,
    /// The RTP timestamp, in sampling periods.
    pub timestamp: u32,
    /// The synchronisation source identifier.
    pub ssrc: u32,
}

impl RtpHeader {
    /// Writes the 12-byte fixed header (no CSRC, no extension, no padding).
    ///
    /// Panics if `out` is shorter than [`HEADER_LEN`].
    pub fn write(&self, out: &mut [u8]) {
        out[0] = 0x80;
        out[1] = (self.payload_type & 0x7f) | if self.marker { 0x80 } else { 0 };
        out[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        out[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        out[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
    }
}

/// A parsed packet borrowing its payload from the receive buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RtpPacket<'a> {
    /// The packet's fixed header.
    pub header: RtpHeader,
    /// The payload, without any padding.
    pub payload: &'a [u8],
}

impl<'a> RtpPacket<'a> {
    /// Parses a packet, skipping CSRC entries and any header extension and
    /// removing padding.
    pub fn parse(buf: &'a [u8]) -> Result<Self, RtpError> {
        if buf.len() < HEADER_LEN {
            return Err(RtpError::Truncated);
        }
        let version = buf[0] >> 6;
        if version != 2 {
            return Err(RtpError::BadVersion(version));
        }
        let has_padding = buf[0] & 0x20 != 0;
        let has_extension = buf[0] & 0x10 != 0;
        let csrc_count = (buf[0] & 0x0f) as usize;

        let mut offset = HEADER_LEN + 4 * csrc_count;
        if has_extension {
            if buf.len() < offset + 4 {
                return Err(RtpError::Truncated);
            }
            let words = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
            offset += 4 + 4 * words;
        }
        if buf.len() < offset {
            return Err(RtpError::Truncated);
        }
        let mut end = buf.len();
        if has_padding {
            let count = buf[end - 1] as usize;
            if count == 0 || count > end - offset {
                return Err(RtpError::BadPadding);
            }
            end -= count;
        }

        Ok(RtpPacket {
            header: RtpHeader {
                marker: buf[1] & 0x80 != 0,
                payload_type: buf[1] & 0x7f,
                sequence: u16::from_be_bytes([buf[2], buf[3]]),
                timestamp: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
                ssrc: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            },
            payload: &buf[offset..end],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> RtpHeader {
        RtpHeader {
            marker: false,
            payload_type: 97,
            sequence: 0xfffe,
            timestamp: 0xdead_beef,
            ssrc: 0x1234_5678,
        }
    }

    #[test]
    fn round_trip() {
        let mut buf = [0u8; 15];
        header().write(&mut buf);
        buf[12..].copy_from_slice(&[1, 2, 3]);
        let p = RtpPacket::parse(&buf).unwrap();
        assert_eq!(p.header, header());
        assert_eq!(p.payload, &[1, 2, 3]);
    }

    #[test]
    fn skips_csrc_extension_and_padding() {
        let mut buf = vec![0u8; 12];
        header().write(&mut buf);
        buf[0] |= 0x20 | 0x10 | 0x01; // padding, extension, one CSRC
        buf.extend_from_slice(&[0; 4]); // CSRC
        buf.extend_from_slice(&[0xbe, 0xde, 0, 1, 9, 9, 9, 9]); // extension, one word
        buf.extend_from_slice(&[7, 8, 9]); // payload
        buf.extend_from_slice(&[0, 0, 3]); // padding, count 3
        let p = RtpPacket::parse(&buf).unwrap();
        assert_eq!(p.payload, &[7, 8, 9]);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(RtpPacket::parse(&[0x80; 11]), Err(RtpError::Truncated));
        let mut buf = [0u8; 12];
        header().write(&mut buf);
        buf[0] = 0x40;
        assert_eq!(RtpPacket::parse(&buf), Err(RtpError::BadVersion(1)));
        buf[0] = 0x80 | 0x20; // padding flag on an empty payload
        assert_eq!(RtpPacket::parse(&buf), Err(RtpError::BadPadding));
        buf[0] = 0x80 | 0x10; // extension flag with no extension
        assert_eq!(RtpPacket::parse(&buf), Err(RtpError::Truncated));
    }
}
