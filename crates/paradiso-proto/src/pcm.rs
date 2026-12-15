// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Linear PCM payloads: L16 (RFC 3551) and L24 (RFC 3190).
//!
//! Samples are big-endian two's complement, interleaved by channel. The
//! conversions use `f32` in the range -1.0..1.0; every 24-bit value survives
//! a round trip through `f32` unchanged.

/// Payload sample encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Encoding {
    /// 16-bit big-endian linear PCM (RFC 3551).
    L16,
    /// 24-bit big-endian linear PCM (RFC 3190).
    L24,
}

impl Encoding {
    /// The size of one sample of one channel in a payload, in bytes.
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Encoding::L16 => 2,
            Encoding::L24 => 3,
        }
    }

    /// The encoding name used in an SDP `rtpmap` attribute.
    pub fn name(self) -> &'static str {
        match self {
            Encoding::L16 => "L16",
            Encoding::L24 => "L24",
        }
    }

    /// The encoding an SDP `rtpmap` name stands for (`L16` or `L24`, in any case), or `None`.
    pub fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("L16") {
            Some(Encoding::L16)
        } else if name.eq_ignore_ascii_case("L24") {
            Some(Encoding::L24)
        } else {
            None
        }
    }
}

/// Decodes as many whole samples as fit in both `payload` and `out`.
/// Returns the number of samples written.
pub fn decode_f32(encoding: Encoding, payload: &[u8], out: &mut [f32]) -> usize {
    let width = encoding.bytes_per_sample();
    let count = (payload.len() / width).min(out.len());
    match encoding {
        Encoding::L16 => {
            for (bytes, sample) in payload.as_chunks::<2>().0.iter().zip(out.iter_mut()) {
                *sample = i16::from_be_bytes(*bytes) as f32 / 32_768.0;
            }
        }
        Encoding::L24 => {
            for (bytes, sample) in payload.as_chunks::<3>().0.iter().zip(out.iter_mut()) {
                let value = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], 0]) >> 8;
                *sample = value as f32 / 8_388_608.0;
            }
        }
    }
    count
}

/// Encodes as many samples as fit in both `samples` and `out`, clipping to
/// full scale. Returns the number of bytes written.
pub fn encode_f32(encoding: Encoding, samples: &[f32], out: &mut [u8]) -> usize {
    let width = encoding.bytes_per_sample();
    let count = samples.len().min(out.len() / width);
    match encoding {
        Encoding::L16 => {
            for (sample, bytes) in samples.iter().zip(out.as_chunks_mut::<2>().0.iter_mut()) {
                let value = (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16;
                bytes.copy_from_slice(&value.to_be_bytes());
            }
        }
        Encoding::L24 => {
            for (sample, bytes) in samples.iter().zip(out.as_chunks_mut::<3>().0.iter_mut()) {
                let value = (sample * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                bytes.copy_from_slice(&value.to_be_bytes()[1..]);
            }
        }
    }
    count * width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l24_known_values() {
        let payload = [
            0x7f, 0xff, 0xff, 0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xff, 0xff, 0xff,
        ];
        let mut out = [0f32; 4];
        assert_eq!(decode_f32(Encoding::L24, &payload, &mut out), 4);
        assert_eq!(out[0], 8_388_607.0 / 8_388_608.0);
        assert_eq!(out[1], -1.0);
        assert_eq!(out[2], 1.0 / 8_388_608.0);
        assert_eq!(out[3], -1.0 / 8_388_608.0);
    }

    #[test]
    fn l24_every_edge_value_round_trips() {
        let values = [
            -8_388_608i32,
            -8_388_607,
            -1,
            0,
            1,
            12_345,
            8_388_606,
            8_388_607,
        ];
        for v in values {
            let bytes = &v.to_be_bytes()[1..];
            let mut sample = [0f32];
            decode_f32(Encoding::L24, bytes, &mut sample);
            let mut back = [0u8; 3];
            assert_eq!(encode_f32(Encoding::L24, &sample, &mut back), 3);
            assert_eq!(&back, bytes, "value {v}");
        }
    }

    #[test]
    fn l16_round_trips_and_clips() {
        for v in [i16::MIN, -1, 0, 1, i16::MAX] {
            let mut sample = [0f32];
            decode_f32(Encoding::L16, &v.to_be_bytes(), &mut sample);
            let mut back = [0u8; 2];
            encode_f32(Encoding::L16, &sample, &mut back);
            assert_eq!(back, v.to_be_bytes());
        }
        let mut out = [0u8; 4];
        encode_f32(Encoding::L16, &[2.0, -2.0], &mut out);
        assert_eq!(out, [0x7f, 0xff, 0x80, 0x00]);
    }

    #[test]
    fn partial_samples_are_ignored() {
        let mut out = [0f32; 4];
        assert_eq!(decode_f32(Encoding::L24, &[0; 7], &mut out), 2);
        let mut bytes = [0u8; 5];
        assert_eq!(encode_f32(Encoding::L24, &[0.0; 4], &mut bytes), 3);
    }
}
