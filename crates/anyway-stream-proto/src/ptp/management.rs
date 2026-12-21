// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! PTP management messages (IEEE 1588-2019 clause 15): the message
//! (15.4), its one TLV (15.5.2, MANAGEMENT; 15.5.4,
//! MANAGEMENT_ERROR_STATUS), and the data fields of the TLVs an ordinary
//! clock answers a GET with (15.5.3).
//!
//! Both profiles this crate serves ask for this mechanism (AES67-2023
//! A.2.3; SMPTE ST 2059-2:2021 6.3), and both carry their profile
//! identifier in the CLOCK_DESCRIPTION TLV (AES67 A.2.1, ST 2059-2 6.1;
//! IEEE 1588-2019 15.5.3.1.2.10).
//!
//! Reading borrows from the buffer and allocates nothing; writing makes
//! one `Vec`. A TLV of another type (an ST 2059-2 SM TLV, of
//! ORGANIZATION_EXTENSION type, comes in a management message too) is
//! read as [`Tlv::Other`].

use alloc::vec::Vec;

use super::{parse_header, ClockIdentity, Header, PortIdentity, PtpError, HEADER_LEN, MANAGEMENT};

/// Length of the management message's fields before its TLV: the common
/// header and targetPortIdentity, startingBoundaryHops, boundaryHops,
/// actionField and a reserved octet (IEEE 1588-2019 Table 56).
pub const MANAGEMENT_HEADER_LEN: usize = HEADER_LEN + 14;

/// controlField of a management message in the 2008 edition (13.3.2.13,
/// Table 42 of 1588-2019, kept there for the version 1 hardware option);
/// a writer at minorVersionPTP 1 sends 0.
pub const MANAGEMENT_CONTROL: u8 = 0x04;

/// logMessageInterval of a management message: 0x7F, not applicable
/// (IEEE 1588-2019 13.3.2.14, Table 42).
pub const LOG_INTERVAL_NONE: i8 = 0x7f;

/// The actionField values (IEEE 1588-2019 15.4.1.6, Table 57).
pub mod action {
    /// Read the data a managementId names.
    pub const GET: u8 = 0x0;
    /// Change it.
    pub const SET: u8 = 0x1;
    /// The answer to a GET or SET.
    pub const RESPONSE: u8 = 0x2;
    /// Start the event a managementId names.
    pub const COMMAND: u8 = 0x3;
    /// The answer to a COMMAND.
    pub const ACKNOWLEDGE: u8 = 0x4;
}

/// tlvType values used here (IEEE 1588-2019 14.1.1, Table 52).
pub mod tlv_type {
    /// A MANAGEMENT TLV (15.5.2).
    pub const MANAGEMENT: u16 = 0x0001;
    /// A MANAGEMENT_ERROR_STATUS TLV (15.5.4).
    pub const MANAGEMENT_ERROR_STATUS: u16 = 0x0002;
    /// An ORGANIZATION_EXTENSION TLV: what an ST 2059-2 SM TLV is.
    pub const ORGANIZATION_EXTENSION: u16 = 0x0003;
}

/// managementId values (IEEE 1588-2019 15.5.2.3, Table 59), those this
/// crate names.
pub mod id {
    /// NULL_PTP_MANAGEMENT: no data, no effect (15.5.3.1.1).
    pub const NULL_PTP_MANAGEMENT: u16 = 0x0000;
    /// CLOCK_DESCRIPTION (15.5.3.1.2).
    pub const CLOCK_DESCRIPTION: u16 = 0x0001;
    /// USER_DESCRIPTION (15.5.3.1.3).
    pub const USER_DESCRIPTION: u16 = 0x0002;
    /// DEFAULT_DATA_SET (15.5.3.3.1).
    pub const DEFAULT_DATA_SET: u16 = 0x2000;
    /// CURRENT_DATA_SET (15.5.3.4.1).
    pub const CURRENT_DATA_SET: u16 = 0x2001;
    /// PARENT_DATA_SET (15.5.3.5.1).
    pub const PARENT_DATA_SET: u16 = 0x2002;
    /// TIME_PROPERTIES_DATA_SET (15.5.3.6.1).
    pub const TIME_PROPERTIES_DATA_SET: u16 = 0x2003;
    /// PORT_DATA_SET (15.5.3.7.1).
    pub const PORT_DATA_SET: u16 = 0x2004;
    /// PRIORITY1 (15.5.3.3.2).
    pub const PRIORITY1: u16 = 0x2005;
    /// PRIORITY2 (15.5.3.3.3).
    pub const PRIORITY2: u16 = 0x2006;
    /// DOMAIN (15.5.3.3.4).
    pub const DOMAIN: u16 = 0x2007;
}

/// managementErrorId values (IEEE 1588-2019 15.5.4.4, Table 109).
pub mod error {
    /// The answer would not fit one message.
    pub const RESPONSE_TOO_BIG: u16 = 0x0001;
    /// The managementId is not known.
    pub const NO_SUCH_ID: u16 = 0x0002;
    /// The data's length was wrong for the managementId.
    pub const WRONG_LENGTH: u16 = 0x0003;
    /// A value was wrong.
    pub const WRONG_VALUE: u16 = 0x0004;
    /// Not configurable.
    pub const NOT_SETABLE: u16 = 0x0005;
    /// The operation is not supported by this PTP Instance.
    pub const NOT_SUPPORTED: u16 = 0x0006;
    /// The target port is not present.
    pub const UNPOPULATED: u16 = 0x0007;
    /// Any other error.
    pub const GENERAL_ERROR: u16 = 0xfffe;
}

