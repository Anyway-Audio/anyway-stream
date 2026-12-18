// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A WAV file's audio as `f32` frames, for `check-wav`: 24-bit PCM or
//! 32-bit float, plain or WAVE_FORMAT_EXTENSIBLE, as `anyway receive --wav`
//! writes them. A 24-bit sample k comes back as k / 2^23 exactly, the
//! pattern's own scale (`pattern.rs`).

/// The audio of a WAV file: interleaved samples, `channels` wide.
#[derive(Debug, PartialEq)]
pub struct Wav {
    pub channels: usize,
    pub rate: u32,
    pub samples: Vec<f32>,
}

const TAG_PCM: u16 = 1;
const TAG_FLOAT: u16 = 3;
const TAG_EXTENSIBLE: u16 = 0xFFFE;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Reads the file's bytes. A data chunk cut short (a recording stopped
/// before its header was finished) is read as far as whole frames go.
pub fn read(bytes: &[u8]) -> Result<Wav, String> {
    if bytes.get(0..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return Err("not a RIFF WAVE file".into());
    }
    let mut at = 12;
    let mut format = None;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32_at(bytes, at + 4).ok_or("cut chunk header")? as usize;
        let body = at + 8;
        match id {
            b"fmt " => {
                let mut tag = u16_at(bytes, body).ok_or("short fmt chunk")?;
                let channels = u16_at(bytes, body + 2).ok_or("short fmt chunk")?;
                let rate = u32_at(bytes, body + 4).ok_or("short fmt chunk")?;
                let bits = u16_at(bytes, body + 14).ok_or("short fmt chunk")?;
                if tag == TAG_EXTENSIBLE {
                    // The subformat GUID's first two bytes are the tag.
                    tag = u16_at(bytes, body + 24).ok_or("short extensible fmt chunk")?;
                }
                format = Some((tag, channels as usize, rate, bits));
            }
            b"data" => {
                let (tag, channels, rate, bits) = format.ok_or("data before fmt")?;
                if channels == 0 {
                    return Err("no channels".into());
                }
                let end = body.saturating_add(size).min(bytes.len());
                let data = &bytes[body..end];
                let samples = match (tag, bits) {
                    (TAG_PCM, 24) => data
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .map(|s| {
                            let k = i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8;
                            k as f32 / 8_388_608.0
                        })
                        .collect::<Vec<f32>>(),
                    (TAG_FLOAT, 32) => data
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|s| f32::from_le_bytes(*s))
                        .collect(),
                    (tag, bits) => {
                        return Err(format!(
                            "format tag {tag} at {bits} bits: only 24-bit PCM and 32-bit float"
                        ))
                    }
                };
                let whole = samples.len() / channels * channels;
                let mut samples = samples;
                samples.truncate(whole);
                return Ok(Wav {
                    channels,
                    rate,
                    samples,
                });
            }
            _ => {}
        }
        // Chunks are padded to an even length.
        at = body.saturating_add(size).saturating_add(size & 1);
    }
    Err("no data chunk".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WAV file of `data`, its fmt chunk plain or extensible.
    fn file(tag: u16, bits: u16, channels: u16, extensible: bool, data: &[u8]) -> Vec<u8> {
        let mut fmt = Vec::new();
        let block = channels * bits / 8;
        fmt.extend_from_slice(&(if extensible { TAG_EXTENSIBLE } else { tag }).to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&48_000u32.to_le_bytes());
        fmt.extend_from_slice(&(48_000 * u32::from(block)).to_le_bytes());
        fmt.extend_from_slice(&block.to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        if extensible {
            fmt.extend_from_slice(&22u16.to_le_bytes());
            fmt.extend_from_slice(&bits.to_le_bytes());
            fmt.extend_from_slice(&3u32.to_le_bytes());
            fmt.extend_from_slice(&tag.to_le_bytes());
            fmt.extend_from_slice(&[
                0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
            ]);
        }
        let mut out = b"RIFF\0\0\0\0WAVE".to_vec();
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt);
        // A chunk of odd length before the data, padded.
        out.extend_from_slice(b"LIST\x03\0\0\0abc\0");
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn a_24_bit_sample_is_k_over_2_to_the_23_exactly() {
        let ks: [i32; 4] = [1, -1, 4_194_303, -4_194_304];
        let data: Vec<u8> = ks
            .iter()
            .flat_map(|k| k.to_le_bytes()[..3].to_vec())
            .collect();
        for extensible in [false, true] {
            let wav = read(&file(TAG_PCM, 24, 2, extensible, &data)).unwrap();
            assert_eq!((wav.channels, wav.rate), (2, 48_000));
            let back: Vec<i32> = wav
                .samples
                .iter()
                .map(|s| (s * 8_388_608.0) as i32)
                .collect();
            assert_eq!(back, ks);
        }
    }

    #[test]
    fn floats_are_read_as_they_are_and_a_cut_frame_is_dropped() {
        let values = [0.5f32, -0.25, 0.125];
        let data: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let wav = read(&file(TAG_FLOAT, 32, 2, true, &data)).unwrap();
        assert_eq!(wav.samples, vec![0.5, -0.25]);
    }

    #[test]
    fn what_is_not_a_wav_file_or_not_these_formats_is_refused() {
        assert!(read(b"nothing").is_err());
        assert!(read(&file(TAG_PCM, 16, 2, false, &[0; 8])).is_err());
    }
}
