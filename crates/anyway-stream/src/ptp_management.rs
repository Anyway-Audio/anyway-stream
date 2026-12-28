// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The answers an ordinary clock gives to PTP management messages
//! (IEEE 1588-2019 clause 15), which both profiles it runs under ask for
//! (AES67-2023 A.2.3; SMPTE ST 2059-2:2021 6.3), and through which both
//! identify themselves (CLOCK_DESCRIPTION's profileIdentifier; AES67 A.2.1,
//! ST 2059-2 6.1).
//!
//! Read-only, to the rules of the SMPTE ER 1009:2023 review (5.8, 5.9,
//! 5.14, 5.15; backlog F62):
//!
//! - A GET of NULL_PTP_MANAGEMENT, CLOCK_DESCRIPTION, DEFAULT_DATA_SET,
//!   CURRENT_DATA_SET, PARENT_DATA_SET, TIME_PROPERTIES_DATA_SET or
//!   PORT_DATA_SET is answered with the data (15.4.1.6, Table 57), and
//!   with nothing else.
//! - A SET or COMMAND of NULL_PTP_MANAGEMENT, which both allow and which
//!   changes nothing (IEEE 1588-2008 15.5.3.1.1, Table 40; 1588-2019
//!   15.5.3.1.1), is answered as a GET of it is: a RESPONSE (to the SET)
//!   or an ACKNOWLEDGE (to the COMMAND) with an empty NULL_PTP_MANAGEMENT
//!   TLV (15.4.1.6).
//! - Any other GET, and every other SET and COMMAND, is answered with a
//!   MANAGEMENT_ERROR_STATUS TLV, NOT_SUPPORTED (15.5.4): nothing can be
//!   changed through management. Answers to SET and COMMAND (NULL's
//!   among them) go at most once a second in all.
//! - A RESPONSE, an ACKNOWLEDGE, a reserved action, a message not
//!   addressed to this clock (Table 55) and a TLV that is not a MANAGEMENT
//!   TLV (a MANAGEMENT_ERROR_STATUS, or an ST 2059-2 SM TLV, which a
//!   follower should not answer, ST 2059-2:2021 6.10.1) get no answer at
//!   all, so two responders cannot answer each other in a loop.
//! - Answers are limited in rate ([`ManagementLimit`]), per source
//!   address and in all; one request costs at most one answer of a few
//!   hundred octets.
//! - [`crate::ptp_service::PtpService`] sends each answer by unicast to
//!   the address the request came from, never to the group, and drops it
//!   when that address is not known.
//! - Everything is counted ([`ManagementCounts`]).

use std::net::Ipv4Addr;

use anyway_stream_proto::ptp::management::{
    self, action, error, id, ClockDescription, CurrentDs, DefaultDs, Management, ParentDs, PortDs,
    TimePropertiesDs, Tlv,
};
use anyway_stream_proto::ptp::{Header, PortIdentity, MANAGEMENT};

use crate::ordinary_clock::{Bucket, ManagementCounts};

/// Answers a second to the requests of one source address, and at once.
const RATE_SOURCE: i64 = 8;
const BURST_SOURCE: i64 = 16;
/// Answers a second, in all, to SET and COMMAND (NOT_SUPPORTED, but for
/// NULL_PTP_MANAGEMENT's).
const RATE_REFUSALS: i64 = 1;
const BURST_REFUSALS: i64 = 1;
/// Answers a second in all, and at once: a management node polling every
/// data set of this clock (seven requests) eight times a second still has
/// room.
const RATE_ALL: i64 = 64;
const BURST_ALL: i64 = 128;
/// Source addresses whose rate is kept. Past this, one whose bucket is
/// full again gives way; with none, a new address is answered from the
/// shared total alone.
const SOURCES: usize = 16;

/// The rate management requests are answered at: [`RATE_ALL`] a second
/// in all, and [`RATE_SOURCE`] for each source address, when known; SET
/// and COMMAND at [`RATE_REFUSALS`] a second in all. Holds the counts.
#[derive(Debug)]
pub(crate) struct ManagementLimit {
    all: Option<Bucket>,
    refusals: Option<Bucket>,
    sources: Vec<(Ipv4Addr, Bucket)>,
    pub(crate) counts: ManagementCounts,
}