/// The profile identifier of the AES67 media profile (AES67-2023 A.2.1).
pub const AES67_PROFILE: [u8; 6] = [0x00, 0x0b, 0x5e, 0x00, 0x01, 0x00];
/// The profile identifier of SMPTE ST 2059-2 (ST 2059-2:2021 6.1).
pub const ST2059_2_PROFILE: [u8; 6] = [0x68, 0x97, 0xe8, 0x00, 0x01, 0x00];
/// The profile identifier of IEEE 1588-2008's delay request-response
/// default profile (J.3.1).
pub const DEFAULT_E2E_PROFILE: [u8; 6] = [0x00, 0x1b, 0x19, 0x00, 0x01, 0x00];
/// The profile identifier of IEEE 1588-2008's peer-to-peer default
/// profile (J.4.1).
pub const DEFAULT_P2P_PROFILE: [u8; 6] = [0x00, 0x1b, 0x19, 0x00, 0x02, 0x00];

/// The one TLV a management message carries (IEEE 1588-2019 15.4.1.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tlv<'a> {
    /// A MANAGEMENT TLV (15.5.2): its managementId and data field.
    Management {
        /// The managementId.
        id: u16,
        /// The dataField, as sent.
        data: &'a [u8],
    },
    /// A MANAGEMENT_ERROR_STATUS TLV (15.5.4).
    Error {
        /// The managementErrorId.
        error: u16,
        /// The managementId of the TLV in error.
        id: u16,
        /// The displayData and any pad, as sent (a PTPText, or nothing).
        display: &'a [u8],
    },
    /// Any other TLV type, such as an ST 2059-2 SM TLV
    /// ([`tlv_type::ORGANIZATION_EXTENSION`]).
    Other {
        /// The tlvType.
        tlv_type: u16,
        /// Its valueField, as sent.
        value: &'a [u8],
    },
}

/// A PTP management message (IEEE 1588-2019 15.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Management<'a> {
    /// The common header. Its `message_type` is [`MANAGEMENT`] when read.
    pub header: Header,
    /// targetPortIdentity: the port acted on, or [`PortIdentity::ALL`]
    /// (15.4.1.3).
    pub target: PortIdentity,
    /// startingBoundaryHops (15.4.1.4).
    pub starting_boundary_hops: u8,
    /// boundaryHops (15.4.1.5).
    pub boundary_hops: u8,
    /// actionField, the low four bits of its octet (15.4.1.6; see
    /// [`action`]). Reserved values (5 to 15) are read as they are.
    pub action: u8,
    /// The TLV.
    pub tlv: Tlv<'a>,
}

/// Reads a management message. Fails as [`super::parse`] does on its
/// header, when the message is not of type [`MANAGEMENT`]
/// ([`PtpError::Truncated`] is not said for that: it is `NotManagement`),
/// when it is shorter than its fields, or when its TLV's lengthField
/// overruns the message or is odd (5.3.8 asks for an even length).
/// Octets after the TLV are ignored.
pub fn parse(buf: &[u8]) -> Result<Management<'_>, ManagementError> {
    let (header, length) = parse_header(buf).map_err(ManagementError::Ptp)?;
    if header.message_type != MANAGEMENT {
        return Err(ManagementError::NotManagement);
    }
    let buf = &buf[..length];
    if buf.len() < MANAGEMENT_HEADER_LEN + 4 {
        return Err(ManagementError::Ptp(PtpError::Truncated));
    }
    let target = PortIdentity::read(&buf[HEADER_LEN..HEADER_LEN + 10]);
    let tlv_at = MANAGEMENT_HEADER_LEN;
    let kind = u16::from_be_bytes([buf[tlv_at], buf[tlv_at + 1]]);
    let tlv_length = u16::from_be_bytes([buf[tlv_at + 2], buf[tlv_at + 3]]) as usize;
    let value = buf
        .get(tlv_at + 4..tlv_at + 4 + tlv_length)
        .ok_or(ManagementError::Ptp(PtpError::Truncated))?;
    if !tlv_length.is_multiple_of(2) {
        return Err(ManagementError::BadTlv);
    }
    let tlv = match kind {
        tlv_type::MANAGEMENT => {
            if value.len() < 2 {
                return Err(ManagementError::BadTlv);
            }
            Tlv::Management {
                id: u16::from_be_bytes([value[0], value[1]]),
                data: &value[2..],
            }
        }
        tlv_type::MANAGEMENT_ERROR_STATUS => {
            if value.len() < 8 {
                return Err(ManagementError::BadTlv);
            }
            Tlv::Error {
                error: u16::from_be_bytes([value[0], value[1]]),
                id: u16::from_be_bytes([value[2], value[3]]),
                display: &value[8..],
            }
        }
        tlv_type => Tlv::Other { tlv_type, value },
    };
    Ok(Management {
        header,
        target,
        starting_boundary_hops: buf[HEADER_LEN + 10],
        boundary_hops: buf[HEADER_LEN + 11],
        action: buf[HEADER_LEN + 12] & 0x0f,
        tlv,
    })
}

