// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Turns audio into RTP packets.

use paradiso_proto::pcm::{self, Encoding};
use paradiso_proto::rtp::{RtpHeader, HEADER_LEN};

/// Builds the RTP packets of one stream: holds the payload type, encoding,
/// channel count, SSRC and the next sequence number.
pub struct Packetizer {
    payload_type: u8,
    encoding: Encoding,
    channels: usize,
    ssrc: u32,
    sequence: u16,
}

impl Packetizer {
    /// A packetizer for a stream of `channels` channels in `encoding`, with RTP
    /// payload type `payload_type` (0 to 127) and synchronisation source
    /// `ssrc`. The first packet carries sequence number `first_sequence`; later
    /// ones count up, wrapping at 65,535.
    pub fn new(
        payload_type: u8,
        encoding: Encoding,
        channels: usize,
        ssrc: u32,
        first_sequence: u16,
    ) -> Self {
        Packetizer {
            payload_type,
            encoding,
            channels,
            ssrc,
            sequence: first_sequence,
        }
    }

    /// Builds the packet whose first frame has RTP timestamp `timestamp`
    /// from interleaved `samples`, replacing the contents of `out`.
    pub fn packet(&mut self, timestamp: u32, samples: &[f32], out: &mut Vec<u8>) {
        let _counts = self.packet_counted(timestamp, samples, out);
    }

    /// [`Packetizer::packet`], saying what the encoding did: for F32 how
    /// many samples were NaN or ±infinity, or subnormal, and written as
    /// zero ([`pcm::encode_f32_counted`]). No allocation once `out` has
    /// room for the packet.
    #[must_use = "the counts are the reason to call this; use `packet` to drop them"]
    pub fn packet_counted(
        &mut self,
        timestamp: u32,
        samples: &[f32],
        out: &mut Vec<u8>,
    ) -> pcm::Encoded {
        debug_assert_eq!(samples.len() % self.channels, 0);
        let payload_len = self.encoding.payload_bytes(samples.len());
        out.clear();
        out.resize(HEADER_LEN + payload_len, 0);
        RtpHeader {
            marker: false,
            payload_type: self.payload_type,
            sequence: self.sequence,
            timestamp,
            ssrc: self.ssrc,
        }
        .write(out);
        let encoded = pcm::encode_f32_counted(self.encoding, samples, &mut out[HEADER_LEN..]);
        self.sequence = self.sequence.wrapping_add(1);
        encoded
    }

    /// Skips `packets` sequence numbers, for packets not sent, so that the
    /// next packet's number is as far on as its timestamp.
    pub fn skip(&mut self, packets: u16) {
        self.sequence = self.sequence.wrapping_add(packets);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paradiso_proto::rtp::RtpPacket;

    #[test]
    fn packets_carry_the_audio_and_count_up() {
        let mut packetizer = Packetizer::new(97, Encoding::L24, 2, 7, u16::MAX);
        let mut out = Vec::new();
        packetizer.packet(4800, &[0.5, -0.5, 0.25, -0.25], &mut out);
        let p = RtpPacket::parse(&out).unwrap();
        assert_eq!(p.header.sequence, u16::MAX);
        assert_eq!(
            (p.header.timestamp, p.header.ssrc, p.header.payload_type),
            (4800, 7, 97)
        );
        assert_eq!(p.payload, &[0x40, 0, 0, 0xc0, 0, 0, 0x20, 0, 0, 0xe0, 0, 0]);

        packetizer.packet(4802, &[0.0, 0.0], &mut out);
        let p = RtpPacket::parse(&out).unwrap();
        assert_eq!(p.header.sequence, 0);
        assert_eq!(p.payload.len(), 6);
    }
}
