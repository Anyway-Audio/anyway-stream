// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Capture position jumps: a packet whose device position
//! (`IAudioCaptureClient::GetBuffer`'s `pu64DevicePosition`) is not where
//! the previous packet ended. Each one is recorded with its size and with
//! the packet's flags, so the report says whether WASAPI also set
//! `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` on it. Learn defines that flag
//! as "The data in the packet is not correlated with the previous packet's
//! device position; this is possibly due to a stream state transition or
//! timing glitch." On the bench a jump after the client fell a buffer
//! behind came with flags 0x0, so the flag alone does not show a jump; the
//! position does.

use super::analysis::FLAG_DATA_DISCONTINUITY;

/// Jumps kept in detail; later ones are only counted.
pub const MAX_JUMPS: usize = 32;

/// One position jump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Jump {
    /// 1 for the first jump of the run.
    pub number: u64,
    /// The packet's QPC time (100 ns units, as GetBuffer gives it).
    pub qpc: u64,
    pub position: u64,
    pub expected: u64,
    /// Frames in the packet.
    pub frames: u64,
    pub flags: u32,
}

impl Jump {
    /// Frames skipped (negative: the position went back).
    pub fn delta(&self) -> i64 {
        self.position as i64 - self.expected as i64
    }

    pub fn discontinuity_flag(&self) -> bool {
        self.flags & FLAG_DATA_DISCONTINUITY != 0
    }

    /// One line for the log.
    pub fn line(&self, rate: u32) -> String {
        let d = self.delta();
        format!(
            "capture position jump #{} at qpc100ns {}: position {}, expected {} ({d:+} frames, {:+.2} ms), packet {} frames, flags {:#x}, DATA_DISCONTINUITY {}",
            self.number,
            self.qpc,
            self.position,
            self.expected,
            d as f64 * 1e3 / f64::from(rate.max(1)),
            self.frames,
            self.flags,
            if self.discontinuity_flag() {
                "set"
            } else {
                "not set"
            }
        )
    }
}

/// Follows packet positions.
#[derive(Debug)]
pub struct Jumps {
    next: Option<u64>,
    pub packets: u64,
    pub count: u64,
    pub flagged: u64,
    /// DATA_DISCONTINUITY on packets after the first (with or without a
    /// jump).
    pub discontinuity_packets: u64,
    pub first_packet_flags: Option<u32>,
    pub list: Vec<Jump>,
}

impl Default for Jumps {
    fn default() -> Jumps {
        Jumps {
            next: None,
            packets: 0,
            count: 0,
            flagged: 0,
            discontinuity_packets: 0,
            first_packet_flags: None,
            // Allocated up front: `packet` runs on the capture thread.
            list: Vec::with_capacity(MAX_JUMPS),
        }
    }
}

impl Jumps {
    /// One packet; the jump, if its position is not where the last ended.
    pub fn packet(&mut self, position: u64, frames: u64, flags: u32, qpc: u64) -> Option<Jump> {
        self.packets += 1;
        if self.first_packet_flags.is_none() {
            self.first_packet_flags = Some(flags);
        } else if flags & FLAG_DATA_DISCONTINUITY != 0 {
            self.discontinuity_packets += 1;
        }
        let expected = self.next.replace(position + frames)?;
        if expected == position {
            return None;
        }
        self.count += 1;
        let jump = Jump {
            number: self.count,
            qpc,
            position,
            expected,
            frames,
            flags,
        };
        if jump.discontinuity_flag() {
            self.flagged += 1;
        }
        if self.list.len() < MAX_JUMPS {
            self.list.push(jump);
        }
        Some(jump)
    }

    /// The jump, if any, at which `position` is the first frame.
    pub fn at(&self, position: u64) -> Option<&Jump> {
        self.list.iter().find(|j| j.position == position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_packets_are_no_jump() {
        let mut j = Jumps::default();
        for k in 0..100u64 {
            assert_eq!(j.packet(1_000 + k * 480, 480, 0, k), None);
        }
        assert_eq!((j.packets, j.count, j.flagged), (100, 0, 0));
    }

    #[test]
    fn a_jump_is_recorded_with_its_flags() {
        let mut j = Jumps::default();
        j.packet(959_040, 480, FLAG_DATA_DISCONTINUITY, 1);
        let jump = j.packet(983_151, 480, 0, 27_173_988_323).expect("a jump");
        assert_eq!(jump.delta(), 23_631);
        assert_eq!(jump.expected, 959_520);
        assert!(!jump.discontinuity_flag());
        assert_eq!(
            jump.line(48_000),
            "capture position jump #1 at qpc100ns 27173988323: position 983151, expected 959520 (+23631 frames, +492.31 ms), packet 480 frames, flags 0x0, DATA_DISCONTINUITY not set"
        );
        // The first packet's flag is shown apart, not counted.
        assert_eq!(j.first_packet_flags, Some(FLAG_DATA_DISCONTINUITY));
        assert_eq!(j.discontinuity_packets, 0);
        let again = j.packet(990_000, 480, FLAG_DATA_DISCONTINUITY, 2).unwrap();
        assert!(again
            .line(48_000)
            .ends_with("flags 0x1, DATA_DISCONTINUITY set"));
        assert_eq!((j.count, j.flagged, j.discontinuity_packets), (2, 1, 1));
        assert_eq!(j.at(983_151).map(|x| x.number), Some(1));
        assert!(j.at(983_152).is_none());
    }

    #[test]
    fn jumps_are_capped_but_counted() {
        let mut j = Jumps::default();
        let mut p = 0;
        for _ in 0..(MAX_JUMPS + 10) {
            j.packet(p, 10, 0, 0);
            p += 20;
        }
        assert_eq!(j.count, (MAX_JUMPS + 9) as u64);
        assert_eq!(j.list.len(), MAX_JUMPS);
    }
}