/// Why [`parse`] could not read a management message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ManagementError {
    /// Its header could not be read, or it is shorter than its fields.
    Ptp(PtpError),
    /// Not a management message.
    NotManagement,
    /// Its TLV's length is odd, or too short for its type.
    BadTlv,
}

/// Writes a management message as IEEE 1588-2008 writes it
/// (minorVersionPTP 0, controlField [`MANAGEMENT_CONTROL`]); a sender at
/// minorVersionPTP 1 sets that octet and controlField 0 afterwards.
/// `message.header.message_type` and `log_interval` are not used: the
/// type is [`MANAGEMENT`] and the interval [`LOG_INTERVAL_NONE`]. A data
/// field of odd length is padded with a zero octet (15.5.2.2; 5.3.8).
/// Returns `None` when the message would be longer than 65535 octets.
pub fn write(message: &Management<'_>) -> Option<Vec<u8>> {
    let (kind, body_len) = match message.tlv {
        Tlv::Management { data, .. } => (tlv_type::MANAGEMENT, 2 + data.len()),
        Tlv::Error { display, .. } => (tlv_type::MANAGEMENT_ERROR_STATUS, 8 + display.len()),
        Tlv::Other { tlv_type, value } => (tlv_type, value.len()),
    };
    let tlv_length = body_len + usize::from(!body_len.is_multiple_of(2));
    let length = MANAGEMENT_HEADER_LEN + 4 + tlv_length;
    let length_field = u16::try_from(length).ok()?;
    let tlv_length_field = u16::try_from(tlv_length).ok()?;
    let mut out = vec![0u8; length];
    let h = &message.header;
    out[0] = MANAGEMENT;
    out[1] = 2;
    out[2..4].copy_from_slice(&length_field.to_be_bytes());
    out[4] = h.domain;
    out[6..8].copy_from_slice(&h.flags.to_be_bytes());
    out[8..16].copy_from_slice(&h.correction.to_be_bytes());
    h.source.write(&mut out[20..30]);
    out[30..32].copy_from_slice(&h.sequence_id.to_be_bytes());
    out[32] = MANAGEMENT_CONTROL;
    out[33] = LOG_INTERVAL_NONE as u8;
    message.target.write(&mut out[HEADER_LEN..HEADER_LEN + 10]);
    out[HEADER_LEN + 10] = message.starting_boundary_hops;
    out[HEADER_LEN + 11] = message.boundary_hops;
    out[HEADER_LEN + 12] = message.action & 0x0f;
    let tlv = &mut out[MANAGEMENT_HEADER_LEN..];
    tlv[0..2].copy_from_slice(&kind.to_be_bytes());
    tlv[2..4].copy_from_slice(&tlv_length_field.to_be_bytes());
    let value = &mut tlv[4..];
    match message.tlv {
        Tlv::Management { id, data } => {
            value[0..2].copy_from_slice(&id.to_be_bytes());
            value[2..2 + data.len()].copy_from_slice(data);
        }
        Tlv::Error { error, id, display } => {
            value[0..2].copy_from_slice(&error.to_be_bytes());
            value[2..4].copy_from_slice(&id.to_be_bytes());
            value[8..8 + display.len()].copy_from_slice(display);
        }
        Tlv::Other { value: v, .. } => value[..v.len()].copy_from_slice(v),
    }
    Some(out)
}

/// Appends a PTPText (5.3.9): a length octet, then the UTF-8 text, cut
/// at `max_symbols` symbols and at 255 octets, on a symbol's boundary.
pub fn push_text(out: &mut Vec<u8>, text: &str, max_symbols: usize) {
    let mut end = 0;
    for (symbols, (at, c)) in text.char_indices().enumerate() {
        if symbols >= max_symbols || at + c.len_utf8() > 255 {
            break;
        }
        end = at + c.len_utf8();
    }
    out.push(end as u8);
    out.extend_from_slice(&text.as_bytes()[..end]);
}

/// Reads a PTPText at the start of `b`: its octets and what follows.
fn read_text(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&n, rest) = b.split_first()?;
    let n = n as usize;
    (rest.len() >= n).then(|| rest.split_at(n))
}

/// A TimeInterval (5.3.2): nanoseconds scaled by 2^16, saturating.
pub fn time_interval(ns: i64) -> i64 {
    ns.saturating_mul(1 << 16)
}

/// The data field of DEFAULT_DATA_SET (IEEE 1588-2019 15.5.3.3.1,
/// Table 69).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultDs {
    /// TSC: defaultDS.twoStepFlag.
    pub two_step: bool,
    /// SO: defaultDS.slaveOnly.
    pub slave_only: bool,
    /// numberPorts.
    pub number_ports: u16,
    /// priority1.
    pub priority1: u8,
    /// clockQuality.clockClass.
    pub clock_class: u8,
    /// clockQuality.clockAccuracy.
    pub clock_accuracy: u8,
    /// clockQuality.offsetScaledLogVariance.
    pub variance: u16,
    /// priority2.
    pub priority2: u8,
    /// clockIdentity.
    pub identity: ClockIdentity,
    /// domainNumber.
    pub domain: u8,
}

