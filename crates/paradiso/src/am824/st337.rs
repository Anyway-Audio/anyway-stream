// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! SMPTE ST 337 data-burst preambles, matched in DATA24 (AES3 timeslots 4
//! to 27, timeslot 27 the most significant bit). Detection only: bursts
//! are not decoded.
//!
//! Pa and Pb are the sync words (ST 337 7.2.1, Table 6), each MSB-aligned
//! at timeslot 27, at 16, 20 or 24 bits. Words of 20 or 24 bits may reach
//! a receiver cut to 16 or 20 by equipment that does not comply (Annex
//! B.1, B.3), so a longer form is also matched on its top bits. Pc's
//! `data_mode` (DATA24 bits 13 and 14 at every word length, 7.2.4.3) must
//! name the length the preamble was sent at; `data_type` is not checked.

/// What a Pa, Pb pair matched as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Preamble {
    /// The `data_mode` Pc must carry: 0 for 16-bit, 1 for 20-bit and 2
    /// for 24-bit words, of the length sent (before any truncation).
    pub mode: u8,
    /// Whether the match fixes 40 or more sync bits (mutes at once), not
    /// 32 (mutes only when confirmed).
    pub strong: bool,
}

/// DATA24 bits 4 to 7: timeslots 8 to 11, required zero for 16-bit words.
const LOW_BYTE_HIGH_NIBBLE: u32 = 0x0000_00f0;

/// Pa and Pb, by their DATA24 values, as one of the six forms: exact
/// matches first, so a whole 24-bit preamble is classed by its 48 bits.
pub(crate) fn classify(pa: u32, pb: u32) -> Option<Preamble> {
    let (pa, pb) = (pa & 0x00ff_ffff, pb & 0x00ff_ffff);
    let zero_4_to_7 = pa & LOW_BYTE_HIGH_NIBBLE == 0 && pb & LOW_BYTE_HIGH_NIBBLE == 0;
    let strong = |mode| Some(Preamble { mode, strong: true });
    let weak = |mode| {
        Some(Preamble {
            mode,
            strong: false,
        })
    };
    if pa == 0x96_f872 && pb == 0xa5_4e1f {
        // 24-bit.
        strong(2)
    } else if pa >> 4 == 0x6_f872 && pb >> 4 == 0x5_4e1f {
        // 20-bit; timeslots 4 to 7 only recommended zero.
        strong(1)
    } else if pa >> 8 == 0xf872 && pb >> 8 == 0x4e1f && zero_4_to_7 {
        // 16-bit.
        weak(0)
    } else if pa >> 4 == 0x9_6f87 && pb >> 4 == 0xa_54e1 {
        // 24-bit cut to 20.
        strong(2)
    } else if pa >> 8 == 0x96f8 && pb >> 8 == 0xa54e && zero_4_to_7 {
        // 24-bit cut to 16.
        weak(2)
    } else if pa >> 8 == 0x6f87 && pb >> 8 == 0x54e1 && zero_4_to_7 {
        // 20-bit cut to 16.
        weak(1)
    } else {
        None
    }
}

/// Pc's `data_mode` (ST 337 7.2.4.3): DATA24 bits 13 and 14.
pub(crate) fn data_mode(pc: u32) -> u8 {
    (pc >> 13 & 3) as u8
}

/// Whether a word could be part of an extended sync (ST 337 7.4, Annex A):
/// DATA24 bits 4 to 23 zero.
pub(crate) fn quiet(word: u32) -> bool {
    word & 0x00ff_fff0 == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The preambles of ST 337 Table 6 in DATA24, with the low bits the
    /// test may set: (Pa, Pb, the form's data_mode, strong).
    pub(crate) const FORMS: [(u32, u32, u8, bool); 6] = [
        (0x96_f872, 0xa5_4e1f, 2, true),
        (0x6f_8720, 0x54_e1f0, 1, true),
        (0xf8_7200, 0x4e_1f00, 0, false),
        (0x96_f870, 0xa5_4e10, 2, true),
        (0x96_f800, 0xa5_4e00, 2, false),
        (0x6f_8700, 0x54_e100, 1, false),
    ];

    #[test]
    fn each_form_is_classed_by_its_fixed_bits() {
        for (pa, pb, mode, strong) in FORMS {
            assert_eq!(classify(pa, pb), Some(Preamble { mode, strong }), "{pa:#x}");
        }
        // Low bits that are only recommended zero are ignored.
        assert_eq!(classify(0x6f_872f, 0x54_e1fa).unwrap().mode, 1);
        assert_eq!(classify(0xf8_720f, 0x4e_1f03).unwrap().mode, 0);
        assert_eq!(
            classify(0x96_f87f, 0xa5_4e1c).unwrap(),
            Preamble {
                mode: 2,
                strong: true
            }
        );
        assert!(!classify(0x96_f80f, 0xa5_4e0f).unwrap().strong);
        // ... but bits 4 to 7 must be zero in 16-bit forms.
        assert_eq!(classify(0xf8_7210, 0x4e_1f00), None);
        assert_eq!(classify(0xf8_7200, 0x4e_1f80), None);
        assert_eq!(classify(0x96_f840, 0xa5_4e00), None);
        assert_eq!(classify(0x6f_8700, 0x54_e110), None);
        // Pa alone, Pb alone, swapped, or audio-like words: no match.
        assert_eq!(classify(0x96_f872, 0x00_0000), None);
        assert_eq!(classify(0x00_0000, 0xa5_4e1f), None);
        assert_eq!(classify(0xa5_4e1f, 0x96_f872), None);
        assert_eq!(classify(0, 0), None);
        // Bits above DATA24 are not part of it.
        assert_eq!(classify(0x3f96_f872, 0x0fa5_4e1f).unwrap().mode, 2);
    }

    #[test]
    fn data_mode_is_bits_13_and_14() {
        assert_eq!(data_mode(0), 0);
        assert_eq!(data_mode(1 << 13), 1);
        assert_eq!(data_mode(2 << 13), 2);
        assert_eq!(data_mode(3 << 13), 3);
        assert_eq!(data_mode(0xff_9fff), 0);
    }

    #[test]
    fn quiet_is_bits_4_to_23_zero() {
        assert!(quiet(0) && quiet(0x0f) && quiet(0x3f00_000f));
        assert!(!quiet(0x10) && !quiet(0x80_0000));
    }
}
