// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Sample payloads: L16 (RFC 3551), L20 and L24 (RFC 3190) linear PCM,
//! Anyway Stream's own 32-bit float ([`F32_NAME`]), and the SMPTE ST 2110-31
//! AM824 subframes, whose layout is in [`crate::am824`].
//!
//! Samples are big-endian, interleaved by channel. The conversions use `f32`
//! with 1.0 as full scale; every 16-, 20- and 24-bit value survives a round
//! trip through `f32` unchanged. Nothing here allocates.

/// The SDP `rtpmap` encoding name of [`Encoding::F32`].
///
/// A name in the `x.` tree (RFC 6838 3.4), which can never be registered,
/// so it can never collide with a registered format. Read in any case
/// (RFC 6838 4.2, RFC 4855 3).
///
/// Before the rename to Anyway Stream this was `x.paradiso-F32`; that name is
/// still read ([`F32_NAME_LEGACY`]) and no longer written.
pub const F32_NAME: &str = "x.anyway-F32";

/// The name [`Encoding::F32`] had before the rename (`x.paradiso-F32`), read
/// by [`Encoding::from_name`] so that a sender of the earlier betas is still
/// understood. Never written.
pub const F32_NAME_LEGACY: &str = "x.paradiso-F32";

/// Payload sample encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Encoding {
    /// 16-bit big-endian linear PCM (RFC 3551).
    L16,
    /// 24-bit big-endian linear PCM (RFC 3190).
    L24,
    /// 20-bit linear PCM (RFC 3190 clause 4); not an AES67 format (AES67-2023
    /// 7.1). Two samples fill five bytes; when a payload holds an odd number
    /// of samples, the low four bits of its last byte are unused, written as
    /// zero and ignored when read.
    L20,
    /// IEEE 754 binary32, big-endian, 1.0 = full scale; Anyway Stream to Anyway Stream
    /// only; SDP name `x.anyway-F32` ([`F32_NAME`]; `x.paradiso-F32` is still read).
    ///
    /// Every normal finite value, and ±0.0, is carried bit for bit, with no
    /// scaling and no clipping, including values above full scale. NaN and
    /// ±infinity become +0.0, and subnormals become 0.0 of the same sign, both
    /// when encoding and when decoding (counted by [`encode_f32_counted`] and
    /// [`decode_f32_counted`]).
    F32,
    /// SMPTE ST 2110-31 AM824 subframes (clause 5.4), 32 bits each: one
    /// AES3 subframe per word, carried transparently. SDP name `AM824`
    /// (clause 6.1).
    ///
    /// The word layout is [`crate::am824::Subframe`]. Its bits mean what
    /// AES3 says, so decoding is not done here: [`decode_f32`] and
    /// [`encode_f32`] write nothing and return 0 for this encoding. The
    /// `anyway-stream` crate's `am824` module reads and writes these payloads.
    Am824,
}