impl DefaultDs {
    /// Length of the data field: 20 octets.
    pub const LEN: usize = 20;

    /// The data field.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0] = u8::from(self.two_step) | u8::from(self.slave_only) << 1;
        b[2..4].copy_from_slice(&self.number_ports.to_be_bytes());
        b[4] = self.priority1;
        b[5] = self.clock_class;
        b[6] = self.clock_accuracy;
        b[7..9].copy_from_slice(&self.variance.to_be_bytes());
        b[9] = self.priority2;
        b[10..18].copy_from_slice(&self.identity.0);
        b[18] = self.domain;
        b
    }

    /// Reads a data field; `None` if shorter than [`DefaultDs::LEN`].
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b = b.get(..Self::LEN)?;
        let mut identity = [0u8; 8];
        identity.copy_from_slice(&b[10..18]);
        Some(DefaultDs {
            two_step: b[0] & 1 != 0,
            slave_only: b[0] & 2 != 0,
            number_ports: u16::from_be_bytes([b[2], b[3]]),
            priority1: b[4],
            clock_class: b[5],
            clock_accuracy: b[6],
            variance: u16::from_be_bytes([b[7], b[8]]),
            priority2: b[9],
            identity: ClockIdentity(identity),
            domain: b[18],
        })
    }
}

/// The data field of CURRENT_DATA_SET (IEEE 1588-2019 15.5.3.4.1,
/// Table 84).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurrentDs {
    /// stepsRemoved.
    pub steps_removed: u16,
    /// offsetFromMaster, a TimeInterval (ns x 2^16; see [`time_interval`]).
    pub offset_from_master: i64,
    /// meanPathDelay (currentDS.meanDelay), a TimeInterval.
    pub mean_path_delay: i64,
}

impl CurrentDs {
    /// Length of the data field: 18 octets.
    pub const LEN: usize = 18;

    /// The data field.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0..2].copy_from_slice(&self.steps_removed.to_be_bytes());
        b[2..10].copy_from_slice(&self.offset_from_master.to_be_bytes());
        b[10..18].copy_from_slice(&self.mean_path_delay.to_be_bytes());
        b
    }

    /// Reads a data field; `None` if shorter than [`CurrentDs::LEN`].
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b = b.get(..Self::LEN)?;
        let i64_at = |at: usize| {
            let mut x = [0u8; 8];
            x.copy_from_slice(&b[at..at + 8]);
            i64::from_be_bytes(x)
        };
        Some(CurrentDs {
            steps_removed: u16::from_be_bytes([b[0], b[1]]),
            offset_from_master: i64_at(2),
            mean_path_delay: i64_at(10),
        })
    }
}

/// The data field of PARENT_DATA_SET (IEEE 1588-2019 15.5.3.5.1,
/// Table 85).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParentDs {
    /// parentPortIdentity.
    pub parent: PortIdentity,
    /// PS: parentStats.
    pub parent_stats: bool,
    /// observedParentOffsetScaledLogVariance (0xFFFF when not measured,
    /// 8.2.3.4).
    pub observed_variance: u16,
    /// observedParentClockPhaseChangeRate (0x7FFF_FFFF when not
    /// measured, 8.2.3.5).
    pub observed_rate: i32,
    /// grandmasterPriority1.
    pub grandmaster_priority1: u8,
    /// grandmasterClockQuality.clockClass.
    pub grandmaster_class: u8,
    /// grandmasterClockQuality.clockAccuracy.
    pub grandmaster_accuracy: u8,
    /// grandmasterClockQuality.offsetScaledLogVariance.
    pub grandmaster_variance: u16,
    /// grandmasterPriority2.
    pub grandmaster_priority2: u8,
    /// grandmasterIdentity.
    pub grandmaster: ClockIdentity,
}

impl ParentDs {
    /// Length of the data field: 32 octets.
    pub const LEN: usize = 32;

    /// The data field.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        self.parent.write(&mut b[0..10]);
        b[10] = u8::from(self.parent_stats);
        b[12..14].copy_from_slice(&self.observed_variance.to_be_bytes());
        b[14..18].copy_from_slice(&self.observed_rate.to_be_bytes());
        b[18] = self.grandmaster_priority1;
        b[19] = self.grandmaster_class;
        b[20] = self.grandmaster_accuracy;
        b[21..23].copy_from_slice(&self.grandmaster_variance.to_be_bytes());
        b[23] = self.grandmaster_priority2;
        b[24..32].copy_from_slice(&self.grandmaster.0);
        b
    }

    /// Reads a data field; `None` if shorter than [`ParentDs::LEN`].
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b = b.get(..Self::LEN)?;
        let mut grandmaster = [0u8; 8];
        grandmaster.copy_from_slice(&b[24..32]);
        Some(ParentDs {
            parent: PortIdentity::read(&b[0..10]),
            parent_stats: b[10] & 1 != 0,
            observed_variance: u16::from_be_bytes([b[12], b[13]]),
            observed_rate: i32::from_be_bytes([b[14], b[15], b[16], b[17]]),
            grandmaster_priority1: b[18],
            grandmaster_class: b[19],
            grandmaster_accuracy: b[20],
            grandmaster_variance: u16::from_be_bytes([b[21], b[22]]),
            grandmaster_priority2: b[23],
            grandmaster: ClockIdentity(grandmaster),
        })
    }
}

