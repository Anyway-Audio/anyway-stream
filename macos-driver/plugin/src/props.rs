// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What the card answers to each property question, as plain values. The
//! property set is the trial plug-in's, which Core Audio on macOS 27.2.1 loaded
//! and listed.
use crate::abi::{fcc, Addr};
use anyway_card_layout::{LAYOUT_VERSION, SAMPLE_RATE};
use std::collections::BTreeMap;

pub const PLUGIN: u32 = 1;
pub const DEVICE: u32 = 2;
pub const STREAM_IN: u32 = 3;
pub const STREAM_OUT: u32 = 4;

pub const NAME: &str = "Anyway Card";
pub const MAKER: &str = "Anyway Audio";
// Kept from before the rename, on purpose: Core Audio, DAWs and aggregate
// devices remember a device by this identifier, so changing it would drop
// every user's selection. It is opaque (nobody sees it) and is renamed in
// the release after the first one under the new name.
pub const DEVICE_UID: &str = "ParadisoCard_UID";
pub const MODEL_UID: &str = "AnywayCard_Model";

/// Channels as "in,out"; settable.
pub const SEL_CHANNELS: u32 = fcc(b"pdCh");
/// What the card is doing, as text; read-only.
pub const SEL_STATUS: u32 = fcc(b"pdSt");
/// The plug-in's version and the shared-memory layouts it serves, as text; read-only.
pub const SEL_VERSION: u32 = fcc(b"pdVr");
/// Channel names as lines "i<N>=<name>" and "o<N>=<name>", N from 1; settable.
pub const SEL_NAMES: u32 = fcc(b"pdNm");
/// The name of the card's memory, for the console user's programs only; read-only.
pub const SEL_ACCESS: u32 = fcc(b"pdAc");

/// Frames in Core Audio's ring for this device, and the clock's period.
pub const PERIOD: u32 = 16_384;
/// kAudioChannelLabel_Unknown.
pub const UNKNOWN_LABEL: u32 = 0xFFFF_FFFF;

const RATE: f64 = SAMPLE_RATE as f64;
const CFSTRING: u32 = fcc(b"cfst");
/// kAudioServerPlugInCustomPropertyDataTypeCFPropertyList.
const PLIST: u32 = fcc(b"plst");

/// A property's value: raw bytes, or text the caller receives as a CFString.
pub enum Val {
    Bytes(Vec<u8>),
    Text(String),
}

/// The names a program gave channels, by channel number from 1. Kept for
/// channels above the current count too, for when the count grows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Names {
    pub inputs: BTreeMap<u32, String>,
    pub outputs: BTreeMap<u32, String>,
}

impl Names {
    pub const fn new() -> Names {
        Names {
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
        }
    }

    /// The stored name of a channel, if it has one.
    pub fn get(&self, input: bool, channel: u32) -> Option<&str> {
        let side = if input { &self.inputs } else { &self.outputs };
        side.get(&channel).map(String::as_str)
    }

    /// Lines "i<N>=<name>" then "o<N>=<name>", each side in channel order;
    /// empty when there are none.
    pub fn text(&self) -> String {
        let lines = self.inputs.iter().map(|(n, t)| format!("i{n}={t}"));
        let lines = lines.chain(self.outputs.iter().map(|(n, t)| format!("o{n}={t}")));
        lines.collect::<Vec<_>>().join("\n")
    }
}

/// The state a property answer may depend on.
pub struct Snapshot {
    pub inputs: u32,
    pub outputs: u32,
    pub running: bool,
    pub status: String,
    pub names: Names,
}

fn u32s(v: &[u32]) -> Option<Val> {
    Some(Val::Bytes(v.iter().flat_map(|x| x.to_ne_bytes()).collect()))
}
fn text(v: &str) -> Option<Val> {
    Some(Val::Text(v.to_string()))
}

/// AudioStreamBasicDescription (with a rate range for AudioStreamRangedDescription):
/// 32-bit float, packed, interleaved.
fn format(channels: u32, ranged: bool) -> Option<Val> {
    const FLOAT_PACKED: u32 = 1 | 8;
    let mut b = Vec::with_capacity(56);
    b.extend(RATE.to_ne_bytes());
    for w in [
        fcc(b"lpcm"),
        FLOAT_PACKED,
        4 * channels,
        1,
        4 * channels,
        channels,
        32,
        0,
    ] {
        b.extend(w.to_ne_bytes());
    }
    if ranged {
        b.extend(RATE.to_ne_bytes());
        b.extend(RATE.to_ne_bytes());
    }
    Some(Val::Bytes(b))
}

/// AudioChannelLayout with one description per output channel: left, right,
/// then unlabelled.
fn layout(outputs: u32) -> Option<Val> {
    let mut b = Vec::with_capacity(12 + 20 * outputs as usize);
    for w in [0u32, 0, outputs] {
        b.extend(w.to_ne_bytes());
    }
    for ch in 1..=outputs {
        let label = if ch <= 2 { ch } else { UNKNOWN_LABEL };
        b.extend(label.to_ne_bytes());
        b.extend([0u8; 16]); // flags and coordinates
    }
    Some(Val::Bytes(b))
}

