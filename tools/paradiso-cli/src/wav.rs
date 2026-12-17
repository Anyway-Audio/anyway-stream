// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A minimal WAV writer: 24-bit PCM, clamped, or 32-bit IEEE float, as
//! given.
//!
//! The layout follows Microsoft's `WAVEFORMATEX` and
//! `WAVEFORMATEXTENSIBLE` documentation (mmreg.h), RFC 2361 and
//! Microsoft's 1994 WAVE update, checked in the batch 1 review:
//!
//! - 1 or 2 channels: PCM is format tag 1 with a 16-byte `fmt ` chunk;
//!   float is tag 3, `WAVE_FORMAT_IEEE_FLOAT` (RFC 2361 appendix A.4),
//!   with an 18-byte `fmt ` chunk whose `cbSize` is 0.
//! - More than 2 channels: `WAVE_FORMAT_EXTENSIBLE` (0xFFFE), as the
//!   `WAVEFORMATEXTENSIBLE` page requires for them, with `cbSize` 22, the
//!   valid bits equal to the container's, a channel mask of 0
//!   (`KSAUDIO_SPEAKER_DIRECTOUT`: no speaker positions, right for AES67
//!   channels) and the sub-format GUID made by RFC 2361 section 4's
//!   template from tag 1 or 3.
//! - Float, a non-PCM format, carries a `fact` chunk: the frame count.
//! - A `data` chunk of odd length is followed by a pad byte (RIFF chunks
//!   are word aligned), not counted in the chunk's length.
//!
//! A RIFF file's lengths are 32-bit, so a recording stops at the last
//! whole frame that fits 4 GiB ([`WavWriter::write`] says when). The
//! lengths are written again by [`WavWriter::sync`], so a recording cut
//! short by a kill is read up to the last sync; and when the writer is
//! dropped without [`WavWriter::finish`] (an error return), as by it.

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