/// The data field of TIME_PROPERTIES_DATA_SET (IEEE 1588-2019
/// 15.5.3.6.1, Table 86).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimePropertiesDs {
    /// currentUtcOffset.
    pub utc_offset: i16,
    /// The flags octet: LI-61 bit 0, LI-59 bit 1, UTCV bit 2, PTP bit 3,
    /// TTRA bit 4, FTRA bit 5. The same bits as the second octet of an
    /// Announce's flagField, so `flagField & 0x3f` gives it.
    pub flags: u8,
    /// timeSource.
    pub time_source: u8,
}

impl TimePropertiesDs {
    /// Length of the data field: 4 octets.
    pub const LEN: usize = 4;

    /// The data field.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let [hi, lo] = self.utc_offset.to_be_bytes();
        [hi, lo, self.flags & 0x3f, self.time_source]
    }

    /// Reads a data field; `None` if shorter than [`TimePropertiesDs::LEN`].
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b = b.get(..Self::LEN)?;
        Some(TimePropertiesDs {
            utc_offset: i16::from_be_bytes([b[0], b[1]]),
            flags: b[2],
            time_source: b[3],
        })
    }
}

/// portState values (IEEE 1588-2019 8.2.15.3.1, Table 20).
pub mod port_state {
    /// INITIALIZING.
    pub const INITIALIZING: u8 = 1;
    /// FAULTY.
    pub const FAULTY: u8 = 2;
    /// DISABLED.
    pub const DISABLED: u8 = 3;
    /// LISTENING.
    pub const LISTENING: u8 = 4;
    /// PRE_MASTER.
    pub const PRE_MASTER: u8 = 5;
    /// MASTER.
    pub const MASTER: u8 = 6;
    /// PASSIVE.
    pub const PASSIVE: u8 = 7;
    /// UNCALIBRATED.
    pub const UNCALIBRATED: u8 = 8;
    /// SLAVE.
    pub const SLAVE: u8 = 9;
}

/// delayMechanism value for the delay request-response mechanism
/// (IEEE 1588-2019 8.2.15.4.4, Table 21).
pub const DELAY_MECHANISM_E2E: u8 = 0x01;
/// delayMechanism value for the peer-to-peer delay mechanism (Table 21).
pub const DELAY_MECHANISM_P2P: u8 = 0x02;

/// The data field of PORT_DATA_SET (IEEE 1588-2019 15.5.3.7.1, Table 90).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortDs {
    /// portIdentity.
    pub identity: PortIdentity,
    /// portState (see [`port_state`]).
    pub state: u8,
    /// logMinDelayReqInterval.
    pub log_min_delay_req_interval: i8,
    /// meanLinkDelay (peer delay), a TimeInterval; 0 with request-response.
    pub mean_link_delay: i64,
    /// logAnnounceInterval.
    pub log_announce_interval: i8,
    /// announceReceiptTimeout.
    pub announce_receipt_timeout: u8,
    /// logSyncInterval.
    pub log_sync_interval: i8,
    /// delayMechanism.
    pub delay_mechanism: u8,
    /// logMinPdelayReqInterval.
    pub log_min_pdelay_req_interval: i8,
    /// versionNumber (versionPTP, the low four bits).
    pub version: u8,
}

impl PortDs {
    /// Length of the data field: 26 octets.
    pub const LEN: usize = 26;

    /// The data field.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        self.identity.write(&mut b[0..10]);
        b[10] = self.state;
        b[11] = self.log_min_delay_req_interval as u8;
        b[12..20].copy_from_slice(&self.mean_link_delay.to_be_bytes());
        b[20] = self.log_announce_interval as u8;
        b[21] = self.announce_receipt_timeout;
        b[22] = self.log_sync_interval as u8;
        b[23] = self.delay_mechanism;
        b[24] = self.log_min_pdelay_req_interval as u8;
        b[25] = self.version & 0x0f;
        b
    }

    /// Reads a data field; `None` if shorter than [`PortDs::LEN`].
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b = b.get(..Self::LEN)?;
        let mut delay = [0u8; 8];
        delay.copy_from_slice(&b[12..20]);
        Some(PortDs {
            identity: PortIdentity::read(&b[0..10]),
            state: b[10],
            log_min_delay_req_interval: b[11] as i8,
            mean_link_delay: i64::from_be_bytes(delay),
            log_announce_interval: b[20] as i8,
            announce_receipt_timeout: b[21],
            log_sync_interval: b[22] as i8,
            delay_mechanism: b[23],
            log_min_pdelay_req_interval: b[24] as i8,
            version: b[25] & 0x0f,
        })
    }
}

/// clockType with the Ordinary Clock bit set (IEEE 1588-2019
/// 15.5.3.1.2.1, Table 61: octet 0, bit 7).
pub const CLOCK_TYPE_ORDINARY: u16 = 0x8000;

/// networkProtocol for UDP over IPv4 (IEEE 1588-2019 7.4.1, Table 3).
pub const NETWORK_PROTOCOL_UDP_IPV4: u16 = 0x0001;

