// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The control device's ABI, version 1: the Rust mirror of
//! `windows-driver/src/ioctl.h`. A test parses that header and checks every
//! number here against it.

pub const ABI: u32 = 1;
pub const DEVICE_TYPE: u32 = 0x8A3D;

/// CTL_CODE(type, function, method, access).
pub const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

pub const METHOD_BUFFERED: u32 = 0;
pub const METHOD_OUT_DIRECT: u32 = 2;
pub const FILE_READ_ACCESS: u32 = 1;
pub const FILE_WRITE_ACCESS: u32 = 2;

pub const IOCTL_QUERY: u32 = ctl_code(DEVICE_TYPE, 0x800, METHOD_BUFFERED, FILE_READ_ACCESS);
pub const IOCTL_ATTACH: u32 = ctl_code(
    DEVICE_TYPE,
    0x801,
    METHOD_OUT_DIRECT,
    FILE_READ_ACCESS | FILE_WRITE_ACCESS,
);
pub const IOCTL_DETACH: u32 = ctl_code(
    DEVICE_TYPE,
    0x802,
    METHOD_BUFFERED,
    FILE_READ_ACCESS | FILE_WRITE_ACCESS,
);

pub const FORMATS_ALL: u32 = 0x7;
pub const STREAM_NONE: u32 = 0;
pub const STREAM_STOPPED: u32 = 1;
pub const STREAM_RUNNING: u32 = 2;
pub const STATUS_STARTED: u32 = 0x1;

pub const CARD_INFO_BYTES: usize = 152;
pub const ATTACH_IN_BYTES: usize = 8;

/// PARADISO_CARD_INFO.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CardInfo {
    pub abi: u32,
    pub layout_version: u32,
    pub region_bytes: u64,
    pub inputs: u32,
    pub outputs: u32,
    pub sample_rate: u32,
    pub formats: u32,
    pub render_state: u32,
    pub capture_state: u32,
    pub owner_pid: u32,
    pub status: u32,
    pub qpc_frequency: u64,
    pub input_lead: u32,
    pub output_lag: u32,
    pub instance: u64,
    pub late_ticks: u64,
    pub ticks: u64,
    pub max_tick_qpc: u64,
    pub input_missing: u64,
    pub attaches: u64,
    pub card_frame: u64,
    pub max_dpc_qpc: u64,
    pub skipped_frames: u64,
    pub dpc_calls: u64,
    pub dpc_slow: u64,
}

/// PARADISO_ATTACH_IN.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttachIn {
    pub abi: u32,
    pub flags: u32,
}

const _: () = assert!(size_of::<CardInfo>() == CARD_INFO_BYTES);
const _: () = assert!(size_of::<AttachIn>() == ATTACH_IN_BYTES);

pub fn state_name(state: u32) -> &'static str {
    match state {
        STREAM_NONE => "none",
        STREAM_STOPPED => "stopped",
        STREAM_RUNNING => "running",
        _ => "?",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Every `#define PARADISO_<NAME> <number>` in the driver's ioctl.h.
    fn defines() -> HashMap<String, u64> {
        include_str!("../../../windows-driver/src/ioctl.h")
            .lines()
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                (w.next()? == "#define").then_some(())?;
                let name = w.next()?;
                let v = w.next()?;
                let v = match v.strip_prefix("0x") {
                    Some(hex) => u64::from_str_radix(hex, 16).ok()?,
                    None => v.parse().ok()?,
                };
                Some((name.to_string(), v))
            })
            .collect()
    }

    #[test]
    fn the_header_agrees() {
        let d = defines();
        let want: &[(&str, u64)] = &[
            ("PARADISO_ABI", ABI.into()),
            ("PARADISO_DEVICE_TYPE", DEVICE_TYPE.into()),
            ("PARADISO_IOCTL_QUERY", IOCTL_QUERY.into()),
            ("PARADISO_IOCTL_ATTACH", IOCTL_ATTACH.into()),
            ("PARADISO_IOCTL_DETACH", IOCTL_DETACH.into()),
            ("PARADISO_FORMATS_ALL", FORMATS_ALL.into()),
            ("PARADISO_STREAM_NONE", STREAM_NONE.into()),
            ("PARADISO_STREAM_STOPPED", STREAM_STOPPED.into()),
            ("PARADISO_STREAM_RUNNING", STREAM_RUNNING.into()),
            ("PARADISO_STATUS_STARTED", STATUS_STARTED.into()),
            ("PARADISO_CARD_INFO_BYTES", CARD_INFO_BYTES as u64),
            ("PARADISO_ATTACH_IN_BYTES", ATTACH_IN_BYTES as u64),
        ];
        for (name, value) in want {
            assert_eq!(d.get(*name), Some(value), "{name}");
        }
        assert_eq!(d.len(), want.len(), "{:?}", d.keys().collect::<Vec<_>>());
    }

    #[test]
    fn the_struct_fields_follow_the_header_order() {
        // The C struct's field names, in order, against this struct's.
        let text = include_str!("../../../windows-driver/src/ioctl.h");
        let body = text
            .split("typedef struct _PARADISO_CARD_INFO {")
            .nth(1)
            .and_then(|s| s.split('}').next())
            .expect("PARADISO_CARD_INFO in ioctl.h");
        let fields: Vec<(String, String)> = body
            .lines()
            .filter_map(|l| {
                let l = l.split("//").next()?.trim();
                let (ty, name) = l.strip_suffix(';')?.split_once(char::is_whitespace)?;
                Some((ty.to_string(), name.trim().to_string()))
            })
            .collect();
        let rust = [
            "abi",
            "layout_version",
            "region_bytes",
            "inputs",
            "outputs",
            "sample_rate",
            "formats",
            "render_state",
            "capture_state",
            "owner_pid",
            "status",
            "qpc_frequency",
            "input_lead",
            "output_lag",
            "instance",
            "late_ticks",
            "ticks",
            "max_tick_qpc",
            "input_missing",
            "attaches",
            "card_frame",
            "max_dpc_qpc",
            "skipped_frames",
            "dpc_calls",
            "dpc_slow",
        ];
        assert_eq!(fields.len(), rust.len());
        let mut size = 0;
        for ((ty, c), r) in fields.iter().zip(rust) {
            assert_eq!(c.to_lowercase(), r.replace('_', ""), "{c}");
            size += match ty.as_str() {
                "ULONG" => 4,
                "ULONGLONG" => 8,
                t => panic!("type {t}"),
            };
        }
        assert_eq!(size, CARD_INFO_BYTES);
    }

    #[test]
    fn codes_match_ctl_code() {
        // As written out in ioctl.h's comment.
        assert_eq!(IOCTL_QUERY, 0x8A3D_6000);
        assert_eq!(IOCTL_ATTACH, 0x8A3D_E006);
        assert_eq!(IOCTL_DETACH, 0x8A3D_E008);
    }
}