impl Default for ManagementLimit {
    fn default() -> Self {
        ManagementLimit {
            all: None,
            refusals: None,
            sources: Vec::with_capacity(SOURCES),
            counts: ManagementCounts::default(),
        }
    }
}

impl ManagementLimit {
    /// Whether a request from `source` at `now_ns` is answered; if so,
    /// its tokens are taken.
    pub(crate) fn admit(&mut self, source: Option<Ipv4Addr>, now_ns: i64) -> bool {
        let all = self
            .all
            .get_or_insert_with(|| Bucket::full(BURST_ALL, now_ns));
        if !all.ready(RATE_ALL, BURST_ALL, now_ns) {
            return false;
        }
        if let Some(address) = source {
            let index = match self.sources.iter().position(|(a, _)| *a == address) {
                Some(index) => Some(index),
                None if self.sources.len() < SOURCES => {
                    self.sources
                        .push((address, Bucket::full(BURST_SOURCE, now_ns)));
                    Some(self.sources.len() - 1)
                }
                None => {
                    let full = self
                        .sources
                        .iter()
                        .position(|(_, b)| b.full_at(RATE_SOURCE, BURST_SOURCE, now_ns));
                    if let Some(index) = full {
                        self.sources[index] = (address, Bucket::full(BURST_SOURCE, now_ns));
                    }
                    full
                }
            };
            if let Some(index) = index {
                let bucket = &mut self.sources[index].1;
                if !bucket.ready(RATE_SOURCE, BURST_SOURCE, now_ns) {
                    return false;
                }
                bucket.take();
            }
        }
        if let Some(all) = self.all.as_mut() {
            all.take();
        }
        true
    }

    /// Whether an answer to a SET or COMMAND (a refusal, but for
    /// NULL_PTP_MANAGEMENT's) may go at `now_ns`; if so, its token is
    /// taken.
    fn admit_refusal(&mut self, now_ns: i64) -> bool {
        let bucket = self
            .refusals
            .get_or_insert_with(|| Bucket::full(BURST_REFUSALS, now_ns));
        if bucket.ready(RATE_REFUSALS, BURST_REFUSALS, now_ns) {
            bucket.take();
            true
        } else {
            false
        }
    }
}

/// What this clock's data sets hold now, as its management answers give
/// them; made by the clock only when an answer is due.
#[derive(Debug, Clone)]
pub(crate) struct DataSets {
    pub(crate) default: DefaultDs,
    pub(crate) current: CurrentDs,
    pub(crate) parent: ParentDs,
    pub(crate) time_properties: TimePropertiesDs,
    pub(crate) port: PortDs,
    pub(crate) description: Description,
}

/// CLOCK_DESCRIPTION's contents, owned.
#[derive(Debug, Clone)]
pub(crate) struct Description {
    pub(crate) physical_address: Vec<u8>,
    pub(crate) protocol_address: Option<Ipv4Addr>,
    pub(crate) product_description: String,
    pub(crate) profile: [u8; 6],
}

impl Description {
    fn to_bytes(&self) -> Vec<u8> {
        let protocol = self.protocol_address.map(|a| a.octets());
        ClockDescription {
            clock_type: management::CLOCK_TYPE_ORDINARY,
            physical_layer_protocol: "IEEE 802.3",
            physical_address: &self.physical_address,
            network_protocol: management::NETWORK_PROTOCOL_UDP_IPV4,
            protocol_address: protocol.as_ref().map_or(&[0, 0, 0, 0][..], |o| &o[..]),
            // No OUI or CID is held (8.2.5.2 asks for one): zeros, as
            // the PICS says.
            manufacturer: [0; 3],
            product_description: &self.product_description,
            // HW;FW;SW (8.2.5.4): software only.
            revision: concat!(";;", env!("CARGO_PKG_VERSION")),
            user_description: "",
            profile: self.profile,
        }
        .to_bytes()
    }
}