/// The data field of CLOCK_DESCRIPTION (IEEE 1588-2019 15.5.3.1.2,
/// Table 60).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockDescription<'a> {
    /// clockType (see [`CLOCK_TYPE_ORDINARY`]).
    pub clock_type: u16,
    /// physicalLayerProtocol, at most 32 symbols.
    pub physical_layer_protocol: &'a str,
    /// physicalAddress (0 to 16 octets; longer is cut).
    pub physical_address: &'a [u8],
    /// protocolAddress: networkProtocol.
    pub network_protocol: u16,
    /// protocolAddress: addressField (1 to 16 octets; longer is cut).
    pub protocol_address: &'a [u8],
    /// manufacturerIdentity.
    pub manufacturer: [u8; 3],
    /// productDescription, at most 64 symbols.
    pub product_description: &'a str,
    /// revisionData, at most 32 symbols.
    pub revision: &'a str,
    /// userDescription, at most 128 symbols.
    pub user_description: &'a str,
    /// profileIdentifier.
    pub profile: [u8; 6],
}

impl ClockDescription<'_> {
    /// The data field, padded to an even length (15.5.3.1.2.11).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(128);
        b.extend_from_slice(&self.clock_type.to_be_bytes());
        push_text(&mut b, self.physical_layer_protocol, 32);
        let physical = &self.physical_address[..self.physical_address.len().min(16)];
        b.extend_from_slice(&(physical.len() as u16).to_be_bytes());
        b.extend_from_slice(physical);
        let protocol = &self.protocol_address[..self.protocol_address.len().min(16)];
        b.extend_from_slice(&self.network_protocol.to_be_bytes());
        b.extend_from_slice(&(protocol.len() as u16).to_be_bytes());
        b.extend_from_slice(protocol);
        b.extend_from_slice(&self.manufacturer);
        b.push(0);
        push_text(&mut b, self.product_description, 64);
        push_text(&mut b, self.revision, 32);
        push_text(&mut b, self.user_description, 128);
        b.extend_from_slice(&self.profile);
        if !b.len().is_multiple_of(2) {
            b.push(0);
        }
        b
    }
}

/// CLOCK_DESCRIPTION as read by [`parse_clock_description`]: its texts
/// and addresses as octets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockDescriptionRead<'a> {
    /// clockType.
    pub clock_type: u16,
    /// physicalLayerProtocol.
    pub physical_layer_protocol: &'a [u8],
    /// physicalAddress.
    pub physical_address: &'a [u8],
    /// protocolAddress.networkProtocol.
    pub network_protocol: u16,
    /// protocolAddress.addressField.
    pub protocol_address: &'a [u8],
    /// manufacturerIdentity.
    pub manufacturer: [u8; 3],
    /// productDescription.
    pub product_description: &'a [u8],
    /// revisionData.
    pub revision: &'a [u8],
    /// userDescription.
    pub user_description: &'a [u8],
    /// profileIdentifier.
    pub profile: [u8; 6],
}