impl Encoding {
    /// The size of one sample of one channel in a payload, in bytes.
    ///
    /// For [`Encoding::L20`] this is 3, rounded up: L20 packs two samples in
    /// five bytes, so size payloads with [`payload_bytes`](Self::payload_bytes)
    /// and count frames with [`whole_frames`](Self::whole_frames). For
    /// [`Encoding::F32`] and [`Encoding::Am824`] it is 4.
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Encoding::L16 => 2,
            Encoding::L24 => 3,
            Encoding::L20 => 3,
            Encoding::F32 | Encoding::Am824 => 4,
        }
    }

    /// The size of one sample of one channel in a payload, in bits: 16, 24,
    /// 20 or 32 (F32 and AM824).
    pub fn bits_per_sample(self) -> u32 {
        match self {
            Encoding::L16 => 16,
            Encoding::L24 => 24,
            Encoding::L20 => 20,
            Encoding::F32 | Encoding::Am824 => 32,
        }
    }

    /// The payload size, in bytes, of `samples` samples (frames × channels):
    /// `ceil(bits_per_sample × samples / 8)`. Saturates at `usize::MAX`.
    pub fn payload_bytes(self, samples: usize) -> usize {
        let bits = self.bits_per_sample() as usize;
        // samples = 8q + r, so bits × samples / 8 = q × bits + r × bits / 8,
        // with no overflow before the result itself overflows.
        (samples / 8)
            .saturating_mul(bits)
            .saturating_add((samples % 8 * bits).div_ceil(8))
    }

    /// The number of frames of `channels` channels in a payload of
    /// `payload_len` bytes, if the payload holds a whole number of them.
    ///
    /// `Some(n)` exactly when `n > 0` and
    /// [`payload_bytes`](Self::payload_bytes)`(n × channels) == payload_len`,
    /// with `n = floor(8 × payload_len / (bits_per_sample × channels))`. For
    /// L20 that one rule also takes a payload whose last byte is half used
    /// (an odd number of samples) and refuses one with a stray byte.
    /// `None` for zero channels.
    pub fn whole_frames(self, payload_len: usize, channels: usize) -> Option<usize> {
        if channels == 0 {
            return None;
        }
        let bits = self.bits_per_sample() as usize;
        // floor(8 × len / bits), without overflow.
        let samples = payload_len / bits * 8 + payload_len % bits * 8 / bits;
        let frames = samples / channels;
        (frames > 0 && self.payload_bytes(frames * channels) == payload_len).then_some(frames)
    }

    /// Whether this is a Anyway Stream extension that other makers' gear does not
    /// know: [`Encoding::F32`] only.
    pub fn is_extension(self) -> bool {
        matches!(self, Encoding::F32)
    }

    /// Whether this is one of AES67's payload formats (AES67-2023 7.1):
    /// [`Encoding::L16`] and [`Encoding::L24`].
    pub fn is_aes67(self) -> bool {
        matches!(self, Encoding::L16 | Encoding::L24)
    }

    /// The RTP payload type a sender uses for this encoding unless told
    /// otherwise: 97 for L16 and L24, 120 for L20, 121 for AM824 and 122
    /// for F32.
    ///
    /// All are dynamic (RFC 3551 6). A receiver that reads the SDP takes the
    /// format from the `rtpmap`, not from the payload type (AES67-2023 8.4);
    /// the distinct values guard against a receiver configured by hand,
    /// which matches on payload type and length alone.
    pub fn default_payload_type(self) -> u8 {
        match self {
            Encoding::L16 | Encoding::L24 => 97,
            Encoding::L20 => 120,
            Encoding::Am824 => 121,
            Encoding::F32 => 122,
        }
    }

    /// The encoding name used in an SDP `rtpmap` attribute.
    pub fn name(self) -> &'static str {
        match self {
            Encoding::L16 => "L16",
            Encoding::L24 => "L24",
            Encoding::L20 => "L20",
            Encoding::F32 => F32_NAME,
            Encoding::Am824 => "AM824",
        }
    }

    /// The encoding an SDP `rtpmap` name stands for (`L16`, `L24`, `L20`,
    /// `AM824`, [`F32_NAME`] or [`F32_NAME_LEGACY`], in any case), or `None`.
    pub fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("L16") {
            Some(Encoding::L16)
        } else if name.eq_ignore_ascii_case("L24") {
            Some(Encoding::L24)
        } else if name.eq_ignore_ascii_case("L20") {
            Some(Encoding::L20)
        } else if name.eq_ignore_ascii_case(F32_NAME) || name.eq_ignore_ascii_case(F32_NAME_LEGACY)
        {
            Some(Encoding::F32)
        } else if name.eq_ignore_ascii_case("AM824") {
            Some(Encoding::Am824)
        } else {
            None
        }
    }
}

/// What [`decode_f32_counted`] did.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Decoded {
    /// Samples written.
    pub samples: usize,
    /// F32 only: NaN and ±infinity read, each written as +0.0.
    pub non_finite: usize,
    /// F32 only: subnormals read, each written as 0.0 of the same sign.
    pub subnormal: usize,
}

/// What [`encode_f32_counted`] did.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Encoded {
    /// Bytes written.
    pub bytes: usize,
    /// F32 only: NaN and ±infinity given, each written as +0.0.
    pub non_finite: usize,
    /// F32 only: subnormals given, each written as 0.0 of the same sign.
    pub subnormal: usize,
}

const F32_SIGN: u32 = 0x8000_0000;
const F32_EXPONENT: u32 = 0x7f80_0000;

/// The F32 wire rules on a binary32 bit pattern: NaN and ±infinity (exponent
/// all ones) become +0.0, and subnormals (exponent zero, fraction non-zero)
/// become 0.0 of the same sign; anything else is kept. Counts what it
/// changes.
#[inline]
fn f32_flush(bits: u32, non_finite: &mut usize, subnormal: &mut usize) -> u32 {
    let exponent = bits & F32_EXPONENT;
    if exponent == F32_EXPONENT {
        *non_finite += 1;
        0
    } else if exponent == 0 && bits & !F32_SIGN != 0 {
        *subnormal += 1;
        bits & F32_SIGN
    } else {
        bits
    }
}

/// Decodes as many whole samples as fit in both `payload` and `out`.
/// Returns the number of samples written.
///
/// For L20 a sample is whole when all 20 of its bits are in `payload`. For
/// F32, NaN, ±infinity and subnormals are written as zero (see
/// [`Encoding::F32`]); [`decode_f32_counted`] also counts them.
///
/// For [`Encoding::Am824`] it writes nothing and returns 0: an AM824 word
/// may carry data rather than audio, which only its AES3 channel status,
/// validity bits and ST 337 preambles tell. The `anyway-stream` crate's `am824`
/// module reads it.
pub fn decode_f32(encoding: Encoding, payload: &[u8], out: &mut [f32]) -> usize {
    decode_f32_counted(encoding, payload, out).samples
}