/// "<crate version> layout <lowest>-<highest>": the layouts of the shared
/// memory this build serves (today only the one).
pub fn version_text() -> String {
    format!(
        "{} layout {LAYOUT_VERSION}-{LAYOUT_VERSION}",
        env!("CARGO_PKG_VERSION")
    )
}

/// The value of a property, or None when the object does not have it.
/// The qualifier is the text a UID lookup ('uidd') carries.
pub fn value(obj: u32, addr: &Addr, qualifier: Option<&str>, s: &Snapshot) -> Option<Val> {
    let sel = addr.sel.to_be_bytes();
    let scope = addr.scope.to_be_bytes();
    let streams: &[u32] = match &scope {
        b"inpt" => &[STREAM_IN],
        b"outp" => &[STREAM_OUT],
        _ => &[STREAM_IN, STREAM_OUT],
    };
    match obj {
        PLUGIN => match &sel {
            b"bcls" => u32s(&[fcc(b"aobj")]),
            b"clas" => u32s(&[fcc(b"aplg")]),
            b"stdv" => u32s(&[0]),
            b"lmak" => text(MAKER),
            b"ownd" | b"dev#" => u32s(&[DEVICE]),
            b"box#" | b"clk#" => u32s(&[]),
            b"uidd" => u32s(&[if qualifier == Some(DEVICE_UID) {
                DEVICE
            } else {
                0
            }]),
            b"uidb" | b"uidc" => u32s(&[0]),
            b"rsrc" => text(""),
            _ => None,
        },
        DEVICE => match &sel {
            b"bcls" => u32s(&[fcc(b"aobj")]),
            b"clas" => u32s(&[fcc(b"adev")]),
            b"stdv" => u32s(&[PLUGIN]),
            b"lnam" => text(NAME),
            b"lmak" => text(MAKER),
            b"uid " => text(DEVICE_UID),
            b"muid" => text(MODEL_UID),
            b"tran" => u32s(&[fcc(b"virt")]),
            b"akin" => u32s(&[DEVICE]),
            b"clkd" => u32s(&[0]),
            b"livn" => u32s(&[1]),
            b"goin" => u32s(&[s.running as u32]),
            b"dflt" => u32s(&[1]),
            b"sflt" => u32s(&[0]),
            b"ltnc" | b"saft" => u32s(&[0]),
            b"stm#" | b"ownd" => u32s(streams),
            b"ctrl" => u32s(&[]),
            b"nsrt" => Some(Val::Bytes(RATE.to_ne_bytes().to_vec())),
            b"nsr#" => Some(Val::Bytes(
                [RATE.to_ne_bytes(), RATE.to_ne_bytes()].concat(),
            )),
            b"hidn" => u32s(&[0]),
            b"dch2" => u32s(&[1, 2]),
            b"srnd" => layout(s.outputs),
            b"ring" => u32s(&[PERIOD]),
            b"cstb" => u32s(&[1]),
            b"cust" => u32s(&[
                SEL_CHANNELS,
                CFSTRING,
                0,
                SEL_STATUS,
                CFSTRING,
                0,
                SEL_NAMES,
                CFSTRING,
                0,
                SEL_VERSION,
                CFSTRING,
                0,
                // Data and qualifier both property lists: a CFData nonce
                // in, the name padded with it out.
                SEL_ACCESS,
                PLIST,
                PLIST,
            ]),
            b"pdCh" => Some(Val::Text(format!("{},{}", s.inputs, s.outputs))),
            b"pdSt" => text(&s.status),
            b"pdNm" => text(&s.names.text()),
            b"pdVr" => text(&version_text()),
            // The answer is a CFData that depends on who asks and on the
            // request's nonce: the driver entry makes it. Its size, a CF
            // reference's, is the same for everyone and needs no secret.
            b"pdAc" => text(""),
            b"lchn" => {
                let count = match &scope {
                    b"inpt" => s.inputs,
                    b"outp" => s.outputs,
                    _ => 0,
                };
                (1..=count).contains(&addr.elem).then(|| {
                    let stored = s.names.get(scope == *b"inpt", addr.elem);
                    Val::Text(
                        stored.map_or_else(|| format!("Anyway Card {}", addr.elem), str::to_string),
                    )
                })
            }
            _ => None,
        },
        STREAM_IN | STREAM_OUT => {
            let channels = if obj == STREAM_IN {
                s.inputs
            } else {
                s.outputs
            };
            match &sel {
                b"bcls" => u32s(&[fcc(b"aobj")]),
                b"clas" => u32s(&[fcc(b"astr")]),
                b"stdv" => u32s(&[DEVICE]),
                b"sact" => u32s(&[1]),
                b"sdir" => u32s(&[(obj == STREAM_IN) as u32]),
                b"term" => u32s(&[if obj == STREAM_IN {
                    fcc(b"micr")
                } else {
                    fcc(b"spkr")
                }]),
                b"schn" => u32s(&[1]),
                b"ltnc" => u32s(&[0]),
                b"sfmt" | b"pft " => format(channels, false),
                b"sfma" | b"pfta" => format(channels, true),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether a property's value is a list, of which a short buffer gets the
/// part that fits. Every other value must fit whole.
pub fn is_list(addr: &Addr) -> bool {
    matches!(
        &addr.sel.to_be_bytes(),
        b"ownd"
            | b"dev#"
            | b"box#"
            | b"clk#"
            | b"stm#"
            | b"ctrl"
            | b"nsr#"
            | b"cust"
            | b"sfma"
            | b"pfta"
    )
}

/// Whether a property the object has may be set.
pub fn settable(obj: u32, addr: &Addr) -> bool {
    obj == DEVICE && (addr.sel == SEL_CHANNELS || addr.sel == SEL_NAMES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(inputs: u32, outputs: u32) -> Snapshot {
        Snapshot {
            inputs,
            outputs,
            running: false,
            status: String::new(),
            names: Names::default(),
        }
    }
    fn addr(sel: &[u8; 4], scope: &[u8; 4], elem: u32) -> Addr {
        Addr {
            sel: fcc(sel),
            scope: fcc(scope),
            elem,
        }
    }
    fn bytes(v: Option<Val>) -> Vec<u8> {
        match v {
            Some(Val::Bytes(b)) => b,
            _ => panic!("expected bytes"),
        }
    }
    fn word(b: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn formats_follow_channel_count() {
        let s = snap(64, 16);
        for sel in [b"sfmt", b"pft ", b"sfma", b"pfta"] {
            let a = addr(sel, b"glob", 0);
            let input = bytes(value(STREAM_IN, &a, None, &s));
            let output = bytes(value(STREAM_OUT, &a, None, &s));
            // mBytesPerPacket, mBytesPerFrame, mChannelsPerFrame
            assert_eq!(
                (word(&input, 16), word(&input, 24), word(&input, 28)),
                (256, 256, 64)
            );
            assert_eq!(
                (word(&output, 16), word(&output, 24), word(&output, 28)),
                (64, 64, 16)
            );
        }
    }

    #[test]
    fn channel_names() {
        let s = snap(64, 16);
        let name =
            |scope: &[u8; 4], elem| match value(DEVICE, &addr(b"lchn", scope, elem), None, &s) {
                Some(Val::Text(t)) => Some(t),
                Some(Val::Bytes(_)) => panic!("lchn is text"),
                None => None,
            };
        assert_eq!(name(b"inpt", 1).as_deref(), Some("Anyway Card 1"));
        assert_eq!(name(b"inpt", 64).as_deref(), Some("Anyway Card 64"));
        assert_eq!(name(b"inpt", 65), None);
        assert_eq!(name(b"outp", 16).as_deref(), Some("Anyway Card 16"));
        assert_eq!(name(b"outp", 17), None);
        assert_eq!(name(b"inpt", 0), None);
        assert_eq!(name(b"glob", 1), None);
    }

    #[test]
    fn stored_names_answer_for_their_channels_only() {
        let mut s = snap(4, 2);
        s.names.inputs.insert(2, "Left".into());
        s.names.inputs.insert(9, "Later".into());
        s.names.outputs.insert(1, "Main".into());
        let name =
            |scope: &[u8; 4], elem| match value(DEVICE, &addr(b"lchn", scope, elem), None, &s) {
                Some(Val::Text(t)) => Some(t),
                _ => None,
            };
        assert_eq!(name(b"inpt", 2).as_deref(), Some("Left"));
        assert_eq!(name(b"inpt", 3).as_deref(), Some("Anyway Card 3"));
        assert_eq!(name(b"inpt", 9), None);
        assert_eq!(name(b"outp", 1).as_deref(), Some("Main"));
        assert_eq!(name(b"outp", 2).as_deref(), Some("Anyway Card 2"));
        let text = match value(DEVICE, &addr(b"pdNm", b"glob", 0), None, &s) {
            Some(Val::Text(t)) => t,
            _ => panic!("pdNm is text"),
        };
        assert_eq!(text, "i2=Left\ni9=Later\no1=Main");
    }

    #[test]
    fn layout_lists_every_output_channel() {
        let b = bytes(value(DEVICE, &addr(b"srnd", b"outp", 0), None, &snap(2, 5)));
        assert_eq!(b.len(), 12 + 5 * 20);
        assert_eq!(word(&b, 8), 5);
        let labels: Vec<u32> = (0..5).map(|i| word(&b, 12 + i * 20)).collect();
        assert_eq!(labels, [1, 2, UNKNOWN_LABEL, UNKNOWN_LABEL, UNKNOWN_LABEL]);
    }
}