/// Reads a CLOCK_DESCRIPTION data field; `None` if it is shorter than
/// its own lengths say.
pub fn parse_clock_description(b: &[u8]) -> Option<ClockDescriptionRead<'_>> {
    fn take(b: &[u8], n: usize) -> Option<(&[u8], &[u8])> {
        (b.len() >= n).then(|| b.split_at(n))
    }
    let (clock_type, b) = take(b, 2)?;
    let (physical_layer_protocol, b) = read_text(b)?;
    let (len, b) = take(b, 2)?;
    let (physical_address, b) = take(b, u16::from_be_bytes([len[0], len[1]]) as usize)?;
    let (protocol, b) = take(b, 4)?;
    let (protocol_address, b) = take(b, u16::from_be_bytes([protocol[2], protocol[3]]) as usize)?;
    let (manufacturer, b) = take(b, 4)?;
    let (product_description, b) = read_text(b)?;
    let (revision, b) = read_text(b)?;
    let (user_description, b) = read_text(b)?;
    let (profile, _) = take(b, 6)?;
    let mut profile_id = [0u8; 6];
    profile_id.copy_from_slice(profile);
    Some(ClockDescriptionRead {
        clock_type: u16::from_be_bytes([clock_type[0], clock_type[1]]),
        physical_layer_protocol,
        physical_address,
        network_protocol: u16::from_be_bytes([protocol[0], protocol[1]]),
        protocol_address,
        manufacturer: [manufacturer[0], manufacturer[1], manufacturer[2]],
        product_description,
        revision,
        user_description,
        profile: profile_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56]),
            port: 1,
        }
    }

    fn get(id: u16) -> Vec<u8> {
        write(&Management {
            header: Header {
                message_type: MANAGEMENT,
                domain: 0,
                flags: 0,
                correction: 0,
                source: source(),
                sequence_id: 7,
                log_interval: LOG_INTERVAL_NONE,
            },
            target: PortIdentity::ALL,
            starting_boundary_hops: 1,
            boundary_hops: 1,
            action: action::GET,
            tlv: Tlv::Management { id, data: &[] },
        })
        .unwrap()
    }

    /// IEEE 1588-2019 Table 56 and Table 58: a GET with no data is 54
    /// octets, its fields at the offsets the tables give.
    #[test]
    fn a_get_is_laid_out_as_tables_56_and_58() {
        let bytes = get(id::DEFAULT_DATA_SET);
        assert_eq!(bytes.len(), 54);
        assert_eq!(bytes[0] & 0x0f, 0x0d, "messageType 13.3.2.2");
        assert_eq!(u16::from_be_bytes([bytes[2], bytes[3]]), 54);
        assert_eq!(bytes[32], MANAGEMENT_CONTROL, "controlField, 2008 value");
        assert_eq!(bytes[33], 0x7f, "logMessageInterval 13.3.2.14");
        assert_eq!(&bytes[34..44], &[0xff; 10], "targetPortIdentity at 34");
        assert_eq!(bytes[44], 1, "startingBoundaryHops at 44");
        assert_eq!(bytes[45], 1, "boundaryHops at 45");
        assert_eq!(bytes[46], 0, "actionField GET at 46");
        assert_eq!(bytes[47], 0, "reserved at 47");
        assert_eq!(&bytes[48..50], &[0x00, 0x01], "tlvType MANAGEMENT");
        assert_eq!(&bytes[50..52], &[0x00, 0x02], "lengthField 2+N");
        assert_eq!(&bytes[52..54], &[0x20, 0x00], "managementId");
    }

    #[test]
    fn a_management_message_round_trips() {
        let bytes = get(id::CLOCK_DESCRIPTION);
        let m = parse(&bytes).unwrap();
        assert_eq!(m.target, PortIdentity::ALL);
        assert_eq!(m.action, action::GET);
        assert_eq!(m.header.sequence_id, 7);
        assert_eq!(
            m.tlv,
            Tlv::Management {
                id: id::CLOCK_DESCRIPTION,
                data: &[]
            }
        );
        assert_eq!(write(&m).unwrap(), bytes);
    }

    /// IEEE 1588-2019 15.5.4, Table 108: errorId, managementId, four
    /// reserved octets, then displayData; lengthField 8 + N + M.
    #[test]
    fn an_error_status_tlv_is_laid_out_as_table_108() {
        let request = get(id::PRIORITY1);
        let mut m = parse(&request).unwrap();
        m.action = action::RESPONSE;
        m.tlv = Tlv::Error {
            error: error::NOT_SUPPORTED,
            id: id::PRIORITY1,
            display: &[],
        };
        let bytes = write(&m).unwrap();
        assert_eq!(&bytes[48..50], &[0x00, 0x02]);
        assert_eq!(&bytes[50..52], &[0x00, 0x08]);
        assert_eq!(&bytes[52..54], &[0x00, 0x06]);
        assert_eq!(&bytes[54..56], &[0x20, 0x05]);
        assert_eq!(&bytes[56..60], &[0; 4]);
        assert_eq!(bytes.len(), 60);
        assert_eq!(parse(&bytes).unwrap(), m);
    }

    /// 5.3.8 and 15.5.2.2: a TLV's length is even; an odd data field is
    /// padded, and an odd lengthField is refused on reading.
    #[test]
    fn tlvs_are_even() {
        let request = get(id::PRIORITY1);
        let mut m = parse(&request).unwrap();
        m.tlv = Tlv::Management {
            id: id::PRIORITY1,
            data: &[128],
        };
        let bytes = write(&m).unwrap();
        assert_eq!(&bytes[50..52], &[0x00, 0x04]);
        assert_eq!(bytes.len(), 56);
        let mut odd = bytes.clone();
        odd[51] = 3;
        assert_eq!(parse(&odd), Err(ManagementError::BadTlv));
    }

    #[test]
    fn short_or_other_messages_are_refused() {
        let bytes = get(id::DEFAULT_DATA_SET);
        for n in 0..bytes.len() {
            let mut cut = bytes[..n].to_vec();
            if n >= 4 {
                cut[2..4].copy_from_slice(&(n as u16).to_be_bytes());
            }
            assert!(parse(&cut).is_err(), "{n}");
        }
        let mut overrun = bytes.clone();
        overrun[51] = 4;
        assert_eq!(
            parse(&overrun),
            Err(ManagementError::Ptp(PtpError::Truncated))
        );
        let mut sync = bytes;
        sync[0] = 0;
        assert_eq!(parse(&sync), Err(ManagementError::NotManagement));
    }

    /// An ST 2059-2 SM TLV (ORGANIZATION_EXTENSION) is read as another
    /// TLV, not as a management TLV whose managementId is 0x6897
    /// (ST 2059-2:2021 6.12, Note 1).
    #[test]
    fn an_organization_extension_tlv_is_other() {
        let request = get(0);
        let mut m = parse(&request).unwrap();
        m.action = action::COMMAND;
        let value = [0x68, 0x97, 0xe8, 0, 0, 1, 0, 0];
        m.tlv = Tlv::Other {
            tlv_type: tlv_type::ORGANIZATION_EXTENSION,
            value: &value,
        };
        let bytes = write(&m).unwrap();
        assert_eq!(parse(&bytes).unwrap().tlv, m.tlv);
    }

    /// Tables 69, 84, 85, 86 and 90: lengths and field offsets.
    #[test]
    fn data_sets_are_laid_out_as_their_tables() {
        let identity = ClockIdentity([1, 2, 3, 4, 5, 6, 7, 8]);
        let default = DefaultDs {
            two_step: true,
            slave_only: false,
            number_ports: 1,
            priority1: 250,
            clock_class: 248,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 128,
            identity,
            domain: 0,
        };
        let b = default.to_bytes();
        assert_eq!(b.len(), 20);
        assert_eq!(b[0], 0b01, "TSC bit 0, SO bit 1");
        assert_eq!(&b[2..4], &[0, 1]);
        assert_eq!(b[4], 250);
        assert_eq!(&b[5..9], &[248, 0xfe, 0xff, 0xff]);
        assert_eq!(b[9], 128);
        assert_eq!(&b[10..18], &identity.0);
        assert_eq!(DefaultDs::parse(&b), Some(default));

        let current = CurrentDs {
            steps_removed: 1,
            offset_from_master: time_interval(-1500),
            mean_path_delay: time_interval(20_000),
        };
        let b = current.to_bytes();
        assert_eq!(b.len(), 18);
        assert_eq!(&b[0..2], &[0, 1]);
        assert_eq!(&b[2..10], &(-1500i64 << 16).to_be_bytes());
        assert_eq!(CurrentDs::parse(&b), Some(current));

        let parent = ParentDs {
            parent: source(),
            parent_stats: false,
            observed_variance: 0xffff,
            observed_rate: 0x7fff_ffff,
            grandmaster_priority1: 128,
            grandmaster_class: 6,
            grandmaster_accuracy: 0x21,
            grandmaster_variance: 0x4e5d,
            grandmaster_priority2: 128,
            grandmaster: identity,
        };
        let b = parent.to_bytes();
        assert_eq!(b.len(), 32);
        assert_eq!(&b[14..18], &[0x7f, 0xff, 0xff, 0xff]);
        assert_eq!(b[18], 128);
        assert_eq!(&b[19..23], &[6, 0x21, 0x4e, 0x5d]);
        assert_eq!(&b[24..32], &identity.0);
        assert_eq!(ParentDs::parse(&b), Some(parent));

        let time = TimePropertiesDs {
            utc_offset: 37,
            flags: 0x0c,
            time_source: 0xa0,
        };
        assert_eq!(time.to_bytes(), [0, 37, 0x0c, 0xa0]);
        assert_eq!(TimePropertiesDs::parse(&time.to_bytes()), Some(time));

        let port = PortDs {
            identity: source(),
            state: port_state::SLAVE,
            log_min_delay_req_interval: 0,
            mean_link_delay: 0,
            log_announce_interval: 1,
            announce_receipt_timeout: 3,
            log_sync_interval: -3,
            delay_mechanism: DELAY_MECHANISM_E2E,
            log_min_pdelay_req_interval: 0,
            version: 2,
        };
        let b = port.to_bytes();
        assert_eq!(b.len(), 26);
        assert_eq!(b[10], 9);
        assert_eq!(b[20], 1);
        assert_eq!(b[21], 3);
        assert_eq!(b[22], 0xfd);
        assert_eq!(b[23], 1);
        assert_eq!(b[25], 2);
        assert_eq!(PortDs::parse(&b), Some(port));
    }

    /// Table 60: CLOCK_DESCRIPTION's fields in order, the profile
    /// identifier last before the pad; AES67-2023 A.2.1's identifier.
    #[test]
    fn a_clock_description_carries_the_profile_identifier() {
        let description = ClockDescription {
            clock_type: CLOCK_TYPE_ORDINARY,
            physical_layer_protocol: "IEEE 802.3",
            physical_address: &[0, 0x1d, 0xc1, 0x12, 0x34, 0x56],
            network_protocol: NETWORK_PROTOCOL_UDP_IPV4,
            protocol_address: &[192, 168, 1, 10],
            manufacturer: [0; 3],
            product_description: "Anyway Audio;Anyway Stream;",
            revision: ";;0.1.0",
            user_description: "",
            profile: AES67_PROFILE,
        };
        let b = description.to_bytes();
        assert_eq!(b.len() % 2, 0);
        assert_eq!(&b[0..2], &[0x80, 0x00]);
        assert_eq!(b[2] as usize, "IEEE 802.3".len());
        let read = parse_clock_description(&b).unwrap();
        assert_eq!(read.profile, [0x00, 0x0b, 0x5e, 0x00, 0x01, 0x00]);
        assert_eq!(read.physical_layer_protocol, b"IEEE 802.3");
        assert_eq!(read.physical_address, &[0, 0x1d, 0xc1, 0x12, 0x34, 0x56]);
        assert_eq!(read.network_protocol, 1);
        assert_eq!(read.protocol_address, &[192, 168, 1, 10]);
        assert_eq!(read.product_description, b"Anyway Audio;Anyway Stream;");
        assert_eq!(read.revision, b";;0.1.0");
        assert_eq!(read.user_description, b"");
        let at = b.len() - 6 - (b.len() - 2) % 2;
        assert_eq!(&b[at..at + 6], &AES67_PROFILE);
    }

    /// 5.3.9: a PTPText is cut on a symbol's boundary at its limit.
    #[test]
    fn text_is_cut_at_its_limit_on_a_symbol() {
        let mut b = Vec::new();
        push_text(&mut b, "aé€", 2);
        assert_eq!(b, [3, b'a', 0xc3, 0xa9]);
        let mut b = Vec::new();
        push_text(&mut b, &"x".repeat(300), 1000);
        assert_eq!(b[0], 255);
        assert_eq!(b.len(), 256);
    }
}