/// [`decode_f32`], also counting the F32 samples it had to replace.
pub fn decode_f32_counted(encoding: Encoding, payload: &[u8], out: &mut [f32]) -> Decoded {
    let mut decoded = Decoded::default();
    match encoding {
        Encoding::L16 => {
            decoded.samples = (payload.len() / 2).min(out.len());
            for (bytes, sample) in payload.as_chunks::<2>().0.iter().zip(out.iter_mut()) {
                *sample = i16::from_be_bytes(*bytes) as f32 / 32_768.0;
            }
        }
        Encoding::L24 => {
            decoded.samples = (payload.len() / 3).min(out.len());
            for (bytes, sample) in payload.as_chunks::<3>().0.iter().zip(out.iter_mut()) {
                let value = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], 0]) >> 8;
                *sample = value as f32 / 8_388_608.0;
            }
        }
        Encoding::L20 => {
            // RFC 3190 clause 4: 20-bit two's complement, packed MSB first,
            // so sample i starts at bit 20 × i. A payload never exceeds
            // isize::MAX bytes, so len × 2 cannot overflow.
            let count = (payload.len() * 2 / 5).min(out.len());
            for (i, sample) in out[..count].iter_mut().enumerate() {
                let at = i / 2 * 5;
                let raw = if i % 2 == 0 {
                    u32::from(payload[at]) << 12
                        | u32::from(payload[at + 1]) << 4
                        | u32::from(payload[at + 2]) >> 4
                } else {
                    u32::from(payload[at + 2] & 0x0f) << 16
                        | u32::from(payload[at + 3]) << 8
                        | u32::from(payload[at + 4])
                };
                let value = ((raw << 12) as i32) >> 12;
                *sample = value as f32 / 524_288.0;
            }
            decoded.samples = count;
        }
        Encoding::F32 => {
            decoded.samples = (payload.len() / 4).min(out.len());
            for (bytes, sample) in payload.as_chunks::<4>().0.iter().zip(out.iter_mut()) {
                let bits = f32_flush(
                    u32::from_be_bytes(*bytes),
                    &mut decoded.non_finite,
                    &mut decoded.subnormal,
                );
                *sample = f32::from_bits(bits);
            }
        }
        // Not audio until AES3 says so: see `decode_f32`.
        Encoding::Am824 => {}
    }
    decoded
}

/// Encodes as many samples as fit in both `samples` and `out`, clipping the
/// PCM encodings to full scale. Returns the number of bytes written.
///
/// For L20, when an odd number of samples is written, the low four bits of
/// the last byte are written as zero. F32 is not clipped: NaN, ±infinity and
/// subnormals are written as zero (see [`Encoding::F32`]), and every other
/// value as it is; [`encode_f32_counted`] also counts the replaced ones.
///
/// For [`Encoding::Am824`] it writes nothing and returns 0: an AM824 word
/// carries AES3 framing (block start, parity, channel status) that only
/// the `anyway-stream` crate's `am824` module writes.
pub fn encode_f32(encoding: Encoding, samples: &[f32], out: &mut [u8]) -> usize {
    encode_f32_counted(encoding, samples, out).bytes
}