/// The answer to the management message in `request`, if one is due, for
/// a clock whose port identity is `own`, made from `sets()` when the
/// request asks for data. The caller has checked the domain and
/// majorSdoId (IEEE 1588-2019 15.4.1.1, 7.1.2.1) and that the message is
/// not this clock's own. Writes IEEE 1588-2008's form; the caller sets the
/// minor version. Counts the request in `limit.counts`.
pub(crate) fn answer(
    request: &[u8],
    own: PortIdentity,
    limit: &mut ManagementLimit,
    source: Option<Ipv4Addr>,
    now_ns: i64,
    sets: impl FnOnce() -> DataSets,
) -> Option<Vec<u8>> {
    limit.counts.received += 1;
    let reply = answer_counted(request, own, limit, source, now_ns, sets);
    match reply {
        Some((_, true)) => limit.counts.answered += 1,
        Some((_, false)) => limit.counts.not_supported += 1,
        None => {}
    }
    reply.and_then(|(bytes, _)| bytes)
}

/// The answer to a question a program on this computer asks on a local
/// socket, for a clock whose port identity is `own`. Unlike [`answer`] it goes
/// by no domain (PipeWire 1.6 always asks in 0, whatever is followed), and by
/// no limit: whoever asks may wait for ever. The answer carries the domain
/// asked. GET only: everything else is refused as on the network.
///
/// `held`: whether the network card's clock is held to the leader. While it
/// is not, this clock names itself as its own parent, which is how a program
/// that reads the card knows that it follows nobody.
pub(crate) fn answer_here(
    request: &[u8],
    own: PortIdentity,
    held: bool,
    sets: impl FnOnce() -> DataSets,
) -> Option<Vec<u8>> {
    let sets = || {
        let mut sets = sets();
        if !held {
            let own_ds = sets.default;
            sets.current = CurrentDs {
                steps_removed: 0,
                offset_from_master: 0,
                mean_path_delay: 0,
            };
            sets.parent = ParentDs {
                parent: own,
                parent_stats: false,
                observed_variance: 0xffff,
                observed_rate: 0x7fff_ffff,
                grandmaster_priority1: own_ds.priority1,
                grandmaster_class: own_ds.clock_class,
                grandmaster_accuracy: own_ds.clock_accuracy,
                grandmaster_variance: own_ds.variance,
                grandmaster_priority2: own_ds.priority2,
                grandmaster: own.clock,
            };
        }
        sets
    };
    // One question, one limit: never a silent refusal.
    let mut unlimited = ManagementLimit::default();
    answer(request, own, &mut unlimited, None, 0, sets)
}

/// [`answer`]'s work: the answer (if writing it worked), and whether it
/// gives data rather than NOT_SUPPORTED; `None` (counted ignored or rate
/// limited) when none is due.
fn answer_counted(
    request: &[u8],
    own: PortIdentity,
    limit: &mut ManagementLimit,
    source: Option<Ipv4Addr>,
    now_ns: i64,
    sets: impl FnOnce() -> DataSets,
) -> Option<(Option<Vec<u8>>, bool)> {
    let Some((m, reply_action, asked)) = request_to_answer(request, own) else {
        limit.counts.ignored += 1;
        return None;
    };
    let admitted =
        limit.admit(source, now_ns) && (m.action == action::GET || limit.admit_refusal(now_ns));
    if !admitted {
        limit.counts.rate_limited += 1;
        return None;
    }
    let data: Option<Vec<u8>> = match (m.action, asked) {
        // IEEE 1588-2008 15.5.3.1.1, Table 40 (2019 15.5.3.1.1): GET, SET
        // and COMMAND are all allowed; nothing changes, and the answer
        // (RESPONSE or ACKNOWLEDGE, from `request_to_answer`) carries the
        // empty TLV.
        (_, id::NULL_PTP_MANAGEMENT) => Some(Vec::new()),
        (action::GET, id::CLOCK_DESCRIPTION) => Some(sets().description.to_bytes()),
        (action::GET, id::DEFAULT_DATA_SET) => Some(sets().default.to_bytes().to_vec()),
        (action::GET, id::CURRENT_DATA_SET) => Some(sets().current.to_bytes().to_vec()),
        (action::GET, id::PARENT_DATA_SET) => Some(sets().parent.to_bytes().to_vec()),
        (action::GET, id::TIME_PROPERTIES_DATA_SET) => {
            Some(sets().time_properties.to_bytes().to_vec())
        }
        (action::GET, id::PORT_DATA_SET) => Some(sets().port.to_bytes().to_vec()),
        _ => None,
    };
    let tlv = match &data {
        Some(data) => Tlv::Management { id: asked, data },
        None => Tlv::Error {
            error: error::NOT_SUPPORTED,
            id: asked,
            display: &[],
        },
    };
    let supported = data.is_some();
    // 15.4.1.4 and 15.4.1.5: both hop fields are the request's
    // startingBoundaryHops less its boundaryHops.
    let hops = m.starting_boundary_hops.wrapping_sub(m.boundary_hops);
    let bytes = management::write(&Management {
        header: Header {
            message_type: MANAGEMENT,
            domain: m.header.domain,
            flags: 0,
            correction: 0,
            source: own,
            // 15.4.1.2: a RESPONSE or ACKNOWLEDGE carries the request's.
            sequence_id: m.header.sequence_id,
            log_interval: management::LOG_INTERVAL_NONE,
        },
        // 15.4.1.3: the requester's port identity.
        target: m.header.source,
        starting_boundary_hops: hops,
        boundary_hops: hops,
        action: reply_action,
        tlv,
    });
    Some((bytes, supported))
}

