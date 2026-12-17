// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! AES3 channel status (AES3-2) and subframe parity (AES3-3 4.9).

use paradiso_proto::am824::Subframe;

/// A block's channel-status bits: AES3-2 5.2 puts bit n of the block,
/// carried in the C bit of block frame n, at byte n / 8, bit n % 8 (bit 0
/// of each byte is sent first). Numeric fields are least significant bit
/// first.
///
/// Byte 0 bit 0 tells professional use (AES3-2) from consumer use (IEC
/// 60958-3, whose meanings past that bit AES3-2 5.5.0 note 1 leaves to it;
/// they are not interpreted here beyond [`ChannelStatus::non_audio`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelStatus(pub [u8; 24]);

/// The CRCC of AES3-2 5.5.11 and Annex C over `bytes[..23]`: generator
/// x^8 + x^4 + x^3 + x^2 + 1, every stage starting at 1, bits taken in the
/// order they are sent (least significant first). In software that is the
/// reflected CRC-8: polynomial 0xB8, initial value 0xFF, no final XOR.
pub fn crcc(bytes: &[u8; 24]) -> u8 {
    let mut crc = 0xffu8;
    for &byte in &bytes[..23] {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xb8
            } else {
                crc >> 1
            };
        }
    }
    crc
}

impl ChannelStatus {
    /// Byte 0 bit 0: professional use of the block (AES3-2 5.5.0).
    pub fn professional(&self) -> bool {
        self.0[0] & 0x01 != 0
    }

    /// Byte 0 bit 1: the audio sample word is not linear PCM (AES3-2
    /// 5.5.0, and SMPTE ST 337 6.2 for data). Read the same way in consumer
    /// mode, the safe reading (IEC 60958-3, not read here, defines it there).
    pub fn non_audio(&self) -> bool {
        self.0[0] & 0x02 != 0
    }

    /// The channel-status bit that block frame `frame` (0 to 191) carries.
    pub fn bit(&self, frame: usize) -> bool {
        self.0[frame / 8] >> (frame % 8) & 1 != 0
    }

    /// Whether byte 23 holds the CRCC of bytes 0 to 22 (AES3-2 5.5.11):
    /// `Some` in professional mode only. AES3-2 defines the CRCC for
    /// professional use; a consumer block is taken to have none.
    pub fn crc_ok(&self) -> Option<bool> {
        self.professional().then(|| crcc(&self.0) == self.0[23])
    }

    /// The block with byte 23 set to the CRCC of bytes 0 to 22.
    pub fn with_crc(mut self) -> ChannelStatus {
        self.0[23] = crcc(&self.0);
        self
    }

    /// The sampling frequency the block states, in hertz, in professional
    /// mode: from byte 4 bits 3 to 6 when they give one (AES3-2 5.5.4),
    /// otherwise from byte 0 bits 6 and 7 (5.5.0). `None` when neither
    /// does, or in consumer mode. The 1/1.001 scaling flag (byte 4 bit 7)
    /// is not applied.
    pub fn sample_rate(&self) -> Option<u32> {
        if !self.professional() {
            return None;
        }
        let byte_4 = match self.0[4] >> 3 & 0x0f {
            0b0001 => Some(24_000),
            0b0010 => Some(96_000),
            0b0011 => Some(192_000),
            0b0100 => Some(384_000),
            0b1001 => Some(22_050),
            0b1010 => Some(88_200),
            0b1011 => Some(176_400),
            0b1100 => Some(352_800),
            _ => None,
        };
        byte_4.or(match self.0[0] >> 6 {
            0b10 => Some(48_000),
            0b01 => Some(44_100),
            0b11 => Some(32_000),
            _ => None,
        })
    }

    /// The block a Paradiso sender writes for linear PCM at `sample_rate`
    /// (44.1, 48 or 96 kHz; `None` for another), from AES3-2 5.5.0 to
    /// 5.5.11:
    ///
    /// * byte 0: professional, linear PCM, no emphasis, lock not
    ///   indicated, and the rate (48 or 44.1 kHz; 96 kHz is "not
    ///   indicated" here and given in byte 4);
    /// * byte 1: channel mode not indicated, no user information;
    /// * byte 2: 24-bit words, the auxiliary bits carrying audio, alignment
    ///   level not indicated;
    /// * byte 4: 96 kHz, at that rate;
    /// * byte 23: the CRCC; every other byte 0.
    ///
    /// That meets the "standard" level of AES3-2 5.3.1.2: bytes 0, 1, 2 and
    /// 23 encoded.
    pub fn professional_pcm(sample_rate: u32) -> Option<ChannelStatus> {
        let (byte_0, byte_4) = match sample_rate {
            48_000 => (0x85, 0x00),
            44_100 => (0x45, 0x00),
            96_000 => (0x05, 0x10),
            _ => return None,
        };
        let mut bytes = [0u8; 24];
        bytes[0] = byte_0;
        bytes[2] = 0x2c;
        bytes[4] = byte_4;
        Some(ChannelStatus(bytes).with_crc())
    }
}

/// Whether a subframe's parity is right: AES3-3 4.9 makes timeslots 4 to
/// 31 (DATA24, V, U, C and P) hold an even number of ones.
pub fn parity_ok(subframe: Subframe) -> bool {
    let bits = subframe.data & 0x00ff_ffff;
    let flags = [
        subframe.validity,
        subframe.user,
        subframe.channel_status,
        subframe.parity,
    ];
    let ones = bits.count_ones() + flags.iter().filter(|&&f| f).count() as u32;
    ones.is_multiple_of(2)
}

