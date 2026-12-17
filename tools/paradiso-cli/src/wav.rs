// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A minimal WAV writer: 24-bit PCM, clamped, or 32-bit IEEE float, as
//! given.
//!
//! The float form's format tag 3 (`WAVE_FORMAT_IEEE_FLOAT`) is RFC 2361,
//! appendix A.4, and its sub-format GUID for more than 2 channels follows
//! the template of RFC 2361 section 4. The rest of the float layout is
//! from memory of Microsoft's RIFF/WAVE documentation and is unverified
//! here: the 18-byte `fmt ` chunk with `cbSize` 0, the `fact` chunk
//! holding the frame count, and `WAVE_FORMAT_EXTENSIBLE` (0xFFFE) with
//! its 22 extra bytes.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

/// What a recording holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavFormat {
    /// 24-bit PCM, clipped at full scale and rounded, as L24 is.
    Pcm24,
    /// 32-bit IEEE float, every sample as given (not clipped).
    F32,
}

/// `WAVE_FORMAT_IEEE_FLOAT` (RFC 2361, A.4).
const TAG_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE`, for float with more than 2 channels.
const TAG_EXTENSIBLE: u16 = 0xFFFE;
/// The float sub-format: tag 3 in the GUID template of RFC 2361 section
/// 4, {00000003-0000-0010-8000-00AA00389B71}, as stored (the first three
/// fields little-endian).
const FLOAT_SUBFORMAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

pub struct WavWriter {
    file: BufWriter<File>,
    format: WavFormat,
    channels: u16,
    data_bytes: u32,
    /// Where the lengths filled in at the end go: the frame count of the
    /// `fact` chunk (float only) and the `data` chunk's length.
    fact_at: Option<u64>,
    data_at: u64,
}

impl WavWriter {
    pub fn create(
        path: &Path,
        channels: u16,
        sample_rate: u32,
        format: WavFormat,
    ) -> io::Result<Self> {
        let mut file = BufWriter::new(File::create(path)?);
        let bytes = match format {
            WavFormat::Pcm24 => 3u16,
            WavFormat::F32 => 4,
        };
        let block_align = channels * bytes;
        file.write_all(b"RIFF\0\0\0\0WAVEfmt ")?;
        let extensible = format == WavFormat::F32 && channels > 2;
        let (fmt_len, tag) = match format {
            WavFormat::Pcm24 => (16u32, 1u16),
            WavFormat::F32 if extensible => (40, TAG_EXTENSIBLE),
            WavFormat::F32 => (18, TAG_FLOAT),
        };
        file.write_all(&fmt_len.to_le_bytes())?;
        file.write_all(&tag.to_le_bytes())?;
        file.write_all(&channels.to_le_bytes())?;
        file.write_all(&sample_rate.to_le_bytes())?;
        file.write_all(&(sample_rate * block_align as u32).to_le_bytes())?;
        file.write_all(&block_align.to_le_bytes())?;
        file.write_all(&(bytes * 8).to_le_bytes())?;
        let mut at = 12 + 8 + u64::from(fmt_len);
        let mut fact_at = None;
        if format == WavFormat::F32 {
            if extensible {
                file.write_all(&22u16.to_le_bytes())?; // cbSize
                file.write_all(&32u16.to_le_bytes())?; // valid bits
                file.write_all(&0u32.to_le_bytes())?; // no speaker positions
                file.write_all(&FLOAT_SUBFORMAT)?;
            } else {
                file.write_all(&0u16.to_le_bytes())?; // cbSize
            }
            file.write_all(b"fact")?;
            file.write_all(&4u32.to_le_bytes())?;
            file.write_all(&0u32.to_le_bytes())?;
            fact_at = Some(at + 8);
            at += 12;
        }
        file.write_all(b"data\0\0\0\0")?;
        Ok(WavWriter {
            file,
            format,
            channels,
            data_bytes: 0,
            fact_at,
            data_at: at + 4,
        })
    }

    pub fn write(&mut self, samples: &[f32]) -> io::Result<()> {
        match self.format {
            WavFormat::Pcm24 => {
                for sample in samples {
                    let value = (sample * 8_388_608.0)
                        .round()
                        .clamp(-8_388_608.0, 8_388_607.0) as i32;
                    self.file.write_all(&value.to_le_bytes()[..3])?;
                }
            }
            WavFormat::F32 => {
                for sample in samples {
                    self.file.write_all(&sample.to_bits().to_le_bytes())?;
                }
            }
        }
        let bytes = match self.format {
            WavFormat::Pcm24 => 3,
            WavFormat::F32 => 4,
        };
        self.data_bytes = self
            .data_bytes
            .saturating_add((samples.len() as u32).saturating_mul(bytes));
        Ok(())
    }

    /// Fills in the lengths the header needs and closes the file.
    pub fn finish(mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(4))?;
        let riff = (self.data_at as u32 + 4 - 8).saturating_add(self.data_bytes);
        self.file.write_all(&riff.to_le_bytes())?;
        if let Some(at) = self.fact_at {
            let frames = self.data_bytes / (4 * u32::from(self.channels.max(1)));
            self.file.seek(SeekFrom::Start(at))?;
            self.file.write_all(&frames.to_le_bytes())?;
        }
        self.file.seek(SeekFrom::Start(self.data_at))?;
        self.file.write_all(&self.data_bytes.to_le_bytes())?;
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(b: &[u8], at: usize) -> u16 {
        u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
    }
    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn written(channels: u16, format: WavFormat, samples: &[f32]) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!(
            "paradiso-wav-{}-{channels}-{format:?}",
            std::process::id()
        ));
        let mut writer = WavWriter::create(&dir, channels, 48_000, format).unwrap();
        writer.write(samples).unwrap();
        writer.finish().unwrap();
        let bytes = std::fs::read(&dir).unwrap();
        std::fs::remove_file(&dir).unwrap();
        bytes
    }

    /// T-WAV: a float recording holds the bits it was given, above full
    /// scale, -0.0 and the largest finite value included.
    #[test]
    fn a_float_recording_holds_the_samples_bit_for_bit() {
        let samples = [0.5f32, -0.0, 3.0e38, -f32::MAX, 1.5, f32::MIN_POSITIVE];
        let b = written(2, WavFormat::F32, &samples);
        assert_eq!(&b[0..4], b"RIFF");
        assert_eq!(u32_at(&b, 4) as usize, b.len() - 8);
        assert_eq!(&b[8..16], b"WAVEfmt ");
        assert_eq!(u32_at(&b, 16), 18);
        assert_eq!(u16_at(&b, 20), 3, "WAVE_FORMAT_IEEE_FLOAT");
        assert_eq!(u16_at(&b, 22), 2);
        assert_eq!(u32_at(&b, 24), 48_000);
        assert_eq!(u32_at(&b, 28), 48_000 * 8);
        assert_eq!((u16_at(&b, 32), u16_at(&b, 34)), (8, 32));
        assert_eq!(u16_at(&b, 36), 0, "cbSize");
        assert_eq!(&b[38..42], b"fact");
        assert_eq!((u32_at(&b, 42), u32_at(&b, 46)), (4, 3), "3 frames");
        assert_eq!(&b[50..54], b"data");
        assert_eq!(u32_at(&b, 54), 24);
        let back: Vec<u32> = b[58..].chunks(4).map(|c| u32_at(c, 0)).collect();
        let given: Vec<u32> = samples.iter().map(|s| s.to_bits()).collect();
        assert_eq!(back, given);
    }

    #[test]
    fn a_float_recording_of_more_than_two_channels_is_extensible() {
        let samples = [0.25f32, -2.0, 0.0];
        let b = written(3, WavFormat::F32, &samples);
        assert_eq!(u32_at(&b, 4) as usize, b.len() - 8);
        assert_eq!(u32_at(&b, 16), 40);
        assert_eq!(u16_at(&b, 20), 0xFFFE);
        assert_eq!(
            (u16_at(&b, 22), u16_at(&b, 32), u16_at(&b, 34)),
            (3, 12, 32)
        );
        assert_eq!((u16_at(&b, 36), u16_at(&b, 38)), (22, 32));
        assert_eq!(u32_at(&b, 40), 0);
        assert_eq!(&b[44..60], &FLOAT_SUBFORMAT);
        assert_eq!(&b[60..64], b"fact");
        assert_eq!(u32_at(&b, 68), 1);
        assert_eq!((&b[72..76], u32_at(&b, 76)), (&b"data"[..], 12));
        assert_eq!(u32_at(&b, 84), (-2.0f32).to_bits());
    }

    #[test]
    fn a_pcm24_recording_is_unchanged_and_clamped() {
        let b = written(1, WavFormat::Pcm24, &[0.5, 2.0, -2.0]);
        assert_eq!(b.len(), 44 + 9);
        assert_eq!((u32_at(&b, 4), u32_at(&b, 16), u16_at(&b, 20)), (45, 16, 1));
        assert_eq!(
            (u16_at(&b, 34), &b[36..40], u32_at(&b, 40)),
            (24, &b"data"[..], 9)
        );
        assert_eq!(&b[44..], &[0, 0, 0x40, 0xFF, 0xFF, 0x7F, 0, 0, 0x80]);
    }
}