/// `WAVE_FORMAT_PCM`.
const TAG_PCM: u16 = 1;
/// `WAVE_FORMAT_IEEE_FLOAT` (RFC 2361, A.4).
const TAG_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE`, for more than 2 channels.
const TAG_EXTENSIBLE: u16 = 0xFFFE;

/// The sub-format GUID for `tag` in the template of RFC 2361 section 4,
/// {XXXXXXXX-0000-0010-8000-00AA00389B71}, as stored (the first three
/// fields little-endian).
fn subformat(tag: u16) -> [u8; 16] {
    let [lo, hi] = tag.to_le_bytes();
    [
        lo, hi, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
    ]
}

/// The most a RIFF file's length field holds.
const MAX_RIFF: u64 = u32::MAX as u64;

pub struct WavWriter {
    file: BufWriter<File>,
    format: WavFormat,
    channels: u16,
    block_align: u64,
    /// Bytes of samples written.
    data_bytes: u64,
    /// The most `data_bytes` may reach: whole frames, with room for the
    /// pad byte, within the RIFF length.
    data_cap: u64,
    /// Set once the cap is reached: nothing more is written.
    full: bool,
    finished: bool,
    /// Where the lengths filled in later go: the frame count of the
    /// `fact` chunk (float only) and the `data` chunk's length. The
    /// samples start 4 bytes after `data_at`.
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
        Self::create_capped(path, channels, sample_rate, format, MAX_RIFF)
    }

    /// As [`create`](Self::create), the RIFF length held to `max_riff`
    /// (smaller in tests, so the cap is tried without a 4 GiB file).
    fn create_capped(
        path: &Path,
        channels: u16,
        sample_rate: u32,
        format: WavFormat,
        max_riff: u64,
    ) -> io::Result<Self> {
        let bytes = match format {
            WavFormat::Pcm24 => 3u16,
            WavFormat::F32 => 4,
        };
        // The header holds the frame size in 16 bits and the byte rate in
        // 32: a description of more channels (or a faster rate) than that
        // cannot be recorded.
        let refuse = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "a WAV file cannot hold {channels} channels of {}-bit samples at {sample_rate} Hz",
                    bytes * 8
                ),
            )
        };
        let block_align = channels
            .checked_mul(bytes)
            .filter(|align| *align > 0)
            .ok_or_else(refuse)?;
        let byte_rate = sample_rate
            .checked_mul(u32::from(block_align))
            .ok_or_else(refuse)?;
        let extensible = channels > 2;
        let base_tag = match format {
            WavFormat::Pcm24 => TAG_PCM,
            WavFormat::F32 => TAG_FLOAT,
        };
        let (fmt_len, tag) = match (extensible, format) {
            (true, _) => (40u32, TAG_EXTENSIBLE),
            (false, WavFormat::Pcm24) => (16, TAG_PCM),
            (false, WavFormat::F32) => (18, TAG_FLOAT),
        };
        let mut file = BufWriter::new(File::create(path)?);
        file.write_all(b"RIFF\0\0\0\0WAVEfmt ")?;
        file.write_all(&fmt_len.to_le_bytes())?;
        file.write_all(&tag.to_le_bytes())?;
        file.write_all(&channels.to_le_bytes())?;
        file.write_all(&sample_rate.to_le_bytes())?;
        file.write_all(&byte_rate.to_le_bytes())?;
        file.write_all(&block_align.to_le_bytes())?;
        file.write_all(&(bytes * 8).to_le_bytes())?;
        if extensible {
            file.write_all(&22u16.to_le_bytes())?; // cbSize
            file.write_all(&(bytes * 8).to_le_bytes())?; // valid bits
            file.write_all(&0u32.to_le_bytes())?; // KSAUDIO_SPEAKER_DIRECTOUT
            file.write_all(&subformat(base_tag))?;
        } else if format == WavFormat::F32 {
            file.write_all(&0u16.to_le_bytes())?; // cbSize
        }
        let mut at = 12 + 8 + u64::from(fmt_len);
        let mut fact_at = None;
        if format == WavFormat::F32 {
            file.write_all(b"fact")?;
            file.write_all(&4u32.to_le_bytes())?;
            file.write_all(&0u32.to_le_bytes())?;
            fact_at = Some(at + 8);
            at += 12;
        }
        file.write_all(b"data\0\0\0\0")?;
        let block_align = u64::from(block_align);
        // RIFF length = everything after its own 8 bytes: the header up to
        // the samples, the samples, and a pad byte.
        let header = at + 8 - 8;
        let room = max_riff.saturating_sub(header + 1);
        Ok(WavWriter {
            file,
            format,
            channels,
            block_align,
            data_bytes: 0,
            data_cap: room / block_align * block_align,
            full: false,
            finished: false,
            fact_at,
            data_at: at + 4,
        })
    }

    /// Writes interleaved `samples` (whole frames). Returns true the one
    /// time the recording reaches the most a WAV file holds: the frames
    /// that fit were written, and nothing is written after.
    pub fn write(&mut self, samples: &[f32]) -> io::Result<bool> {
        if self.full {
            return Ok(false);
        }
        let channels = usize::from(self.channels);
        let room = ((self.data_cap - self.data_bytes) / self.block_align) as usize;
        let frames = samples.len() / channels;
        let taken = &samples[..frames.min(room) * channels];
        match self.format {
            WavFormat::Pcm24 => {
                for sample in taken {
                    let value = (sample * 8_388_608.0)
                        .round()
                        .clamp(-8_388_608.0, 8_388_607.0) as i32;
                    self.file.write_all(&value.to_le_bytes()[..3])?;
                }
            }
            WavFormat::F32 => {
                for sample in taken {
                    self.file.write_all(&sample.to_bits().to_le_bytes())?;
                }
            }
        }
        self.data_bytes += (taken.len() / channels) as u64 * self.block_align;
        if frames > room {
            self.full = true;
            return Ok(true);
        }
        Ok(false)
    }

    /// The seconds of audio written, at `sample_rate`.
    pub fn seconds(&self, sample_rate: u32) -> f64 {
        (self.data_bytes / self.block_align) as f64 / f64::from(sample_rate.max(1))
    }

    /// Writes the lengths for what has been written so far, so the file
    /// reads whole up to here if the program is killed.
    pub fn sync(&mut self) -> io::Result<()> {
        self.write_lengths(false)?;
        self.file.seek(SeekFrom::End(0))?;
        self.file.flush()
    }

    /// Pads the `data` chunk, fills in the lengths and closes the file.
    pub fn finish(mut self) -> io::Result<()> {
        self.close()
    }

    fn close(&mut self) -> io::Result<()> {
        self.finished = true;
        self.file.seek(SeekFrom::End(0))?;
        let pad = self.data_bytes % 2 == 1;
        if pad {
            self.file.write_all(&[0])?;
        }
        self.write_lengths(pad)?;
        self.file.flush()
    }

    fn write_lengths(&mut self, pad: bool) -> io::Result<()> {
        // Within u32 by the cap.
        let riff = self.data_at + 4 - 8 + self.data_bytes + u64::from(pad);
        self.file.seek(SeekFrom::Start(4))?;
        self.file.write_all(&(riff as u32).to_le_bytes())?;
        if let Some(at) = self.fact_at {
            let frames = self.data_bytes / self.block_align;
            self.file.seek(SeekFrom::Start(at))?;
            self.file.write_all(&(frames as u32).to_le_bytes())?;
        }
        self.file.seek(SeekFrom::Start(self.data_at))?;
        self.file.write_all(&(self.data_bytes as u32).to_le_bytes())
    }
}

impl Drop for WavWriter {
    /// A recording left by an error return is closed as `finish` would.
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.close();
        }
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

    fn path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("paradiso-wav-{}-{name}", std::process::id()))
    }

    fn written(channels: u16, format: WavFormat, samples: &[f32]) -> Vec<u8> {
        let path = path(&format!("{channels}-{format:?}"));
        let mut writer = WavWriter::create(&path, channels, 48_000, format).unwrap();
        assert!(!writer.write(samples).unwrap());
        writer.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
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
        assert_eq!(
            &b[44..60],
            &[3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]
        );
        assert_eq!(&b[60..64], b"fact");
        assert_eq!(u32_at(&b, 68), 1);
        assert_eq!((&b[72..76], u32_at(&b, 76)), (&b"data"[..], 12));
        assert_eq!(u32_at(&b, 84), (-2.0f32).to_bits());
    }

    #[test]
    fn a_pcm24_recording_is_clamped_and_padded_to_even_length() {
        let b = written(1, WavFormat::Pcm24, &[0.5, 2.0, -2.0]);
        // 9 bytes of samples and a pad byte the data length leaves out.
        assert_eq!(b.len(), 44 + 9 + 1);
        assert_eq!((u32_at(&b, 4), u32_at(&b, 16), u16_at(&b, 20)), (46, 16, 1));
        assert_eq!(
            (u16_at(&b, 34), &b[36..40], u32_at(&b, 40)),
            (24, &b"data"[..], 9)
        );
        assert_eq!(&b[44..], &[0, 0, 0x40, 0xFF, 0xFF, 0x7F, 0, 0, 0x80, 0]);
        // An even length has no pad.
        let b = written(2, WavFormat::Pcm24, &[0.5, -0.5]);
        assert_eq!((b.len(), u32_at(&b, 4), u32_at(&b, 40)), (50, 42, 6));
    }

    #[test]
    fn a_pcm24_recording_of_more_than_two_channels_is_extensible() {
        let b = written(3, WavFormat::Pcm24, &[0.0; 3]);
        assert_eq!((u32_at(&b, 16), u16_at(&b, 20)), (40, 0xFFFE));
        assert_eq!((u16_at(&b, 32), u16_at(&b, 34)), (9, 24));
        assert_eq!(
            (u16_at(&b, 36), u16_at(&b, 38), u32_at(&b, 40)),
            (22, 24, 0)
        );
        assert_eq!(
            &b[44..60],
            &[1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]
        );
        // PCM: no fact chunk. 9 bytes, padded.
        assert_eq!((&b[60..64], u32_at(&b, 64)), (&b"data"[..], 9));
        assert_eq!((b.len(), u32_at(&b, 4) as usize), (68 + 10, 68 + 10 - 8));
    }

    /// I-3: at the RIFF limit (here made small) the recording stops at the
    /// last whole frame that fits, says so once, and the header is true.
    #[test]
    fn a_recording_stops_at_the_last_whole_frame_that_fits() {
        for (format, channels, header) in [
            (WavFormat::F32, 2u16, 58u64),
            (WavFormat::F32, 3, 80),
            (WavFormat::Pcm24, 3, 68),
            (WavFormat::Pcm24, 1, 44),
        ] {
            let path = path(&format!("cap-{channels}-{format:?}"));
            let align = u64::from(channels) * if format == WavFormat::F32 { 4 } else { 3 };
            // Room for 10 frames and a part of one more.
            let max_riff = header - 8 + 10 * align + align / 2 + 1;
            let mut writer =
                WavWriter::create_capped(&path, channels, 48_000, format, max_riff).unwrap();
            let frame = vec![0.25f32; usize::from(channels)];
            let mut said = 0;
            for _ in 0..25 {
                said += usize::from(writer.write(&frame).unwrap());
            }
            assert_eq!(said, 1, "said once");
            assert!((writer.seconds(48_000) - 10.0 / 48_000.0).abs() < 1e-12);
            writer.finish().unwrap();
            let b = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            let data = 10 * align;
            let pad = data % 2;
            assert_eq!(b.len() as u64, header + data + pad, "{format:?} {channels}");
            assert_eq!(u64::from(u32_at(&b, 4)), b.len() as u64 - 8);
            assert!(u64::from(u32_at(&b, 4)) <= max_riff);
            assert_eq!(u64::from(u32_at(&b, header as usize - 4)), data);
            if format == WavFormat::F32 {
                assert_eq!(u32_at(&b, header as usize - 12), 10, "fact frames");
            }
        }
    }

    #[test]
    fn a_recording_dropped_without_finish_and_one_synced_read_whole() {
        let path = path("dropped");
        let mut writer = WavWriter::create(&path, 2, 48_000, WavFormat::F32).unwrap();
        writer.write(&[0.5; 8]).unwrap();
        writer.sync().unwrap();
        let synced = std::fs::read(&path).unwrap();
        assert_eq!((u32_at(&synced, 4), u32_at(&synced, 54)), (50 + 32, 32));
        assert_eq!(synced.len(), 58 + 32);
        writer.write(&[0.5; 4]).unwrap();
        drop(writer);
        let b = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            (u32_at(&b, 4), u32_at(&b, 46), u32_at(&b, 54)),
            (50 + 48, 6, 48)
        );
        assert_eq!(b.len(), 58 + 48);
    }

    #[test]
    fn channel_counts_the_header_cannot_hold_are_refused() {
        let path = path("refused");
        for (channels, format) in [
            (16_384u16, WavFormat::F32),
            (21_846, WavFormat::Pcm24),
            (0, WavFormat::F32),
        ] {
            let refused = WavWriter::create(&path, channels, 48, format)
                .err()
                .unwrap();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{channels}");
        }
        assert!(WavWriter::create(&path, 16_383, 48, WavFormat::F32).is_ok());
        std::fs::remove_file(&path).unwrap();
    }
}
