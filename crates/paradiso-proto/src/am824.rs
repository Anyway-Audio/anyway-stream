// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The SMPTE ST 2110-31 AM824 subframe: where each field of one AES3
//! subframe sits in its 32-bit word (clause 5.4). Layout only.
//!
//! What the bits mean (parity, channel status, validity, block structure)
//! is AES3's, and is read and written by the `paradiso` crate's `am824`
//! module, not here. [`crate::pcm::decode_f32`] does not decode
//! [`crate::pcm::Encoding::Am824`] payloads.
//!
//! A word, most significant bit first: two bits that are zero, B (block
//! start), F (frame start), the P, C, U and V bits of the AES3 subframe,
//! and DATA24, the subframe's timeslots 4 to 27 with timeslot 27 as its
//! most significant bit. Words are big-endian (clause 5.3).

const B: u32 = 1 << 29;
const F: u32 = 1 << 28;
const P: u32 = 1 << 27;
const C: u32 = 1 << 26;
const U: u32 = 1 << 25;
const V: u32 = 1 << 24;
const DATA: u32 = 0x00ff_ffff;

/// One AM824 subframe (SMPTE ST 2110-31 clause 5.4), field by field.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subframe {
    /// B: the first subframe of an AES3 block.
    pub block_start: bool,
    /// F: the first subframe of an AES3 frame.
    pub frame_start: bool,
    /// P, copied from AES3 timeslot 31.
    pub parity: bool,
    /// C, copied from AES3 timeslot 30.
    pub channel_status: bool,
    /// U, copied from AES3 timeslot 29.
    pub user: bool,
    /// V, copied from AES3 timeslot 28.
    pub validity: bool,
    /// DATA24, AES3 timeslots 4 to 27, in the low 24 bits (timeslot 27 is
    /// bit 23). Bits above 23 are ignored by [`Subframe::to_bytes`].
    pub data: u32,
}

impl Subframe {
    /// A subframe carrying `data` (its low 24 bits), every flag false.
    pub fn new(data: u32) -> Subframe {
        Subframe {
            block_start: false,
            frame_start: false,
            parity: false,
            channel_status: false,
            user: false,
            validity: false,
            data: data & DATA,
        }
    }

    /// The subframe in a big-endian word. The top two bits, zero on the
    /// wire, are ignored.
    pub fn from_bytes(bytes: [u8; 4]) -> Subframe {
        let word = u32::from_be_bytes(bytes);
        Subframe {
            block_start: word & B != 0,
            frame_start: word & F != 0,
            parity: word & P != 0,
            channel_status: word & C != 0,
            user: word & U != 0,
            validity: word & V != 0,
            data: word & DATA,
        }
    }

    /// The subframe as a big-endian word, its top two bits zero.
    pub fn to_bytes(self) -> [u8; 4] {
        let flag = |set: bool, bit: u32| if set { bit } else { 0 };
        let word = flag(self.block_start, B)
            | flag(self.frame_start, F)
            | flag(self.parity, P)
            | flag(self.channel_status, C)
            | flag(self.user, U)
            | flag(self.validity, V)
            | self.data & DATA;
        word.to_be_bytes()
    }

    /// DATA24 as a signed 24-bit value, sign-extended: how a linear PCM
    /// sample is carried. Whether it *is* a sample is for AES3 to say.
    pub fn sample(self) -> i32 {
        ((self.data << 8) as i32) >> 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each field alone, at the position clause 5.4's figure gives it
    /// (bit 0 of the figure is the word's most significant bit).
    #[test]
    fn each_field_is_where_clause_5_4_puts_it() {
        type Set = fn(&mut Subframe);
        let cases: [(u32, Set); 6] = [
            (0x2000_0000, |s| s.block_start = true),
            (0x1000_0000, |s| s.frame_start = true),
            (0x0800_0000, |s| s.parity = true),
            (0x0400_0000, |s| s.channel_status = true),
            (0x0200_0000, |s| s.user = true),
            (0x0100_0000, |s| s.validity = true),
        ];
        for (word, set) in cases {
            let mut s = Subframe::new(0);
            set(&mut s);
            assert_eq!(s.to_bytes(), word.to_be_bytes(), "{word:#010x}");
            assert_eq!(Subframe::from_bytes(word.to_be_bytes()), s);
        }
        // DATA24: the figure's bit 8 (timeslot 27) is the most significant.
        let s = Subframe::new(0x80_0001);
        assert_eq!(s.to_bytes(), [0x00, 0x80, 0x00, 0x01]);
        let all = Subframe::from_bytes([0x3f, 0x12, 0x34, 0x56]);
        assert_eq!(
            all,
            Subframe {
                block_start: true,
                frame_start: true,
                parity: true,
                channel_status: true,
                user: true,
                validity: true,
                data: 0x12_3456,
            }
        );
        assert_eq!(all.to_bytes(), [0x3f, 0x12, 0x34, 0x56]);
    }

    #[test]
    fn the_top_two_bits_are_ignored_when_read_and_zero_when_written() {
        for top in [0x40u8, 0x80, 0xc0] {
            let s = Subframe::from_bytes([top | 0x15, 0xab, 0xcd, 0xef]);
            assert_eq!(s, Subframe::from_bytes([0x15, 0xab, 0xcd, 0xef]));
            assert_eq!(s.to_bytes(), [0x15, 0xab, 0xcd, 0xef]);
        }
        // DATA24 bits above 23 never reach the flags.
        let mut s = Subframe::new(0);
        s.data = 0xff00_0001;
        assert_eq!(s.to_bytes(), [0x00, 0x00, 0x00, 0x01]);
        assert_eq!(Subframe::new(0xffff_ffff).data, 0x00ff_ffff);
    }

    #[test]
    fn sample_is_data24_sign_extended() {
        for (data, value) in [
            (0x00_0000, 0),
            (0x00_0001, 1),
            (0x7f_ffff, 8_388_607),
            (0x80_0000, -8_388_608),
            (0xff_ffff, -1),
            (0x96_f872, 0x96_f872 - 0x100_0000),
        ] {
            assert_eq!(Subframe::new(data).sample(), value, "{data:#08x}");
        }
        // The flags do not leak into the sample.
        assert_eq!(Subframe::from_bytes([0x3f, 0xff, 0xff, 0xff]).sample(), -1);
        assert_eq!(Subframe::from_bytes([0x3f, 0x00, 0x00, 0x02]).sample(), 2);
    }
}