/// [`encode_f32`], also counting the F32 samples it had to replace.
pub fn encode_f32_counted(encoding: Encoding, samples: &[f32], out: &mut [u8]) -> Encoded {
    let mut encoded = Encoded::default();
    match encoding {
        Encoding::L16 => {
            let count = samples.len().min(out.len() / 2);
            for (sample, bytes) in samples.iter().zip(out.as_chunks_mut::<2>().0.iter_mut()) {
                let value = crate::round_f32(sample * 32_768.0).clamp(-32_768.0, 32_767.0) as i16;
                bytes.copy_from_slice(&value.to_be_bytes());
            }
            encoded.bytes = count * 2;
        }
        Encoding::L24 => {
            let count = samples.len().min(out.len() / 3);
            for (sample, bytes) in samples.iter().zip(out.as_chunks_mut::<3>().0.iter_mut()) {
                let value =
                    crate::round_f32(sample * 8_388_608.0).clamp(-8_388_608.0, 8_388_607.0) as i32;
                bytes.copy_from_slice(&value.to_be_bytes()[1..]);
            }
            encoded.bytes = count * 3;
        }
        Encoding::L20 => {
            // RFC 3190 clause 4, as in decode. Even samples are written
            // first, and leave the low four bits of their third byte zero
            // for the odd sample that follows, or for padding.
            let count = samples.len().min(out.len() * 2 / 5);
            for (i, sample) in samples[..count].iter().enumerate() {
                let value =
                    crate::round_f32(sample * 524_288.0).clamp(-524_288.0, 524_287.0) as i32;
                let raw = value as u32 & 0x000f_ffff;
                let at = i / 2 * 5;
                if i % 2 == 0 {
                    out[at] = (raw >> 12) as u8;
                    out[at + 1] = (raw >> 4) as u8;
                    out[at + 2] = (raw << 4) as u8;
                } else {
                    out[at + 2] |= (raw >> 16) as u8;
                    out[at + 3] = (raw >> 8) as u8;
                    out[at + 4] = raw as u8;
                }
            }
            encoded.bytes = Encoding::L20.payload_bytes(count);
        }
        Encoding::F32 => {
            let count = samples.len().min(out.len() / 4);
            for (sample, bytes) in samples.iter().zip(out.as_chunks_mut::<4>().0.iter_mut()) {
                let bits = f32_flush(
                    sample.to_bits(),
                    &mut encoded.non_finite,
                    &mut encoded.subnormal,
                );
                *bytes = bits.to_be_bytes();
            }
            encoded.bytes = count * 4;
        }
        // See `encode_f32`.
        Encoding::Am824 => {}
    }
    encoded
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

    // L20 (RFC 3190 clause 4).

    #[test]
    fn l20_known_values() {
        // 0x12345 then -1 (0xfffff): 0001 0010 0011 0100 0101 | 1111 ... 1111.
        let payload = [0x12, 0x34, 0x5f, 0xff, 0xff];
        let mut out = [0f32; 2];
        assert_eq!(decode_f32(Encoding::L20, &payload, &mut out), 2);
        assert_eq!(out, [74_565.0 / 524_288.0, -1.0 / 524_288.0]);
        let mut back = [0u8; 5];
        assert_eq!(encode_f32(Encoding::L20, &out, &mut back), 5);
        assert_eq!(back, payload);

        // The most negative then the most positive value.
        let payload = [0x80, 0x00, 0x07, 0xff, 0xff];
        assert_eq!(decode_f32(Encoding::L20, &payload, &mut out), 2);
        assert_eq!(out, [-1.0, 524_287.0 / 524_288.0]);
        assert_eq!(encode_f32(Encoding::L20, &out, &mut back), 5);
        assert_eq!(back, payload);
    }

    #[test]
    fn l20_odd_count_writes_a_zero_low_nibble_and_ignores_it_when_read() {
        let samples = [-1.0 / 524_288.0; 3];
        let mut out = [0xaau8; 10];
        assert_eq!(encode_f32(Encoding::L20, &samples, &mut out), 8);
        assert_eq!(out[..8], [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xf0]);
        assert_eq!(out[8..], [0xaa, 0xaa], "nothing written past the payload");

        let mut read = [0f32; 3];
        for last in [0xf0, 0xff, 0xf5] {
            out[7] = last;
            assert_eq!(decode_f32(Encoding::L20, &out[..8], &mut read), 3);
            assert_eq!(read, samples, "last byte {last:#04x}");
        }
    }

    #[test]
    fn l20_every_edge_value_round_trips_and_encoding_clips() {
        let values = [-524_288i32, -524_287, -1, 0, 1, 12_345, 524_286, 524_287];
        // Each value in both positions of a five-byte pair.
        for v in values {
            for w in values {
                let samples = [v as f32 / 524_288.0, w as f32 / 524_288.0];
                let mut bytes = [0u8; 5];
                assert_eq!(encode_f32(Encoding::L20, &samples, &mut bytes), 5);
                let mut back = [0f32; 2];
                assert_eq!(decode_f32(Encoding::L20, &bytes, &mut back), 2);
                assert_eq!(back, samples, "values {v} and {w}");
            }
        }
        let mut out = [0u8; 5];
        encode_f32(Encoding::L20, &[2.0, -2.0], &mut out);
        assert_eq!(out, [0x7f, 0xff, 0xf8, 0x00, 0x00]);
        encode_f32(Encoding::L20, &[1.0, -1.0], &mut out);
        assert_eq!(out, [0x7f, 0xff, 0xf8, 0x00, 0x00]);
    }

    #[test]
    fn l20_partial_samples_are_ignored() {
        let mut out = [0f32; 4];
        assert_eq!(decode_f32(Encoding::L20, &[0; 2], &mut out), 0);
        assert_eq!(decode_f32(Encoding::L20, &[0; 3], &mut out), 1);
        assert_eq!(decode_f32(Encoding::L20, &[0; 4], &mut out), 1);
        assert_eq!(decode_f32(Encoding::L20, &[0; 7], &mut out), 2);
        assert_eq!(decode_f32(Encoding::L20, &[0; 8], &mut out), 3);
        assert_eq!(decode_f32(Encoding::L20, &[0; 20], &mut out[..1]), 1);
        let mut bytes = [0u8; 9];
        assert_eq!(encode_f32(Encoding::L20, &[0.0; 4], &mut bytes[..2]), 0);
        assert_eq!(encode_f32(Encoding::L20, &[0.0; 4], &mut bytes[..4]), 3);
        assert_eq!(encode_f32(Encoding::L20, &[0.0; 4], &mut bytes[..9]), 8);
        assert_eq!(encode_f32(Encoding::L20, &[0.0; 1], &mut bytes), 3);
    }

    #[test]
    fn payload_bytes_rounds_up_and_saturates() {
        assert_eq!(Encoding::L20.payload_bytes(0), 0);
        assert_eq!(Encoding::L20.payload_bytes(1), 3);
        assert_eq!(Encoding::L20.payload_bytes(2), 5);
        assert_eq!(Encoding::L20.payload_bytes(3), 8);
        assert_eq!(Encoding::L20.payload_bytes(576), 1_440);
        for n in 0..100 {
            assert_eq!(Encoding::L16.payload_bytes(n), 2 * n);
            assert_eq!(Encoding::L24.payload_bytes(n), 3 * n);
            assert_eq!(Encoding::F32.payload_bytes(n), 4 * n);
            assert_eq!(Encoding::L20.payload_bytes(n), (20 * n).div_ceil(8));
        }
        for e in [
            Encoding::L16,
            Encoding::L24,
            Encoding::L20,
            Encoding::F32,
            Encoding::Am824,
        ] {
            assert_eq!(e.payload_bytes(usize::MAX), usize::MAX);
        }
        assert_eq!(Encoding::L16.payload_bytes(usize::MAX / 2), usize::MAX - 1);
    }

    #[test]
    fn whole_frames_takes_exactly_the_lengths_of_the_single_rule() {
        for e in [
            Encoding::L16,
            Encoding::L24,
            Encoding::L20,
            Encoding::F32,
            Encoding::Am824,
        ] {
            for channels in [1usize, 2, 3, 5, 8] {
                for len in 0..=1_500usize {
                    let expected = (1..=len).find(|&n| e.payload_bytes(n * channels) == len);
                    assert_eq!(
                        e.whole_frames(len, channels),
                        expected,
                        "{e:?}, {channels} channels, {len} bytes"
                    );
                    if e != Encoding::L20 {
                        // The rule the byte-width callers use today.
                        let width = e.bytes_per_sample() * channels;
                        let old = (len > 0 && len % width == 0).then_some(len / width);
                        assert_eq!(e.whole_frames(len, channels), old);
                    }
                }
            }
            assert_eq!(e.whole_frames(1_440, 0), None);
            // No overflow at the extreme.
            let _ = e.whole_frames(usize::MAX, 1);
            let _ = e.whole_frames(usize::MAX, usize::MAX);
        }
    }

    #[test]
    fn l20_whole_frames_for_one_three_and_five_channels() {
        let e = Encoding::L20;
        // One channel: 3, 5, 8, 10 ... bytes; a stray byte is refused.
        assert_eq!(e.whole_frames(3, 1), Some(1));
        assert_eq!(e.whole_frames(4, 1), None);
        assert_eq!(e.whole_frames(5, 1), Some(2));
        assert_eq!(e.whole_frames(6, 1), None);
        assert_eq!(e.whole_frames(8, 1), Some(3));
        // Three channels: 60 bits a frame, so odd frame counts half-use
        // their last byte.
        assert_eq!(e.whole_frames(8, 3), Some(1));
        assert_eq!(e.whole_frames(9, 3), None);
        assert_eq!(e.whole_frames(15, 3), Some(2));
        assert_eq!(e.whole_frames(16, 3), None);
        assert_eq!(e.whole_frames(23, 3), Some(3));
        assert_eq!(e.whole_frames(7, 3), None);
        // Five channels: 100 bits a frame.
        assert_eq!(e.whole_frames(13, 5), Some(1));
        assert_eq!(e.whole_frames(12, 5), None);
        assert_eq!(e.whole_frames(14, 5), None);
        assert_eq!(e.whole_frames(25, 5), Some(2));
        assert_eq!(e.whole_frames(26, 5), None);
        assert_eq!(e.whole_frames(38, 5), Some(3));
        // 48 kHz, 1 ms, 8 channels: 960 bytes.
        assert_eq!(e.whole_frames(960, 8), Some(48));
        assert_eq!(e.whole_frames(0, 1), None);
        assert_eq!(e.whole_frames(2, 1), None);
    }

    // The helpers.

    #[test]
    fn encoding_helpers() {
        let all = [
            Encoding::L16,
            Encoding::L24,
            Encoding::L20,
            Encoding::F32,
            Encoding::Am824,
        ];
        let bytes: Vec<usize> = all.iter().map(|e| e.bytes_per_sample()).collect();
        assert_eq!(bytes, [2, 3, 3, 4, 4]);
        let bits: Vec<u32> = all.iter().map(|e| e.bits_per_sample()).collect();
        assert_eq!(bits, [16, 24, 20, 32, 32]);
        let pts: Vec<u8> = all.iter().map(|e| e.default_payload_type()).collect();
        assert_eq!(pts, [97, 97, 120, 122, 121]);
        let ext: Vec<bool> = all.iter().map(|e| e.is_extension()).collect();
        assert_eq!(ext, [false, false, false, true, false]);
        let aes67: Vec<bool> = all.iter().map(|e| e.is_aes67()).collect();
        assert_eq!(aes67, [true, true, false, false, false]);
        for pt in pts {
            assert!((96..=127).contains(&pt), "dynamic (RFC 3551 6)");
        }
    }

    #[test]
    fn names_round_trip_in_any_case() {
        assert_eq!(F32_NAME, "x.anyway-F32");
        assert_eq!(F32_NAME_LEGACY, "x.paradiso-F32");
        for e in [
            Encoding::L16,
            Encoding::L24,
            Encoding::L20,
            Encoding::F32,
            Encoding::Am824,
        ] {
            assert_eq!(Encoding::from_name(e.name()), Some(e));
            assert_eq!(Encoding::from_name(&e.name().to_ascii_lowercase()), Some(e));
            assert_eq!(Encoding::from_name(&e.name().to_ascii_uppercase()), Some(e));
        }
        assert_eq!(Encoding::L20.name(), "L20");
        assert_eq!(Encoding::F32.name(), "x.anyway-F32");
        assert_eq!(Encoding::from_name("x.paradiso-F32"), Some(Encoding::F32));
        assert_eq!(Encoding::from_name("l20"), Some(Encoding::L20));
        assert_eq!(Encoding::from_name("X.Paradiso-f32"), Some(Encoding::F32));
        assert_eq!(Encoding::Am824.name(), "AM824");
        assert_eq!(Encoding::from_name("am824"), Some(Encoding::Am824));
        assert_eq!(Encoding::from_name("Am824"), Some(Encoding::Am824));
        for other in [
            "L32",
            "L8",
            "F32",
            "x.other-F32",
            "x-anyway-F32",
            "x.anyway-F3",
            "x.anyway-F32 ",
            "x-paradiso-F32",
            "x.paradiso-F3",
            "x.paradiso-F32 ",
            "AM82",
            "AM8240",
            "AES3",
            "",
        ] {
            assert_eq!(Encoding::from_name(other), None, "{other:?}");
        }
    }

    // F32.

    fn f32_decode(bits: u32) -> (u32, Decoded) {
        let mut out = [f32::from_bits(0x1234_5678)];
        let decoded = decode_f32_counted(Encoding::F32, &bits.to_be_bytes(), &mut out);
        (out[0].to_bits(), decoded)
    }

    fn f32_encode(bits: u32) -> ([u8; 4], Encoded) {
        let mut out = [0xaau8; 4];
        let encoded = encode_f32_counted(Encoding::F32, &[f32::from_bits(bits)], &mut out);
        (out, encoded)
    }

    #[test]
    fn f32_known_values() {
        let mut out = [0u8; 8];
        assert_eq!(encode_f32(Encoding::F32, &[1.0, -2.5], &mut out), 8);
        assert_eq!(out, [0x3f, 0x80, 0x00, 0x00, 0xc0, 0x20, 0x00, 0x00]);
        let mut back = [0f32; 2];
        assert_eq!(decode_f32(Encoding::F32, &out, &mut back), 2);
        assert_eq!(back, [1.0, -2.5]);
    }

    #[test]
    fn f32_normal_values_and_zeros_are_kept_bit_for_bit() {
        for value in [
            f32::MAX,
            f32::MIN,
            f32::MIN_POSITIVE,
            -f32::MIN_POSITIVE,
            0.0,
            -0.0,
            1.5,
            -1.5,
            1e30,
            -1e30,
            1.0 / 8_388_608.0 / 7.0,
        ] {
            let bits = value.to_bits();
            let (out, decoded) = f32_decode(bits);
            assert_eq!(out, bits, "{value:e}");
            assert_eq!(
                (decoded.samples, decoded.non_finite, decoded.subnormal),
                (1, 0, 0)
            );
            let (bytes, encoded) = f32_encode(bits);
            assert_eq!(bytes, bits.to_be_bytes(), "{value:e}");
            assert_eq!(
                (encoded.bytes, encoded.non_finite, encoded.subnormal),
                (4, 0, 0)
            );
        }
    }

    #[test]
    fn f32_nan_and_infinities_become_positive_zero_and_are_counted() {
        for bits in [
            0x7fc0_0000u32, // quiet NaN
            0xffc0_0000,    // quiet NaN, negative
            0x7fa0_0000,    // signalling NaN
            0x7f80_0001,    // signalling NaN, smallest payload
            0xff80_0001,    // signalling NaN, negative
            0x7fff_ffff,    // NaN, largest payload
            0x7f80_0000,    // +infinity
            0xff80_0000,    // -infinity
        ] {
            let (out, decoded) = f32_decode(bits);
            assert_eq!(out, 0, "{bits:#010x}");
            assert_eq!(
                (decoded.samples, decoded.non_finite, decoded.subnormal),
                (1, 1, 0)
            );
            let (bytes, encoded) = f32_encode(bits);
            assert_eq!(bytes, [0; 4], "{bits:#010x}");
            assert_eq!(
                (encoded.bytes, encoded.non_finite, encoded.subnormal),
                (4, 1, 0)
            );
        }
    }

    #[test]
    fn f32_subnormals_become_zero_with_their_sign_and_are_counted() {
        for (bits, zero) in [
            (0x0000_0001u32, 0u32), // smallest positive subnormal
            (0x007f_ffff, 0),       // largest positive subnormal
            (0x8000_0001, 0x8000_0000),
            (0x807f_ffff, 0x8000_0000),
        ] {
            let (out, decoded) = f32_decode(bits);
            assert_eq!(out, zero, "{bits:#010x}");
            assert_eq!(
                (decoded.samples, decoded.non_finite, decoded.subnormal),
                (1, 0, 1)
            );
            let (bytes, encoded) = f32_encode(bits);
            assert_eq!(bytes, zero.to_be_bytes(), "{bits:#010x}");
            assert_eq!(
                (encoded.bytes, encoded.non_finite, encoded.subnormal),
                (4, 0, 1)
            );
        }
    }

    #[test]
    fn f32_counts_add_up_over_a_payload_and_plain_calls_agree() {
        let samples = [
            1.0,
            f32::NAN,
            f32::from_bits(1),
            f32::INFINITY,
            -0.5,
            f32::from_bits(0x8000_0002),
            f32::NEG_INFINITY,
        ];
        let mut bytes = [0u8; 28];
        let encoded = encode_f32_counted(Encoding::F32, &samples, &mut bytes);
        assert_eq!(
            (encoded.bytes, encoded.non_finite, encoded.subnormal),
            (28, 3, 2)
        );
        let mut plain = [0u8; 28];
        assert_eq!(encode_f32(Encoding::F32, &samples, &mut plain), 28);
        assert_eq!(plain, bytes);

        // Decode the unflushed patterns.
        let mut raw = [0u8; 28];
        for (sample, out) in samples.iter().zip(raw.as_chunks_mut::<4>().0) {
            *out = sample.to_bits().to_be_bytes();
        }
        let mut out = [9f32; 7];
        let decoded = decode_f32_counted(Encoding::F32, &raw, &mut out);
        assert_eq!(
            (decoded.samples, decoded.non_finite, decoded.subnormal),
            (7, 3, 2)
        );
        let bits: Vec<u32> = out.iter().map(|s| s.to_bits()).collect();
        assert_eq!(bits, [0x3f80_0000, 0, 0, 0, 0xbf00_0000, 0x8000_0000, 0]);
        let mut plain = [9f32; 7];
        assert_eq!(decode_f32(Encoding::F32, &raw, &mut plain), 7);
        assert_eq!(plain.map(f32::to_bits), out.map(f32::to_bits));

        // Only what is written is counted.
        let decoded = decode_f32_counted(Encoding::F32, &raw, &mut out[..2]);
        assert_eq!(
            (decoded.samples, decoded.non_finite, decoded.subnormal),
            (2, 1, 0)
        );
        let encoded = encode_f32_counted(Encoding::F32, &samples, &mut bytes[..7]);
        assert_eq!(
            (encoded.bytes, encoded.non_finite, encoded.subnormal),
            (4, 0, 0)
        );
    }

    #[test]
    fn f32_partial_samples_are_ignored() {
        let mut out = [0f32; 4];
        assert_eq!(decode_f32(Encoding::F32, &[0; 7], &mut out), 1);
        let mut bytes = [0u8; 7];
        assert_eq!(encode_f32(Encoding::F32, &[0.0; 4], &mut bytes), 4);
    }

    #[test]
    fn pcm_counts_are_zero() {
        let mut out = [0f32; 4];
        let decoded = decode_f32_counted(Encoding::L24, &[0xff; 12], &mut out);
        assert_eq!(
            (decoded.samples, decoded.non_finite, decoded.subnormal),
            (4, 0, 0)
        );
        let mut bytes = [0u8; 10];
        let encoded = encode_f32_counted(Encoding::L20, &[f32::NAN; 4], &mut bytes);
        assert_eq!(
            (encoded.bytes, encoded.non_finite, encoded.subnormal),
            (10, 0, 0)
        );
    }

    /// AM824 is not decoded or encoded here (its bits mean what AES3 says):
    /// both directions write nothing, count nothing and return 0.
    #[test]
    fn am824_is_neither_decoded_nor_encoded_here() {
        let payload = [0x01, 0x23, 0x45, 0x67, 0x10, 0x7f, 0xff, 0xff];
        let mut out = [9f32; 2];
        assert_eq!(decode_f32(Encoding::Am824, &payload, &mut out), 0);
        assert_eq!(
            decode_f32_counted(Encoding::Am824, &payload, &mut out),
            Decoded::default()
        );
        assert_eq!(out, [9.0; 2], "nothing written");
        let mut bytes = [0xaau8; 8];
        assert_eq!(encode_f32(Encoding::Am824, &[0.5, f32::NAN], &mut bytes), 0);
        assert_eq!(
            encode_f32_counted(Encoding::Am824, &[0.5, f32::NAN], &mut bytes),
            Encoded::default()
        );
        assert_eq!(bytes, [0xaa; 8], "nothing written");
        // Sized as 32-bit words all the same.
        assert_eq!(Encoding::Am824.payload_bytes(12), 48);
        assert_eq!(Encoding::Am824.whole_frames(48 * 6 * 4, 6), Some(48));
        assert_eq!(Encoding::Am824.whole_frames(48 * 6 * 4 + 2, 6), None);
    }

    /// Every one of the 2^32 binary32 patterns, decoded and encoded: each is
    /// either itself (a normal value or ±0.0) or a zero of the right kind,
    /// counted. Slow in a debug build: run it with
    /// `cargo test -p anyway-stream-proto --release --lib -- --ignored f32_every_pattern`.
    #[test]
    #[ignore = "2^32 patterns: run in release"]
    fn f32_every_pattern() {
        use core::num::FpCategory;
        const CHUNK: u32 = 1 << 16;
        let mut payload = vec![0u8; CHUNK as usize * 4];
        let mut decoded_out = vec![0f32; CHUNK as usize];
        let mut samples = vec![0f32; CHUNK as usize];
        let mut encoded_out = vec![0u8; CHUNK as usize * 4];
        let (mut kept, mut non_finite, mut subnormal) = (0u64, 0u64, 0u64);
        for high in 0..=u16::MAX {
            let base = u32::from(high) << 16;
            for (i, (bytes, sample)) in payload
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(samples.iter_mut())
                .enumerate()
            {
                let bits = base | i as u32;
                *bytes = bits.to_be_bytes();
                *sample = f32::from_bits(bits);
            }
            let decoded = decode_f32_counted(Encoding::F32, &payload, &mut decoded_out);
            let encoded = encode_f32_counted(Encoding::F32, &samples, &mut encoded_out);
            assert_eq!(decoded.samples, CHUNK as usize);
            assert_eq!(encoded.bytes, CHUNK as usize * 4);
            let (mut chunk_non_finite, mut chunk_subnormal) = (0usize, 0usize);
            for (i, (out, wire)) in decoded_out
                .iter()
                .zip(encoded_out.as_chunks::<4>().0)
                .enumerate()
            {
                let bits = base | i as u32;
                let exponent = bits & 0x7f80_0000;
                let fraction = bits & 0x007f_ffff;
                let expected = if exponent == 0x7f80_0000 {
                    chunk_non_finite += 1;
                    0
                } else if exponent == 0 && fraction != 0 {
                    chunk_subnormal += 1;
                    bits & 0x8000_0000
                } else {
                    kept += 1;
                    bits
                };
                // An independent oracle: the standard library's own
                // classification, and its zero of the same sign.
                let value = f32::from_bits(bits);
                let classified = match value.classify() {
                    FpCategory::Nan | FpCategory::Infinite => 0,
                    FpCategory::Subnormal => (0.0f32).copysign(value).to_bits(),
                    FpCategory::Zero | FpCategory::Normal => bits,
                };
                assert_eq!(expected, classified, "oracle {bits:#010x}");
                assert_eq!(out.to_bits(), expected, "decode {bits:#010x}");
                assert_eq!(u32::from_be_bytes(*wire), expected, "encode {bits:#010x}");
            }
            assert_eq!(decoded.non_finite, chunk_non_finite, "high {high:#06x}");
            assert_eq!(decoded.subnormal, chunk_subnormal, "high {high:#06x}");
            assert_eq!(encoded.non_finite, chunk_non_finite, "high {high:#06x}");
            assert_eq!(encoded.subnormal, chunk_subnormal, "high {high:#06x}");
            non_finite += chunk_non_finite as u64;
            subnormal += chunk_subnormal as u64;
        }
        // 2 × 2^23 patterns have the exponent all ones; 2 × (2^23 - 1) are
        // subnormal.
        assert_eq!(non_finite, 2 << 23);
        assert_eq!(subnormal, 2 * ((1 << 23) - 1));
        assert_eq!(kept + non_finite + subnormal, 1 << 32);
    }
}
