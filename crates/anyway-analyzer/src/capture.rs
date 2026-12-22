// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Capture files: pcap and pcapng, read from bytes in memory or from any
//! reader the caller opened.

use std::fmt;
use std::io::{Cursor, Read};

use pcap_file::pcap::PcapReader;
use pcap_file::pcapng::{Block, PcapNgReader};

use crate::{Analyzer, LinkType, Options, Report};

/// Why a capture file could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CaptureError {
    /// Neither a pcap nor a pcapng file.
    NotACapture,
    /// A pcap or pcapng file that breaks off or does not read; the text
    /// is the reader's.
    Malformed(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureError::NotACapture => write!(f, "not a pcap or pcapng capture file"),
            CaptureError::Malformed(why) => write!(f, "the capture file does not read: {why}"),
        }
    }
}

impl std::error::Error for CaptureError {}

fn nanos(since_1970: std::time::Duration) -> i64 {
    i64::try_from(since_1970.as_nanos()).unwrap_or(i64::MAX)
}

/// Gives every frame of a capture file (pcap or pcapng) to `analyzer`,
/// in the file's order, reading it from `reader` a block at a time: the
/// file need not fit in memory. A file that breaks off part way (a
/// capture still being written, or cut) is an error, and the frames
/// before the break have been given.
pub fn read_capture<R: Read>(analyzer: &mut Analyzer, mut reader: R) -> Result<(), CaptureError> {
    let mut magic = [0u8; 4];
    reader
        .read_exact(&mut magic)
        .map_err(|_| CaptureError::NotACapture)?;
    let reader = Cursor::new(magic).chain(reader);
    let malformed = |e: &dyn fmt::Display| CaptureError::Malformed(e.to_string());
    match magic {
        // The section header block of pcapng.
        [0x0a, 0x0d, 0x0d, 0x0a] => {
            let mut reader = PcapNgReader::new(reader).map_err(|e| malformed(&e))?;
            while let Some(block) = reader.next_block() {
                let (block, state) = block.map_err(|e| malformed(&e))?;
                let (interface, time, data) = match &block {
                    Block::EnhancedPacket(p) => (p.interface_id, p.timestamp, &p.data),
                    // A simple packet block has no time: nothing to measure.
                    _ => continue,
                };
                let link = state
                    .interfaces()
                    .get(interface as usize)
                    .and_then(|i| LinkType::from_number(u32::from(i.linktype)));
                match link {
                    Some(link) => analyzer.frame(link, nanos(time), data),
                    None => analyzer.unknown_link(nanos(time)),
                }
            }
            Ok(())
        }
        // pcap, either byte order, microseconds or nanoseconds.
        [0xa1, 0xb2, 0xc3, 0xd4]
        | [0xd4, 0xc3, 0xb2, 0xa1]
        | [0xa1, 0xb2, 0x3c, 0x4d]
        | [0x4d, 0x3c, 0xb2, 0xa1] => {
            let mut reader = PcapReader::new(reader).map_err(|e| malformed(&e))?;
            let link = LinkType::from_number(u32::from(reader.header().datalink));
            while let Some(packet) = reader.next_packet() {
                let packet = packet.map_err(|e| malformed(&e))?;
                match link {
                    Some(link) => analyzer.frame(link, nanos(packet.timestamp()), packet.data()),
                    None => analyzer.unknown_link(nanos(packet.timestamp())),
                }
            }
            Ok(())
        }
        _ => Err(CaptureError::NotACapture),
    }
}

/// Reads the capture file `bytes` and gives its report. `descriptions`
/// are session descriptions (SDP text) to hold the streams against,
/// beside the SAP announcements in the capture; one that does not read
/// is left out.
pub fn analyze_capture(
    bytes: &[u8],
    descriptions: &[&str],
    options: Options,
) -> Result<Report, CaptureError> {
    let mut analyzer = Analyzer::new(options);
    for text in descriptions {
        let _ = analyzer.describe(text);
    }
    read_capture(&mut analyzer, bytes)?;
    Ok(analyzer.report())
}