/// A request this clock answers, with the action of its answer and the
/// managementId asked: a GET, SET or COMMAND carrying a MANAGEMENT TLV,
/// addressed to this clock (Table 55: this clock's identity or all ones,
/// and this port's number or all ones). Anything else, answers and
/// errors among them, is `None`.
fn request_to_answer(request: &[u8], own: PortIdentity) -> Option<(Management<'_>, u8, u16)> {
    let m = management::parse(request).ok()?;
    let reply_action = match m.action {
        action::GET | action::SET => action::RESPONSE,
        action::COMMAND => action::ACKNOWLEDGE,
        _ => return None,
    };
    let Tlv::Management { id: asked, .. } = m.tlv else {
        return None;
    };
    let clock_matches = m.target.clock == own.clock || m.target.clock == PortIdentity::ALL.clock;
    let port_matches = m.target.port == own.port || m.target.port == PortIdentity::ALL.port;
    if !(clock_matches && port_matches) {
        return None;
    }
    Some((m, reply_action, asked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream_proto::ptp::management::{port_state, AES67_PROFILE};
    use anyway_stream_proto::ptp::ClockIdentity;

    const OWN: PortIdentity = PortIdentity {
        clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 1]),
        port: 1,
    };
    const PMC: PortIdentity = PortIdentity {
        clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 9]),
        port: 7,
    };

    fn sets() -> DataSets {
        DataSets {
            default: DefaultDs {
                two_step: true,
                slave_only: false,
                number_ports: 1,
                priority1: 250,
                clock_class: 248,
                clock_accuracy: 0xfe,
                variance: 0xffff,
                priority2: 128,
                identity: OWN.clock,
                domain: 0,
            },
            current: CurrentDs {
                steps_removed: 0,
                offset_from_master: 0,
                mean_path_delay: 0,
            },
            parent: ParentDs {
                parent: OWN,
                parent_stats: false,
                observed_variance: 0xffff,
                observed_rate: 0x7fff_ffff,
                grandmaster_priority1: 250,
                grandmaster_class: 248,
                grandmaster_accuracy: 0xfe,
                grandmaster_variance: 0xffff,
                grandmaster_priority2: 128,
                grandmaster: OWN.clock,
            },
            time_properties: TimePropertiesDs {
                utc_offset: 37,
                flags: 0x08,
                time_source: 0xa0,
            },
            port: PortDs {
                identity: OWN,
                state: port_state::MASTER,
                log_min_delay_req_interval: 0,
                mean_link_delay: 0,
                log_announce_interval: 0,
                announce_receipt_timeout: 4,
                log_sync_interval: -3,
                delay_mechanism: management::DELAY_MECHANISM_E2E,
                log_min_pdelay_req_interval: 0,
                version: 2,
            },
            description: Description {
                physical_address: vec![0, 0x1d, 0xc1, 1, 2, 3],
                protocol_address: Some(Ipv4Addr::new(192, 0, 2, 10)),
                product_description: "Anyway Audio;Anyway Stream;".into(),
                profile: AES67_PROFILE,
            },
        }
    }

    fn request(action: u8, asked: u16, target: PortIdentity, hops: (u8, u8)) -> Vec<u8> {
        management::write(&Management {
            header: Header {
                message_type: MANAGEMENT,
                domain: 0,
                flags: 0,
                correction: 0,
                source: PMC,
                sequence_id: 0x1234,
                log_interval: management::LOG_INTERVAL_NONE,
            },
            target,
            starting_boundary_hops: hops.0,
            boundary_hops: hops.1,
            action,
            tlv: Tlv::Management {
                id: asked,
                data: &[],
            },
        })
        .unwrap()
    }

    fn ask(bytes: &[u8]) -> Option<Vec<u8>> {
        answer(bytes, OWN, &mut ManagementLimit::default(), None, 0, sets)
    }

    fn data_of(reply: &[u8], want: u16) -> Vec<u8> {
        let m = management::parse(reply).unwrap();
        match m.tlv {
            Tlv::Management { id, data } => {
                assert_eq!(id, want);
                data.to_vec()
            }
            other => panic!("{other:?}"),
        }
    }

    /// IEEE 1588-2019 15.4.1.2 to 15.4.1.6: a RESPONSE carries the
    /// request's sequenceId, targets the requester, has both hop fields
    /// at starting less remaining, and the requested managementId.
    #[test]
    fn a_get_is_answered_with_a_response_addressed_to_the_requester() {
        let reply = ask(&request(
            action::GET,
            id::DEFAULT_DATA_SET,
            PortIdentity::ALL,
            (3, 1),
        ))
        .unwrap();
        let m = management::parse(&reply).unwrap();
        assert_eq!(m.action, action::RESPONSE);
        assert_eq!(m.header.sequence_id, 0x1234);
        assert_eq!(m.header.source, OWN);
        assert_eq!(m.target, PMC);
        assert_eq!((m.starting_boundary_hops, m.boundary_hops), (2, 2));
        assert_eq!(m.header.log_interval, 0x7f);
        let ds = DefaultDs::parse(&data_of(&reply, id::DEFAULT_DATA_SET)).unwrap();
        assert_eq!(ds, sets().default);
    }

    /// On the local socket: every domain, as often as asked, and the leader
    /// is named only while the card's clock is held to it.
    #[test]
    fn a_program_here_is_always_answered_and_told_a_leader_only_while_held() {
        let leader = PortIdentity {
            clock: ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, 5]),
            port: 1,
        };
        let following = || {
            let mut sets = sets();
            sets.parent.parent = leader;
            sets.parent.grandmaster = leader.clock;
            sets.parent.grandmaster_priority1 = 1;
            sets
        };
        for domain in [0, 127] {
            for held in [true, false] {
                let mut asked =
                    request(action::GET, id::PARENT_DATA_SET, PortIdentity::ALL, (1, 0));
                asked[4] = domain;
                for _ in 0..100 {
                    let reply = answer_here(&asked, OWN, held, following).expect("an answer");
                    let m = management::parse(&reply).unwrap();
                    assert_eq!(m.header.domain, domain);
                    assert_eq!(m.header.source, OWN);
                    let parent = ParentDs::parse(&data_of(&reply, id::PARENT_DATA_SET)).unwrap();
                    let of = if held { leader } else { OWN };
                    assert_eq!((parent.parent, parent.grandmaster), (of, of.clock));
                    assert_eq!(parent.grandmaster_priority1, if held { 1 } else { 250 });
                }
            }
        }
        // Nothing can be changed, and that is said each time.
        let set = request(action::SET, id::PRIORITY1, PortIdentity::ALL, (0, 0));
        for _ in 0..10 {
            let reply = answer_here(&set, OWN, true, following).expect("a refusal");
            let m = management::parse(&reply).unwrap();
            assert!(matches!(m.tlv, Tlv::Error { .. }));
        }
        assert_eq!(answer_here(&[0; 3], OWN, true, following), None);
    }

    /// 15.5.3.3.1, 15.5.3.4.1, 15.5.3.5.1, 15.5.3.6.1, 15.5.3.7.1 and
    /// 15.5.3.1.2: each data set asked for comes back whole.
    #[test]
    fn every_data_set_and_the_clock_description_are_answered() {
        let get = |asked| {
            let reply = ask(&request(action::GET, asked, PortIdentity::ALL, (0, 0))).unwrap();
            data_of(&reply, asked)
        };
        let s = sets();
        assert_eq!(get(id::DEFAULT_DATA_SET), s.default.to_bytes());
        assert_eq!(get(id::CURRENT_DATA_SET), s.current.to_bytes());
        assert_eq!(get(id::PARENT_DATA_SET), s.parent.to_bytes());
        assert_eq!(
            get(id::TIME_PROPERTIES_DATA_SET),
            s.time_properties.to_bytes()
        );
        assert_eq!(get(id::PORT_DATA_SET), s.port.to_bytes());
        let description = get(id::CLOCK_DESCRIPTION);
        let read = management::parse_clock_description(&description).unwrap();
        // AES67-2023 A.2.1: the media profile's identifier.
        assert_eq!(read.profile, AES67_PROFILE);
        assert_eq!(read.clock_type, management::CLOCK_TYPE_ORDINARY);
        assert_eq!(read.protocol_address, &[192, 0, 2, 10]);
        assert!(read.revision.starts_with(b";;0."));
        // 15.5.3.1.1: NULL_PTP_MANAGEMENT answers with no data.
        assert_eq!(get(id::NULL_PTP_MANAGEMENT), Vec::<u8>::new());
    }

    /// 15.4.1.6 and 15.5.4: every SET and COMMAND (nothing is writable
    /// over PTP; SMPTE ER 1009:2023 5.14, 5.15), and a GET of anything
    /// else, are answered NOT_SUPPORTED, by RESPONSE or ACKNOWLEDGE as
    /// the action asks.
    #[test]
    fn anything_else_is_not_supported() {
        for (asked_action, asked, reply_action) in [
            (action::SET, id::PRIORITY1, action::RESPONSE),
            (action::SET, id::DEFAULT_DATA_SET, action::RESPONSE),
            (action::GET, id::PRIORITY1, action::RESPONSE),
            (action::GET, id::USER_DESCRIPTION, action::RESPONSE),
            (action::GET, 0x3fff, action::RESPONSE),
            (action::GET, 0xc000, action::RESPONSE),
            (action::COMMAND, 0x0005, action::ACKNOWLEDGE),
            (action::COMMAND, id::CLOCK_DESCRIPTION, action::ACKNOWLEDGE),
        ] {
            let reply = ask(&request(asked_action, asked, PortIdentity::ALL, (0, 0))).unwrap();
            let m = management::parse(&reply).unwrap();
            assert_eq!(m.action, reply_action, "{asked_action} {asked:#x}");
            assert_eq!(
                m.tlv,
                Tlv::Error {
                    error: error::NOT_SUPPORTED,
                    id: asked,
                    display: &[]
                }
            );
        }
    }

    /// IEEE 1588-2008 15.5.3.1.1, Table 40 and 15.4.1.6, Table 38 (2019
    /// 15.5.3.1.1, 15.4.1.6; backlog F68): NULL_PTP_MANAGEMENT may be SET
    /// and COMMANDed as well as got. A SET is answered by a RESPONSE, a
    /// COMMAND by an ACKNOWLEDGE, each with the request's sequenceId, the
    /// requester as target and an empty NULL_PTP_MANAGEMENT TLV, never an
    /// error; and counted answered. Nothing changes: a GET of the default
    /// data set reads the same after.
    #[test]
    fn null_management_set_and_command_are_answered_not_refused() {
        let mut limit = ManagementLimit::default();
        let before = answer(
            &request(action::GET, id::DEFAULT_DATA_SET, PortIdentity::ALL, (0, 0)),
            OWN,
            &mut limit,
            None,
            0,
            sets,
        )
        .unwrap();
        for (n, (asked_action, reply_action)) in [
            (action::GET, action::RESPONSE),
            (action::SET, action::RESPONSE),
            (action::COMMAND, action::ACKNOWLEDGE),
        ]
        .into_iter()
        .enumerate()
        {
            // A second apart: SET and COMMAND answers go once a second.
            let now = n as i64 * 1_000_000_000;
            let bytes = request(asked_action, id::NULL_PTP_MANAGEMENT, OWN, (2, 2));
            let reply = answer(&bytes, OWN, &mut limit, None, now, sets)
                .unwrap_or_else(|| panic!("{asked_action} unanswered"));
            let m = management::parse(&reply).unwrap();
            assert_eq!(m.action, reply_action, "{asked_action}");
            assert_eq!(m.header.sequence_id, 0x1234);
            assert_eq!(m.target, PMC);
            assert_eq!(
                m.tlv,
                Tlv::Management {
                    id: id::NULL_PTP_MANAGEMENT,
                    data: &[]
                },
                "{asked_action}"
            );
        }
        assert_eq!(limit.counts.answered, 4);
        assert_eq!(limit.counts.not_supported, 0);
        let after = answer(
            &request(action::GET, id::DEFAULT_DATA_SET, PortIdentity::ALL, (0, 0)),
            OWN,
            &mut limit,
            None,
            3_000_000_000,
            sets,
        )
        .unwrap();
        assert_eq!(
            data_of(&before, id::DEFAULT_DATA_SET),
            data_of(&after, id::DEFAULT_DATA_SET)
        );
    }

    /// SMPTE ER 1009:2023 5.8, 5.9 (backlog F62): refusals of SET and
    /// COMMAND go at most once a second in all, whoever asks; GETs are
    /// not held back by them.
    #[test]
    fn refusals_of_set_and_command_go_once_a_second() {
        let set = request(action::SET, id::PRIORITY1, PortIdentity::ALL, (0, 0));
        let get = request(action::GET, id::DEFAULT_DATA_SET, PortIdentity::ALL, (0, 0));
        let mut limit = ManagementLimit::default();
        let refused = (0..10u32)
            .filter(|n| {
                let from = Some(Ipv4Addr::from(0xc000_0200 + n));
                answer(&set, OWN, &mut limit, from, 0, sets).is_some()
            })
            .count();
        assert_eq!(refused, 1);
        assert!(answer(&get, OWN, &mut limit, None, 0, sets).is_some());
        assert!(answer(&set, OWN, &mut limit, None, 999_999_999, sets).is_none());
        assert!(answer(&set, OWN, &mut limit, None, 1_000_000_000, sets).is_some());
    }

    /// SMPTE ER 1009:2023 5.8, 5.9 (backlog F62): each management message
    /// heard is counted once, by what became of it.
    #[test]
    fn every_message_is_counted_by_what_became_of_it() {
        let mut limit = ManagementLimit::default();
        let mut send = |bytes: &[u8], now| answer(bytes, OWN, &mut limit, None, now, sets);
        send(
            &request(action::GET, id::DEFAULT_DATA_SET, PortIdentity::ALL, (0, 0)),
            0,
        );
        send(
            &request(action::GET, id::PRIORITY1, PortIdentity::ALL, (0, 0)),
            0,
        );
        send(
            &request(action::SET, id::PRIORITY1, PortIdentity::ALL, (0, 0)),
            0,
        );
        send(
            &request(action::SET, id::PRIORITY1, PortIdentity::ALL, (0, 0)),
            0,
        );
        send(
            &request(
                action::RESPONSE,
                id::DEFAULT_DATA_SET,
                PortIdentity::ALL,
                (0, 0),
            ),
            0,
        );
        send(&[0u8; 3], 0);
        assert_eq!(
            limit.counts,
            ManagementCounts {
                received: 6,
                answered: 1,
                not_supported: 2,
                ignored: 2,
                rate_limited: 1,
            }
        );
    }

    /// Table 55: this clock's identity or all ones, this port or all
    /// ones; anything else is ignored. 15.4.1.6: RESPONSE, ACKNOWLEDGE and
    /// reserved actions are not answered.
    #[test]
    fn only_requests_addressed_here_are_answered() {
        let asked = id::DEFAULT_DATA_SET;
        for (target, answered) in [
            (PortIdentity::ALL, true),
            (OWN, true),
            (
                PortIdentity {
                    clock: OWN.clock,
                    port: 0xffff,
                },
                true,
            ),
            (
                PortIdentity {
                    clock: PortIdentity::ALL.clock,
                    port: 1,
                },
                true,
            ),
            (
                PortIdentity {
                    clock: OWN.clock,
                    port: 2,
                },
                false,
            ),
            (PMC, false),
        ] {
            let reply = ask(&request(action::GET, asked, target, (0, 0)));
            assert_eq!(reply.is_some(), answered, "{target:?}");
        }
        for not_a_request in [action::RESPONSE, action::ACKNOWLEDGE, 5, 15] {
            assert_eq!(
                ask(&request(not_a_request, asked, PortIdentity::ALL, (0, 0))),
                None
            );
        }
    }

    /// ST 2059-2:2021 6.10.1: a follower should not reply to an SM TLV
    /// (ORGANIZATION_EXTENSION in a management COMMAND); nor is an error
    /// status TLV answered.
    #[test]
    fn an_sm_tlv_or_an_error_status_gets_no_answer() {
        let command = request(action::COMMAND, 0, PortIdentity::ALL, (0, 0));
        let mut m = management::parse(&command).unwrap();
        let value = [0x68, 0x97, 0xe8, 0, 0, 1, 0, 0];
        m.tlv = Tlv::Other {
            tlv_type: management::tlv_type::ORGANIZATION_EXTENSION,
            value: &value,
        };
        assert_eq!(ask(&management::write(&m).unwrap()), None);
        m.tlv = Tlv::Error {
            error: error::NOT_SUPPORTED,
            id: 0,
            display: &[],
        };
        assert_eq!(ask(&management::write(&m).unwrap()), None);
    }

    #[test]
    fn answers_are_limited_in_rate_per_source_and_in_all() {
        let bytes = request(action::GET, id::DEFAULT_DATA_SET, PortIdentity::ALL, (0, 0));
        let mut limit = ManagementLimit::default();
        let one = Some(Ipv4Addr::new(192, 0, 2, 1));
        let answered = (0..100)
            .filter(|_| answer(&bytes, OWN, &mut limit, one, 0, sets).is_some())
            .count();
        assert_eq!(answered as i64, BURST_SOURCE);
        // A second later, the address has its rate again.
        let answered = (0..100)
            .filter(|_| answer(&bytes, OWN, &mut limit, one, 1_000_000_000, sets).is_some())
            .count();
        assert_eq!(answered as i64, RATE_SOURCE);
        // Many addresses at once share the total.
        let mut limit = ManagementLimit::default();
        let answered = (0..1000u32)
            .filter(|n| {
                let from = Some(Ipv4Addr::from(0xc000_0200 + n));
                answer(&bytes, OWN, &mut limit, from, 0, sets).is_some()
            })
            .count();
        assert_eq!(answered as i64, BURST_ALL);
        assert_eq!(limit.counts.rate_limited, 1000 - BURST_ALL as u64);
        assert!(limit.sources.len() <= SOURCES);
    }

    #[test]
    fn requests_that_are_not_read_get_no_answer() {
        let bytes = request(action::GET, id::DEFAULT_DATA_SET, PortIdentity::ALL, (0, 0));
        for n in 0..bytes.len() {
            assert_eq!(ask(&bytes[..n]), None, "{n}");
        }
        // A whole message whose TLV length (octets 50-51) says more, or an
        // odd number, than it holds (IEEE 1588-2019 14.1.1; 15.5.2.1).
        for length in [3u16, 4, 0x00ff, 0xfffe, 0xffff] {
            let mut hostile = bytes.clone();
            hostile[50..52].copy_from_slice(&length.to_be_bytes());
            assert_eq!(ask(&hostile), None, "{length:#x}");
        }
    }
}