/// The P bit that makes a word's parity even (AES3-3 4.9).
pub(crate) fn parity_bit(data: u32, validity: bool, user: bool, channel_status: bool) -> bool {
    let ones = (data & 0x00ff_ffff).count_ones()
        + u32::from(validity)
        + u32::from(user)
        + u32::from(channel_status);
    ones % 2 == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(set: &[(usize, u8)]) -> [u8; 24] {
        let mut bytes = [0u8; 24];
        for &(at, value) in set {
            bytes[at] = value;
        }
        bytes
    }

    /// AES3-2 Annex C's two examples: example 1 sets byte 0 bits 0, 2, 3, 4
    /// and 5, byte 1 bit 1 and byte 4 bit 1, and gives CRCC 0x9B; example 2
    /// sets byte 0 bit 0 alone and gives 0x32.
    #[test]
    fn the_crcc_reproduces_both_annex_c_examples() {
        assert_eq!(crcc(&block(&[(0, 0x3d), (1, 0x02), (4, 0x02)])), 0x9b);
        assert_eq!(crcc(&block(&[(0, 0x01)])), 0x32);
        // Byte 23 itself is not part of the check.
        assert_eq!(crcc(&block(&[(0, 0x01), (23, 0xff)])), 0x32);
    }

    /// The writer's default blocks and their CRCC (derived from AES3-2
    /// 5.5.0 to 5.5.11 and pinned here).
    #[test]
    fn the_default_blocks_are_as_designed() {
        for (rate, head, crc) in [
            (48_000, [0x85, 0x00, 0x2c, 0x00, 0x00], 0x2b),
            (44_100, [0x45, 0x00, 0x2c, 0x00, 0x00], 0x6e),
            (96_000, [0x05, 0x00, 0x2c, 0x00, 0x10], 0xcc),
        ] {
            let status = ChannelStatus::professional_pcm(rate).unwrap();
            assert_eq!(status.0[..5], head, "{rate}");
            assert!(status.0[5..23].iter().all(|&b| b == 0), "{rate}");
            assert_eq!(status.0[23], crc, "{rate}");
            assert_eq!(status.crc_ok(), Some(true));
            assert!(status.professional());
            assert!(!status.non_audio());
            assert_eq!(status.sample_rate(), Some(rate));
        }
        for rate in [32_000, 88_200, 176_400, 192_000, 0] {
            assert_eq!(ChannelStatus::professional_pcm(rate), None, "{rate}");
        }
    }

    #[test]
    fn crc_ok_is_for_professional_blocks_only() {
        let mut status = ChannelStatus::professional_pcm(48_000).unwrap();
        status.0[23] ^= 0x01;
        assert_eq!(status.crc_ok(), Some(false));
        assert_eq!(status.with_crc().crc_ok(), Some(true));
        let consumer = ChannelStatus(block(&[(0, 0x02)]));
        assert!(!consumer.professional());
        assert!(consumer.non_audio());
        assert_eq!(consumer.crc_ok(), None);
        assert_eq!(consumer.sample_rate(), None);
    }

    /// C bit n is byte n / 8, bit n % 8 (AES3-2 5.2).
    #[test]
    fn bit_n_is_byte_n_over_8_bit_n_mod_8() {
        for n in 0..192 {
            let mut bytes = [0u8; 24];
            bytes[n / 8] = 1 << (n % 8);
            let status = ChannelStatus(bytes);
            for m in 0..192 {
                assert_eq!(status.bit(m), m == n, "{n} {m}");
            }
        }
        // Byte 0 bit 1, the non-audio flag, is the block's second bit.
        let status = ChannelStatus(block(&[(0, 0x02)]));
        assert!(status.bit(1) && status.non_audio());
    }

    #[test]
    fn stated_rates() {
        for (byte_0, byte_4, rate) in [
            (0x81, 0x00, Some(48_000)),
            (0x41, 0x00, Some(44_100)),
            (0xc1, 0x00, Some(32_000)),
            (0x01, 0x00, None),
            (0x01, 0x10, Some(96_000)),
            (0x01, 0x18, Some(192_000)),
            (0x01, 0x50, Some(88_200)),
            (0x01, 0x58, Some(176_400)),
            (0x81, 0x10, Some(96_000)),
            (0x01, 0x28, None), // reserved
            (0x01, 0x80, None), // the scaling flag alone
        ] {
            let status = ChannelStatus(block(&[(0, byte_0), (4, byte_4)]));
            assert_eq!(status.sample_rate(), rate, "{byte_0:#04x} {byte_4:#04x}");
        }
    }

    #[test]
    fn parity_is_even_over_timeslots_4_to_31() {
        let mut s = Subframe::new(0);
        assert!(parity_ok(s));
        s.data = 0x00_0001;
        assert!(!parity_ok(s));
        s.parity = true;
        assert!(parity_ok(s));
        s.validity = true;
        assert!(!parity_ok(s));
        s.user = true;
        assert!(parity_ok(s));
        s.channel_status = true;
        assert!(!parity_ok(s));
        // B and F are not part of it.
        s.parity = false;
        s.block_start = true;
        s.frame_start = true;
        assert!(parity_ok(s));
        for data in [0u32, 1, 0x96_f872, 0xff_ffff, 0x80_0000] {
            for flags in 0..8u32 {
                let (v, u, c) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
                let mut s = Subframe::new(data);
                s.validity = v;
                s.user = u;
                s.channel_status = c;
                s.parity = parity_bit(data, v, u, c);
                assert!(parity_ok(s), "{data:#x} {flags}");
            }
        }
    }
}
