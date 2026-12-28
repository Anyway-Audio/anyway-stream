// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The header and the markers of a track: 24-bit PCM, as a WAV file up to
//! 4 GiB and as RF64 (EBU Tech 3306) above.
//!
//! The header has the same length in both: a WAV file carries a `JUNK`
//! chunk where RF64 has its `ds64`, so the file changes over by one write
//! of its first bytes, and is a whole file before and after. The markers
//! (`cue ` and `LIST adtl`) follow the samples and are written at the end.

/// What the samples of a file are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shape {
    pub channels: u16,
    pub rate: u32,
}

/// One gap, for the markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Marker {
    pub at: u64,
    pub frames: u64,
    pub text: String,
}

/// The sub-format GUID of PCM after its first two octets (RFC 2361, 4).
const PCM_GUID_TAIL: [u8; 14] = [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71];

impl Shape {
    /// `None` for what a WAV header cannot say.
    pub fn new(channels: u16, rate: u32) -> Option<Shape> {
        let frame = channels.checked_mul(3).filter(|frame| *frame > 0)?;
        rate.checked_mul(u32::from(frame))?;
        Some(Shape { channels, rate })
    }

    /// Octets of one frame.
    pub fn frame(&self) -> u64 {
        u64::from(self.channels) * 3
    }

    pub fn octets_a_second(&self) -> u64 {
        self.frame() * u64::from(self.rate)
    }

    /// Where the samples begin.
    pub fn samples_at(&self) -> u64 {
        // RIFF, JUNK or ds64, fmt, and the data chunk's own header.
        12 + 36 + 8 + self.fmt_len() + 8
    }

    fn fmt_len(&self) -> u64 {
        if self.channels > 2 {
            40
        } else {
            16
        }
    }

    /// The header of a file of `frames`, with `after` octets behind the
    /// samples (the pad octet and the markers).
    pub fn header(&self, frames: u64, after: u64) -> Vec<u8> {
        let data = frames * self.frame();
        let riff = self.samples_at() - 8 + data + after;
        let small = u32::try_from(riff).ok();
        let mut h = Vec::with_capacity(self.samples_at() as usize);
        h.extend(if small.is_some() { b"RIFF" } else { b"RF64" });
        h.extend(small.unwrap_or(u32::MAX).to_le_bytes());
        h.extend(b"WAVE");
        h.extend(if small.is_some() { b"JUNK" } else { b"ds64" });
        h.extend(28u32.to_le_bytes());
        if small.is_some() {
            h.extend([0; 28]);
        } else {
            for size in [riff, data, frames] {
                h.extend(size.to_le_bytes());
            }
            h.extend(0u32.to_le_bytes()); // no table of other long chunks
        }
        h.extend(b"fmt ");
        h.extend((self.fmt_len() as u32).to_le_bytes());
        let extensible = self.channels > 2;
        h.extend(if extensible { 0xFFFEu16 } else { 1 }.to_le_bytes());
        h.extend(self.channels.to_le_bytes());
        h.extend(self.rate.to_le_bytes());
        h.extend((self.rate * self.frame() as u32).to_le_bytes());
        h.extend((self.frame() as u16).to_le_bytes());
        h.extend(24u16.to_le_bytes());
        if extensible {
            h.extend(22u16.to_le_bytes());
            h.extend(24u16.to_le_bytes()); // valid bits
            h.extend(0u32.to_le_bytes()); // no speaker positions
            h.extend(1u16.to_le_bytes());
            h.extend(PCM_GUID_TAIL);
        }
        h.extend(b"data");
        h.extend(small.map_or(u32::MAX, |_| data as u32).to_le_bytes());
        h
    }
}

/// What follows `data` octets of samples: the pad octet, and the markers.
/// A marker past what a cue point can say (2^32 samples) is left to the list.
pub(super) fn tail(data: u64, markers: &[Marker]) -> Vec<u8> {
    let mut out = vec![0; (data % 2) as usize];
    let points: Vec<(u32, u32, &Marker)> = markers
        .iter()
        .filter_map(|m| Some((u32::try_from(m.at).ok()?, m)))
        .enumerate()
        .map(|(n, (at, m))| (n as u32 + 1, at, m))
        .collect();
    if points.is_empty() {
        return out;
    }
    out.extend(b"cue ");
    out.extend((4 + 24 * points.len() as u32).to_le_bytes());
    out.extend((points.len() as u32).to_le_bytes());
    let mut list = b"adtl".to_vec();
    for (id, at, marker) in points {
        out.extend(id.to_le_bytes());
        out.extend(at.to_le_bytes());
        out.extend(b"data");
        out.extend([0; 8]);
        out.extend(at.to_le_bytes());

        list.extend(b"labl");
        list.extend((4 + marker.text.len() as u32 + 1).to_le_bytes());
        list.extend(id.to_le_bytes());
        list.extend(marker.text.as_bytes());
        list.push(0);
        if list.len() % 2 == 1 {
            list.push(0);
        }
        list.extend(b"ltxt");
        list.extend(20u32.to_le_bytes());
        list.extend(id.to_le_bytes());
        list.extend(
            u32::try_from(marker.frames)
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        list.extend(b"rgn ");
        list.extend([0; 8]);
    }
    out.extend(b"LIST");
    out.extend((list.len() as u32).to_le_bytes());
    out.extend(list);
    out
}

/// `sample` as 24-bit PCM, clipped at full scale and rounded, as L24 is.
pub(super) fn pcm24(sample: f32) -> [u8; 3] {
    let value = (sample * 8_388_608.0)
        .round()
        .clamp(-8_388_608.0, 8_388_607.0) as i32;
    let [a, b, c, _] = value.to_le_bytes();
    [a, b, c]
}
