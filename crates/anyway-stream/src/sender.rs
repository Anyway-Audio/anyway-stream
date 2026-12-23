// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Turns audio into RTP packets.

use anyway_stream_proto::pcm::{self, Encoding};
use anyway_stream_proto::rtp::{RtpHeader, HEADER_LEN};

use crate::am824::{Am824Writer, ChannelStatus};

/// Builds the RTP packets of one stream: holds the payload type, encoding,
/// channel count, SSRC and the next sequence number.
pub struct Packetizer {
    payload_type: u8,
    encoding: Encoding,
    channels: usize,
    ssrc: u32,
    sequence: u16,
    /// AM824 streams only: what writes the AES3 framing.
    am824: Option<Am824Writer>,
}

impl Packetizer {
    /// A packetizer for a stream of `channels` channels in `encoding`, with RTP
    /// payload type `payload_type` (0 to 127) and synchronisation source
    /// `ssrc`. The first packet carries sequence number `first_sequence`; later
    /// ones count up, wrapping at 65,535.
    ///
    /// For [`Encoding::Am824`] the AES3 signals carry the 48 kHz PCM
    /// channel-status block ([`ChannelStatus::professional_pcm`]). **At
    /// any other rate, give the stream's own** with
    /// [`Packetizer::with_channel_status`]: otherwise every block states
    /// 48 kHz. [`crate::send_session::SendSession`] does so.
    ///
    /// # Panics
    ///
    /// For [`Encoding::Am824`] with 0 or an odd number of channels (see
    /// [`Am824Writer::new`]).
    pub fn new(
        payload_type: u8,
        encoding: Encoding,
        channels: usize,
        ssrc: u32,
        first_sequence: u16,
    ) -> Self {
        let am824 = (encoding == Encoding::Am824).then(|| {
            let status = ChannelStatus::professional_pcm(48_000).expect("48 kHz is a rate");
            Am824Writer::new(channels.min(u16::MAX as usize) as u16, status)
        });
        Packetizer {
            payload_type,
            encoding,
            channels,
            ssrc,
            sequence: first_sequence,
            am824,
        }
    }

    /// The packetizer with every AES3 signal carrying `status`, for an
    /// AM824 stream ([`Am824Writer::new`]); another is left as it is.
    pub fn with_channel_status(mut self, status: ChannelStatus) -> Self {
        if self.am824.is_some() {
            self.am824 = Some(Am824Writer::new(self.channels as u16, status));
        }
        self
    }

    /// Builds the packet whose first frame has RTP timestamp `timestamp`
    /// from interleaved `samples`, replacing the contents of `out`.
    ///
    /// For AM824 the AES3 block phase is taken from `timestamp`; a sender
    /// with a continuous media frame count gives it to
    /// [`Packetizer::packet_at`] instead, as a 32-bit timestamp's wrap is
    /// not a multiple of a block.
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
        self.packet_at(i64::from(timestamp), timestamp, samples, out)
    }

    /// [`Packetizer::packet_counted`] for the packet whose first frame is
    /// media frame `frame`, stamped `timestamp`. Only AM824 uses `frame`:
    /// its AES3 blocks start where `frame` is a multiple of 192
    /// ([`Am824Writer::write`]).
    #[must_use = "the counts are the reason to call this; use `packet` to drop them"]
    pub fn packet_at(
        &mut self,
        frame: i64,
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
        let encoded = match &mut self.am824 {
            Some(writer) => {
                let mut encoded = pcm::Encoded::default();
                encoded.bytes = writer.write(frame, samples, &mut out[HEADER_LEN..]);
                encoded
            }
            None => pcm::encode_f32_counted(self.encoding, samples, &mut out[HEADER_LEN..]),
        };
        self.sequence = self.sequence.wrapping_add(1);
        encoded
    }

    /// Skips `packets` sequence numbers, for packets not sent, so that the
    /// next packet's number is as far on as its timestamp.
    pub fn skip(&mut self, packets: u16) {
        self.sequence = self.sequence.wrapping_add(packets);
    }

    /// Gives the next packet this sequence number.
    pub(crate) fn number(&mut self, sequence: u16) {
        self.sequence = sequence;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream_proto::rtp::RtpPacket;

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
    /// AM824: four bytes a subframe, the AES3 framing written, the block
    /// phase taken from the media frame and not the timestamp, and the
    /// channel status the one given (48 kHz PCM by default).
    #[test]
    fn am824_packets_carry_aes3_subframes_phased_by_the_media_frame() {
        use anyway_stream_proto::am824::Subframe;
        let mut packetizer = Packetizer::new(121, Encoding::Am824, 2, 7, 0);
        let mut out = Vec::new();
        let samples = [0.5f32, -0.5, 0.25, -0.25];
        // Frame 192 (a block start), stamped 1000 (not one).
        let encoded = packetizer.packet_at(192, 1000, &samples, &mut out);
        assert_eq!(encoded.bytes, 16);
        let p = RtpPacket::parse(&out).unwrap();
        assert_eq!((p.header.timestamp, p.header.payload_type), (1000, 121));
        let words: Vec<Subframe> = p
            .payload
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| Subframe::from_bytes(*w))
            .collect();
        assert!(words[0].block_start && !words[1].block_start && !words[2].block_start);
        assert!(words[0].frame_start && !words[1].frame_start);
        assert_eq!(words[0].data, 0x40_0000);
        assert_eq!(words[1].data, 0xc0_0000);
        // Bit 0 of byte 0: professional.
        assert!(words[0].channel_status && words[1].channel_status);
        // By the timestamp alone, frame 1000 is no block start.
        packetizer.packet(1000, &samples, &mut out);
        let p = RtpPacket::parse(&out).unwrap();
        assert!(!Subframe::from_bytes(p.payload[..4].try_into().unwrap()).block_start);

        // Another rate's block: byte 0 bits 6-7 say 44.1 kHz (01), so
        // frame 7 of the block carries 1.
        let status = ChannelStatus::professional_pcm(44_100).unwrap();
        let mut packetizer =
            Packetizer::new(121, Encoding::Am824, 2, 7, 0).with_channel_status(status);
        let frames = vec![0f32; 2 * 8];
        let _ = packetizer.packet_at(0, 0, &frames, &mut out);
        let p = RtpPacket::parse(&out).unwrap();
        let bit = |frame: usize| {
            Subframe::from_bytes(p.payload[frame * 8..frame * 8 + 4].try_into().unwrap())
                .channel_status
        };
        assert_eq!((bit(6), bit(7)), (status.bit(6), status.bit(7)));
        assert!(bit(7) || bit(6));
    }

    #[test]
    #[should_panic]
    fn am824_with_an_odd_channel_count_is_refused() {
        let _ = Packetizer::new(121, Encoding::Am824, 3, 7, 0);
    }

    #[test]
    fn a_channel_status_changes_nothing_but_am824() {
        let status = ChannelStatus::professional_pcm(96_000).unwrap();
        let mut packetizer =
            Packetizer::new(97, Encoding::L24, 1, 7, 0).with_channel_status(status);
        let mut out = Vec::new();
        packetizer.packet(0, &[0.5], &mut out);
        assert_eq!(RtpPacket::parse(&out).unwrap().payload, &[0x40, 0, 0]);
    }
}
