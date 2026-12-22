// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Capture files: pcap and pcapng, read from bytes in memory or from any
//! reader the caller opened.

use std::fmt;
use std::io::{Cursor, Read};
use std::string::{String, ToString};
#[allow(unused_imports)]
use std::{format, vec, vec::Vec};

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
/// capture still being written, or cut) is read as far as it goes and
/// the analyzer told ([`Analyzer::cut_short`]); one that gives no frame
/// before it breaks is an error.
pub fn read_capture<R: Read>(analyzer: &mut Analyzer, mut reader: R) -> Result<(), CaptureError> {
    let mut magic = [0u8; 4];
    reader
        .read_exact(&mut magic)
        .map_err(|_| CaptureError::NotACapture)?;
    let reader = Cursor::new(magic).chain(reader);
    let malformed = |e: &dyn fmt::Display| {
        let mut why = e.to_string();
        // The reader's own words for an interface it refuses say no
        // more; the usual cause is a time resolution it does not take.
        if why.contains("Interface Description Block") {
            why.push_str(
                ": an interface's description is not one this reader takes. It reads time \
                 resolutions down to 10^-9 s and 2^-29 s; a finer one (if_tsresol) is refused",
            );
        }
        CaptureError::Malformed(why)
    };
    let given = analyzer.frames();
    match magic {
        // The section header block of pcapng.
        [0x0a, 0x0d, 0x0d, 0x0a] => {
            let mut reader = PcapNgReader::new(reader).map_err(|e| malformed(&e))?;
            while let Some(block) = reader.next_block() {
                let (block, state) = match block {
                    Ok(block) => block,
                    Err(_) if analyzer.frames() > given => {
                        analyzer.cut_short();
                        return Ok(());
                    }
                    Err(e) => return Err(malformed(&e)),
                };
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
            // A snap length of 0 is some writers' "no limit"; the reader
            // takes it as a limit of 0 and refuses every packet. The
            // rest of the 24-byte header is read here to put the usual
            // largest (262144) in its place.
            let mut reader = reader;
            let mut header = [0u8; 24];
            reader.read_exact(&mut header).map_err(|e| malformed(&e))?;
            if header[16..20] == [0; 4] {
                let most = 262_144u32;
                let big_endian = matches!(magic[0], 0xa1);
                header[16..20].copy_from_slice(&if big_endian {
                    most.to_be_bytes()
                } else {
                    most.to_le_bytes()
                });
            }
            let reader = Cursor::new(header).chain(reader);
            let mut reader = PcapReader::new(reader).map_err(|e| malformed(&e))?;
            let link = LinkType::from_number(u32::from(reader.header().datalink));
            while let Some(packet) = reader.next_packet() {
                let packet = match packet {
                    Ok(packet) => packet,
                    Err(_) if analyzer.frames() > given => {
                        analyzer.cut_short();
                        return Ok(());
                    }
                    Err(e) => return Err(malformed(&e)),
                };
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
