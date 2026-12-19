// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The channel mask (`WAVEFORMATEXTENSIBLE.dwChannelMask`) the tool puts
//! in the formats it asks for: the same mask the card's own formats carry
//! (`AnywayChannelMask` in `windows-driver/src/circuit.c`), so that an
//! exclusive-mode format or a written device format is one the card
//! offers. The card refuses a 2-channel format with mask 0
//! (`AUDCLNT_E_UNSUPPORTED_FORMAT`, 0x88890008), and a 2-channel device
//! format with mask 0 broke shared mode until the device was reinstalled.
//!
//! The masks are ksmedia.h's `KSAUDIO_SPEAKER_*` (Microsoft Learn,
//! "Channel Mask" and "Exposing Multichannel Nodes"), built from the
//! `SPEAKER_*` positions.

const SPEAKER_FRONT_LEFT: u32 = 0x1;
const SPEAKER_FRONT_RIGHT: u32 = 0x2;
const SPEAKER_FRONT_CENTER: u32 = 0x4;
const SPEAKER_LOW_FREQUENCY: u32 = 0x8;
const SPEAKER_BACK_LEFT: u32 = 0x10;
const SPEAKER_BACK_RIGHT: u32 = 0x20;
const SPEAKER_SIDE_LEFT: u32 = 0x200;
const SPEAKER_SIDE_RIGHT: u32 = 0x400;

/// KSAUDIO_SPEAKER_STEREO (0x3).
pub const STEREO: u32 = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;
/// KSAUDIO_SPEAKER_QUAD (0x33).
pub const QUAD: u32 = STEREO | SPEAKER_BACK_LEFT | SPEAKER_BACK_RIGHT;
/// KSAUDIO_SPEAKER_5POINT1 (0x3F).
pub const FIVE_POINT_ONE: u32 = QUAD | SPEAKER_FRONT_CENTER | SPEAKER_LOW_FREQUENCY;
/// KSAUDIO_SPEAKER_7POINT1_SURROUND (0x63F): 7.1 with side speakers.
pub const SEVEN_POINT_ONE_SURROUND: u32 = FIVE_POINT_ONE | SPEAKER_SIDE_LEFT | SPEAKER_SIDE_RIGHT;

/// The card's mask for `channels`: a speaker layout at 2, 4, 6 and 8
/// channels, none (0, "direct out") at any other count, as the card.
pub fn channel_mask(channels: u16) -> u32 {
    match channels {
        2 => STEREO,
        4 => QUAD,
        6 => FIVE_POINT_ONE,
        8 => SEVEN_POINT_ONE_SURROUND,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_are_the_documented_values() {
        assert_eq!(STEREO, 0x3);
        assert_eq!(QUAD, 0x33);
        assert_eq!(FIVE_POINT_ONE, 0x3F);
        assert_eq!(SEVEN_POINT_ONE_SURROUND, 0x63F);
        for n in [2u16, 4, 6, 8] {
            assert_eq!(channel_mask(n).count_ones(), u32::from(n));
        }
        for n in [1u16, 3, 5, 7, 16, 64, 256] {
            assert_eq!(channel_mask(n), 0);
        }
    }

    /// The table matches the driver's `AnywayChannelMask`, case by case.
    #[test]
    fn masks_match_the_driver() {
        let source = include_str!("../../../windows-driver/src/circuit.c");
        let body = source
            .split("AnywayChannelMask(_In_ ULONG Channels)")
            .nth(1)
            .expect("AnywayChannelMask in circuit.c");
        let body = &body[..body.find("\n}").expect("end of AnywayChannelMask")];
        let mut cases = Vec::new();
        let mut lines = body.lines().map(str::trim);
        while let Some(l) = lines.next() {
            if let Some(n) = l.strip_prefix("case ").and_then(|r| r.strip_suffix(':')) {
                let ret = lines.next().expect("a return after the case");
                let hex = ret
                    .strip_prefix("return 0x")
                    .and_then(|r| r.split('u').next())
                    .expect("return 0x...u");
                cases.push((
                    n.parse::<u16>().unwrap(),
                    u32::from_str_radix(hex, 16).unwrap(),
                ));
            }
        }
        assert_eq!(cases.len(), 4, "{cases:?}");
        for (n, mask) in cases {
            assert_eq!(channel_mask(n), mask, "{n} channels");
        }
        let default = body.split("default:").nth(1).expect("a default case");
        assert_eq!(default.trim_start().lines().next(), Some("return 0;"));
    }
}
