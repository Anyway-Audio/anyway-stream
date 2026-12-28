// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway ptp query`: a PTP management node that only reads (IEEE
//! 1588-2019 clause 15; 1588-2008 clause 15). It sends a GET for each data
//! set asked, to the PTP group or to one address, and prints every
//! RESPONSE heard within the timeout, grouped by the clock that sent it.
//!
//! - GET only (15.4.1.6, Table 57): never SET or COMMAND.
//! - Sent from a port the system chooses, never 320, and never 0: an
//!   answer by unicast comes back to the request's source port (1588-2019
//!   C.2; 1588-2008 D.2). An answer may also go to the group (1588-2019
//!   15.2), as linuxptp's ptp4l 4.4 was seen to send it even to a unicast
//!   GET, so the query also listens on the group's port when it can be
//!   had (it needs the privilege to bind port 320).
//! - Sent as PTP 2.0 (1588-2008), which clocks of both editions read.
//! - An answer is taken when it is a RESPONSE, in the domain asked, to one
//!   of the sequenceIds sent (15.4.1.2), addressed to this node's port
//!   identity (15.4.1.3).

use std::fmt::Write as _;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

use anyway_stream::net;
use anyway_stream::proto::ptp::management::{
    self, action, id, parse_clock_description, CurrentDs, DefaultDs, Management, ParentDs, PortDs,
    TimePropertiesDs, Tlv,
};
use anyway_stream::proto::ptp::{self, ClockIdentity, Header, PortIdentity, MANAGEMENT};
use anyway_stream::proto::text::shown;
use clap::ValueEnum;

use crate::doctor::report::json_string;

/// The data sets `anyway ptp query` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum DataSet {
    /// DEFAULT_DATA_SET
    #[value(alias = "DEFAULT_DATA_SET")]
    Default,
    /// CURRENT_DATA_SET
    #[value(alias = "CURRENT_DATA_SET")]
    Current,
    /// PARENT_DATA_SET
    #[value(alias = "PARENT_DATA_SET")]
    Parent,
    /// TIME_PROPERTIES_DATA_SET
    #[value(alias = "TIME_PROPERTIES_DATA_SET")]
    TimeProperties,
    /// PORT_DATA_SET
    #[value(alias = "PORT_DATA_SET")]
    Port,
    /// CLOCK_DESCRIPTION
    #[value(alias = "CLOCK_DESCRIPTION")]
    ClockDescription,
    /// All of the above
    All,
}

/// The managementIds of [`DataSet::All`], in the order asked and shown.
const ALL: [u16; 6] = [
    id::CLOCK_DESCRIPTION,
    id::DEFAULT_DATA_SET,
    id::CURRENT_DATA_SET,
    id::PARENT_DATA_SET,
    id::TIME_PROPERTIES_DATA_SET,
    id::PORT_DATA_SET,
];

/// The managementIds to ask for `asked`, each once, in [`ALL`]'s order.
pub(crate) fn ids(asked: &[DataSet]) -> Vec<u16> {
    let one = |set: DataSet| match set {
        DataSet::Default => id::DEFAULT_DATA_SET,
        DataSet::Current => id::CURRENT_DATA_SET,
        DataSet::Parent => id::PARENT_DATA_SET,
        DataSet::TimeProperties => id::TIME_PROPERTIES_DATA_SET,
        DataSet::Port => id::PORT_DATA_SET,
        DataSet::ClockDescription | DataSet::All => id::CLOCK_DESCRIPTION,
    };
    ALL.into_iter()
        .filter(|&want| {
            asked.is_empty()
                || asked
                    .iter()
                    .any(|&set| set == DataSet::All || one(set) == want)
        })
        .collect()
}

/// Where `--to` points: an address, or address:port; the PTP group and
/// the general port without it.
pub(crate) fn target(to: Option<&str>) -> Result<SocketAddrV4, String> {
    let Some(text) = to else {
        return Ok(SocketAddrV4::new(ptp::MULTICAST, ptp::GENERAL_PORT));
    };
    text.parse::<SocketAddrV4>()
        .or_else(|_| {
            text.parse::<Ipv4Addr>()
                .map(|ip| SocketAddrV4::new(ip, ptp::GENERAL_PORT))
        })
        .map_err(|_| format!("--to takes an IPv4 address, or address:port, not {text:?}"))
}

/// One query.
pub(crate) struct Query {
    /// The interface to send from, and to join the group on.
    pub(crate) interface: Ipv4Addr,
    /// Where the GETs go.
    pub(crate) to: SocketAddrV4,
    /// The domain asked (15.4.1.1).
    pub(crate) domain: u8,
    /// The managementIds asked, one GET each.
    pub(crate) ids: Vec<u16>,
    /// How long to wait for answers after the last GET.
    pub(crate) timeout: Duration,
    /// The group and port answers may also come to, listened on as well
    /// when it can be: [`GROUP`] from the command, none in tests.
    pub(crate) group: Option<SocketAddrV4>,
}

/// Where a clock may send its answers instead of to the asker's port:
/// the PTP group, on the general port (1588-2019 15.2, C.3).
pub(crate) const GROUP: SocketAddrV4 = SocketAddrV4::new(ptp::MULTICAST, ptp::GENERAL_PORT);

/// What an answer carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Body {
    /// A MANAGEMENT TLV's data field.
    Data(Vec<u8>),
    /// A MANAGEMENT_ERROR_STATUS TLV (15.5.4).
    Error {
        /// managementErrorId.
        error: u16,
        /// displayData, as text.
        display: String,
    },
}

/// One answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    /// The managementId answered.
    pub(crate) id: u16,
    /// Its TLV.
    pub(crate) body: Body,
}

/// The answers of one PTP Port of a clock, in the order asked. A GET to
/// all ports is answered once for each port (Table 55, Note 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortReplies {
    /// sourcePortIdentity.portNumber of its answers.
    pub(crate) port: u16,
    /// Its answers.
    pub(crate) replies: Vec<Reply>,
}

/// A clock that answered: its answers, port by port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Responder {
    /// The address and port its first answer came from.
    pub(crate) from: SocketAddr,
    /// sourcePortIdentity.clockIdentity of its answers.
    pub(crate) clock: ClockIdentity,
    /// versionPTP of its first answer: (major, minor).
    pub(crate) version: (u8, u8),
    /// Its ports, in the order first heard.
    pub(crate) ports: Vec<PortReplies>,
}

/// What a query heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// Where the GETs went.
    pub(crate) to: SocketAddrV4,
    /// The domain asked.
    pub(crate) domain: u8,
    /// The managementIds asked.
    pub(crate) asked: Vec<u16>,
    /// The UDP port the GETs were sent from.
    pub(crate) source_port: u16,
    /// Why the group's port was not listened on as well, if it was not.
    pub(crate) group_note: Option<String>,
    /// The clocks that answered, in the order first heard.
    pub(crate) responders: Vec<Responder>,
}

/// A port identity made up for this run: an ELI on the Administrator CID
/// 3A-A3-F8 (IEEE 1588-2019 7.5.2.2.1, IEEE 802-2024), its 40 bits from
/// the time and the process number, port 1.
fn own_identity() -> PortIdentity {
    use anyway_stream::conformance::identity::{from_random, AdministratorCid};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mixed = (nanos ^ std::process::id().rotate_left(16)).to_be_bytes();
    let pid = std::process::id().to_be_bytes();
    let id = from_random(
        AdministratorCid::Cid3aa3f8,
        [pid[3], mixed[0], mixed[1], mixed[2], mixed[3]],
    );
    PortIdentity {
        clock: ClockIdentity(id.0),
        port: 1,
    }
}

/// A GET of `asked` (Tables 56 and 58), at PTP 2.0.
fn get(me: PortIdentity, domain: u8, unicast: bool, sequence_id: u16, asked: u16) -> Vec<u8> {
    management::write(&Management {
        header: Header {
            message_type: MANAGEMENT,
            domain,
            // unicastFlag (13.3.2.8, Table 37: octet 0, bit 2).
            flags: if unicast { 0x0400 } else { 0 },
            correction: 0,
            source: me,
            sequence_id,
            log_interval: management::LOG_INTERVAL_NONE,
        },
        target: PortIdentity::ALL,
        // No Boundary Clock passes it on (15.3.3 b).
        starting_boundary_hops: 0,
        boundary_hops: 0,
        action: action::GET,
        tlv: Tlv::Management {
            id: asked,
            data: &[],
        },
    })
    .expect("a GET with no data is 54 octets")
}

/// A PTPText (5.3.9) at the start of `b`, as shown text.
fn text(b: &[u8]) -> String {
    let n = b.first().map_or(0, |&n| n as usize);
    let body = b.get(1..1 + n).unwrap_or(b.get(1..).unwrap_or(&[]));
    shown(&String::from_utf8_lossy(body)).to_string()
}

/// Takes `bytes` as an answer to the GETs `me` sent in `domain`: the
/// managementIds `asked`, the nth with sequenceId `first` + n. Taken only
/// when it is a RESPONSE (Table 57) in that domain, addressed to `me`
/// (15.4.1.3), with a sequenceId sent (15.4.1.2) and the managementId that
/// GET asked; added to `responders` under its clock and port.
fn take(
    responders: &mut Vec<Responder>,
    bytes: &[u8],
    from: SocketAddr,
    me: PortIdentity,
    domain: u8,
    (first, asked): (u16, &[u16]),
) {
    let Ok(m) = management::parse(bytes) else {
        return;
    };
    if m.action != action::RESPONSE || m.header.domain != domain || m.target != me {
        return;
    }
    let reply = match m.tlv {
        Tlv::Management { id, data } => Reply {
            id,
            body: Body::Data(data.to_vec()),
        },
        Tlv::Error { error, id, display } => Reply {
            id,
            body: Body::Error {
                error,
                display: text(display),
            },
        },
        Tlv::Other { .. } => return,
    };
    let n = usize::from(m.header.sequence_id.wrapping_sub(first));
    if asked.get(n) != Some(&reply.id) {
        return;
    }
    let version = (bytes[1] & 0x0f, bytes[1] >> 4);
    let source = m.header.source;
    let r = match responders.iter().position(|r| r.clock == source.clock) {
        Some(at) => &mut responders[at],
        None => {
            responders.push(Responder {
                from,
                clock: source.clock,
                version,
                ports: Vec::new(),
            });
            responders.last_mut().expect("just pushed")
        }
    };
    let port = match r.ports.iter().position(|p| p.port == source.port) {
        Some(at) => &mut r.ports[at],
        None => {
            r.ports.push(PortReplies {
                port: source.port,
                replies: Vec::new(),
            });
            r.ports.last_mut().expect("just pushed")
        }
    };
    if !port.replies.iter().any(|x| x.id == reply.id) {
        port.replies.push(reply);
    }
}

/// Sends the GETs and gathers the answers until `query.timeout` after.
pub(crate) fn run_query(query: &Query) -> std::io::Result<Outcome> {
    let me = own_identity();
    let socket = net::open_sender(query.interface, 1, net::DSCP_CLOCK)?;
    let source_port = socket.local_addr()?.port();
    socket.set_read_timeout(Some(Duration::from_millis(20)))?;
    let multicast = query.to.ip().is_multicast();
    // 15.2: an answer may come to the group, on the general port.
    let (group, group_note) = match query.group {
        // Windows cannot bind the group address: the socket would be bound
        // to 0.0.0.0:320 with SO_REUSEADDR, and could take unicast
        // general messages (GETs, hybrid Delay_Resps) meant for a PTP
        // engine on this host. Not listened on there.
        Some(at) if cfg!(windows) => (
            None,
            Some(format!(
                "answers sent to the group {at} are not heard on Windows, where listening \
                 there could take messages meant for a PTP engine on this machine; \
                 linuxptp's ptp4l answers there. Answers sent back to this query's own \
                 port are heard"
            )),
        ),
        Some(at) => match net::open_receiver(*at.ip(), at.port(), query.interface, true) {
            Ok(group) => {
                group.set_read_timeout(Some(Duration::from_millis(20)))?;
                (Some(group), None)
            }
            Err(error) => (
                None,
                Some(format!(
                    "answers sent to the group {at} are not heard, as port {} could not be \
                     had ({error}); linuxptp's ptp4l answers there. Answers sent back to \
                     this query's own port are heard",
                    at.port()
                )),
            ),
        },
        None => (None, None),
    };
    let first = (me.clock.0[7] as u16) << 8;
    for (n, &asked) in query.ids.iter().enumerate() {
        let bytes = get(
            me,
            query.domain,
            !multicast,
            first.wrapping_add(n as u16),
            asked,
        );
        socket.send_to(&bytes, query.to)?;
    }
    let deadline = Instant::now() + query.timeout;
    let mut responders = Vec::new();
    let mut buf = [0u8; 1500];
    let sockets: Vec<&UdpSocket> = std::iter::once(&socket).chain(group.as_ref()).collect();
    while Instant::now() < deadline && !crate::STOP.load(std::sync::atomic::Ordering::Relaxed) {
        for s in &sockets {
            match s.recv_from(&mut buf) {
                Ok((n, from)) => take(
                    &mut responders,
                    &buf[..n],
                    from,
                    me,
                    query.domain,
                    (first, &query.ids),
                ),
                Err(error) if net::is_timeout(&error) || net::is_interrupted(&error) => {}
                // A port unreachable from a host that runs no PTP, on some
                // systems: no answer from it. A short wait, so that an error
                // that comes back at once does not spin.
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
    for port in responders.iter_mut().flat_map(|r| r.ports.iter_mut()) {
        port.replies.sort_by_key(|r| {
            query
                .ids
                .iter()
                .position(|&i| i == r.id)
                .unwrap_or(usize::MAX)
        });
    }
    Ok(Outcome {
        to: query.to,
        domain: query.domain,
        asked: query.ids.clone(),
        source_port,
        group_note,
        responders,
    })
}

/// The name of a managementId (Table 59), those this command shows.
pub(crate) fn id_name(asked: u16) -> String {
    match asked {
        id::NULL_PTP_MANAGEMENT => "NULL_PTP_MANAGEMENT".into(),
        id::CLOCK_DESCRIPTION => "CLOCK_DESCRIPTION".into(),
        id::USER_DESCRIPTION => "USER_DESCRIPTION".into(),
        id::DEFAULT_DATA_SET => "DEFAULT_DATA_SET".into(),
        id::CURRENT_DATA_SET => "CURRENT_DATA_SET".into(),
        id::PARENT_DATA_SET => "PARENT_DATA_SET".into(),
        id::TIME_PROPERTIES_DATA_SET => "TIME_PROPERTIES_DATA_SET".into(),
        id::PORT_DATA_SET => "PORT_DATA_SET".into(),
        id::PRIORITY1 => "PRIORITY1".into(),
        id::PRIORITY2 => "PRIORITY2".into(),
        id::DOMAIN => "DOMAIN".into(),
        other => format!("0x{other:04X}"),
    }
}

/// The name of a managementErrorId (Table 109).
pub(crate) fn error_name(error: u16) -> &'static str {
    use management::error::*;
    match error {
        RESPONSE_TOO_BIG => "RESPONSE_TOO_BIG",
        NO_SUCH_ID => "NO_SUCH_ID",
        WRONG_LENGTH => "WRONG_LENGTH",
        WRONG_VALUE => "WRONG_VALUE",
        NOT_SETABLE => "NOT_SETABLE",
        NOT_SUPPORTED => "NOT_SUPPORTED",
        UNPOPULATED => "UNPOPULATED",
        GENERAL_ERROR => "GENERAL_ERROR",
        0xc000..=0xdfff => "implementation-specific",
        0xe000..=0xfffd => "profile-defined",
        _ => "reserved",
    }
}

/// A field's value, for text and JSON alike.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Bool(bool),
    Int(i64),
    /// An enumeration or bit field: its value, shown in hex with this
    /// many digits, and what it means when known.
    Code(u32, usize, Option<&'static str>),
    /// A TimeInterval (5.3.2): nanoseconds times 2^16.
    Interval(i64),
    Port(PortIdentity),
    Text(String),
}

impl Value {
    fn text(&self) -> String {
        match self {
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Code(v, digits, Some(name)) => format!("0x{v:0digits$X} ({name})"),
            Value::Code(v, digits, None) => format!("0x{v:0digits$X}"),
            Value::Interval(scaled) => format!("{} ns", interval_ns(*scaled)),
            Value::Port(p) => format!("{} port {}", p.clock, p.port),
            Value::Text(t) => t.clone(),
        }
    }

    fn json(&self) -> String {
        match self {
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Code(v, _, Some(name)) => {
                format!("{{\"value\":{v},\"meaning\":{}}}", json_string(name))
            }
            Value::Code(v, ..) => v.to_string(),
            Value::Interval(scaled) => interval_ns(*scaled),
            Value::Port(p) => format!(
                "{{\"clockIdentity\":{},\"portNumber\":{}}}",
                json_string(&p.clock.to_string()),
                p.port
            ),
            Value::Text(t) => json_string(t),
        }
    }
}

/// A TimeInterval in nanoseconds, to the 1/65536 ns it carries, cut to
/// three decimals.
fn interval_ns(scaled: i64) -> String {
    let sign = if scaled < 0 { "-" } else { "" };
    let abs = scaled.unsigned_abs();
    let whole = abs >> 16;
    let thousandths = ((abs & 0xffff) * 1000) >> 16;
    format!("{sign}{whole}.{thousandths:03}")
}

/// clockAccuracy (Table 5).
fn accuracy(v: u8) -> Value {
    const WITHIN: [&str; 27] = [
        "within 1 ps",
        "within 2.5 ps",
        "within 10 ps",
        "within 25 ps",
        "within 100 ps",
        "within 250 ps",
        "within 1 ns",
        "within 2.5 ns",
        "within 10 ns",
        "within 25 ns",
        "within 100 ns",
        "within 250 ns",
        "within 1 us",
        "within 2.5 us",
        "within 10 us",
        "within 25 us",
        "within 100 us",
        "within 250 us",
        "within 1 ms",
        "within 2.5 ms",
        "within 10 ms",
        "within 25 ms",
        "within 100 ms",
        "within 250 ms",
        "within 1 s",
        "within 10 s",
        "more than 10 s",
    ];
    let name = match v {
        0x17..=0x31 => Some(WITHIN[(v - 0x17) as usize]),
        0x80..=0xfd => Some("profile-defined"),
        0xfe => Some("unknown"),
        _ => None,
    };
    Value::Code(v.into(), 2, name)
}

/// timeSource (Table 6).
fn time_source(v: u8) -> Value {
    let name = match v {
        0x10 => Some("ATOMIC_CLOCK"),
        0x20 => Some("GNSS"),
        0x30 => Some("TERRESTRIAL_RADIO"),
        0x39 => Some("SERIAL_TIME_CODE"),
        0x40 => Some("PTP"),
        0x50 => Some("NTP"),
        0x60 => Some("HAND_SET"),
        0x90 => Some("OTHER"),
        0xa0 => Some("INTERNAL_OSCILLATOR"),
        _ => None,
    };
    Value::Code(v.into(), 2, name)
}

/// portState (Table 20).
fn port_state(v: u8) -> Value {
    use management::port_state::*;
    let name = match v {
        INITIALIZING => Some("INITIALIZING"),
        FAULTY => Some("FAULTY"),
        DISABLED => Some("DISABLED"),
        LISTENING => Some("LISTENING"),
        PRE_MASTER => Some("PRE_TIME_TRANSMITTER"),
        MASTER => Some("TIME_TRANSMITTER"),
        PASSIVE => Some("PASSIVE"),
        UNCALIBRATED => Some("UNCALIBRATED"),
        SLAVE => Some("TIME_RECEIVER"),
        _ => None,
    };
    Value::Code(v.into(), 2, name)
}

/// delayMechanism (Table 21).
fn delay_mechanism(v: u8) -> Value {
    let name = match v {
        0x01 => Some("E2E"),
        0x02 => Some("P2P"),
        0x03 => Some("COMMON_P2P"),
        0x04 => Some("SPECIAL"),
        0xfe => Some("NO_MECHANISM"),
        _ => None,
    };
    Value::Code(v.into(), 2, name)
}

/// clockType (Table 61): the first bit set, of octet 0.
fn clock_type(v: u16) -> Value {
    let name = match v >> 8 {
        b if b & 0x80 != 0 => Some("ordinary clock"),
        b if b & 0x40 != 0 => Some("boundary clock"),
        b if b & 0x20 != 0 => Some("peer-to-peer transparent clock"),
        b if b & 0x10 != 0 => Some("end-to-end transparent clock"),
        b if b & 0x08 != 0 => Some("management node"),
        _ => None,
    };
    Value::Code(v.into(), 4, name)
}

/// networkProtocol (Table 3).
fn network_protocol(v: u16) -> Value {
    let name = match v {
        1 => Some("UDP/IPv4"),
        2 => Some("UDP/IPv6"),
        3 => Some("IEEE 802.3"),
        4 => Some("DeviceNet"),
        5 => Some("ControlNet"),
        6 => Some("PROFINET"),
        _ => None,
    };
    Value::Code(v.into(), 4, name)
}

/// Octets as hex, joined by `sep`.
fn hex(b: &[u8], sep: &str) -> String {
    b.iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(sep)
}

fn variance(v: u16) -> Value {
    Value::Code(v.into(), 4, (v == 0xffff).then_some("not computed"))
}

/// The fields of a data field, named as the data sets name their members
/// (clause 8; 15.5.3); `None` when it is too short for its managementId,
/// or the managementId is not one this command reads.
pub(crate) fn fields(asked: u16, data: &[u8]) -> Option<Vec<(&'static str, Value)>> {
    use Value::*;
    Some(match asked {
        id::DEFAULT_DATA_SET => {
            let d = DefaultDs::parse(data)?;
            vec![
                ("twoStepFlag", Bool(d.two_step)),
                ("timeReceiverOnly", Bool(d.slave_only)),
                ("numberPorts", Int(d.number_ports.into())),
                ("priority1", Int(d.priority1.into())),
                ("clockClass", Int(d.clock_class.into())),
                ("clockAccuracy", accuracy(d.clock_accuracy)),
                ("offsetScaledLogVariance", variance(d.variance)),
                ("priority2", Int(d.priority2.into())),
                ("clockIdentity", Text(d.identity.to_string())),
                ("domainNumber", Int(d.domain.into())),
            ]
        }
        id::CURRENT_DATA_SET => {
            let d = CurrentDs::parse(data)?;
            vec![
                ("stepsRemoved", Int(d.steps_removed.into())),
                ("offsetFromTimeTransmitter", Interval(d.offset_from_master)),
                ("meanPathDelay", Interval(d.mean_path_delay)),
            ]
        }
        id::PARENT_DATA_SET => {
            let d = ParentDs::parse(data)?;
            vec![
                ("parentPortIdentity", Port(d.parent)),
                ("parentStats", Bool(d.parent_stats)),
                (
                    "observedParentOffsetScaledLogVariance",
                    variance(d.observed_variance),
                ),
                (
                    "observedParentClockPhaseChangeRate",
                    if d.observed_rate == 0x7fff_ffff {
                        Code(0x7fff_ffff, 8, Some("not computed"))
                    } else {
                        Int(d.observed_rate.into())
                    },
                ),
                ("grandmasterPriority1", Int(d.grandmaster_priority1.into())),
                ("grandmasterClockClass", Int(d.grandmaster_class.into())),
                ("grandmasterClockAccuracy", accuracy(d.grandmaster_accuracy)),
                (
                    "grandmasterOffsetScaledLogVariance",
                    variance(d.grandmaster_variance),
                ),
                ("grandmasterPriority2", Int(d.grandmaster_priority2.into())),
                ("grandmasterIdentity", Text(d.grandmaster.to_string())),
            ]
        }
        id::TIME_PROPERTIES_DATA_SET => {
            let d = TimePropertiesDs::parse(data)?;
            let bit = |n: u8| Bool(d.flags & (1 << n) != 0);
            vec![
                ("currentUtcOffset", Int(d.utc_offset.into())),
                ("leap61", bit(0)),
                ("leap59", bit(1)),
                ("currentUtcOffsetValid", bit(2)),
                ("ptpTimescale", bit(3)),
                ("timeTraceable", bit(4)),
                ("frequencyTraceable", bit(5)),
                ("timeSource", time_source(d.time_source)),
            ]
        }
        id::PORT_DATA_SET => {
            let d = PortDs::parse(data)?;
            vec![
                ("portIdentity", Port(d.identity)),
                ("portState", port_state(d.state)),
                (
                    "logMinDelayReqInterval",
                    Int(d.log_min_delay_req_interval.into()),
                ),
                ("peerMeanPathDelay", Interval(d.mean_link_delay)),
                ("logAnnounceInterval", Int(d.log_announce_interval.into())),
                (
                    "announceReceiptTimeout",
                    Int(d.announce_receipt_timeout.into()),
                ),
                ("logSyncInterval", Int(d.log_sync_interval.into())),
                ("delayMechanism", delay_mechanism(d.delay_mechanism)),
                (
                    "logMinPdelayReqInterval",
                    Int(d.log_min_pdelay_req_interval.into()),
                ),
                ("versionNumber", Int(d.version.into())),
            ]
        }
        id::CLOCK_DESCRIPTION => {
            let d = parse_clock_description(data)?;
            let protocol_address = match (d.network_protocol, d.protocol_address) {
                (1, &[a, b, c, e]) => Ipv4Addr::new(a, b, c, e).to_string(),
                (_, other) => hex(other, ":"),
            };
            let profile = match d.profile {
                management::AES67_PROFILE => Some("AES67 media profile"),
                management::ST2059_2_PROFILE => Some("SMPTE ST 2059-2"),
                management::DEFAULT_E2E_PROFILE => {
                    Some("IEEE 1588 default (delay request-response)")
                }
                management::DEFAULT_P2P_PROFILE => Some("IEEE 1588 default (peer-to-peer)"),
                _ => None,
            };
            let lossy = |b: &[u8]| Text(shown(&String::from_utf8_lossy(b)).to_string());
            vec![
                ("clockType", clock_type(d.clock_type)),
                ("physicalLayerProtocol", lossy(d.physical_layer_protocol)),
                ("physicalAddress", Text(hex(d.physical_address, ":"))),
                ("networkProtocol", network_protocol(d.network_protocol)),
                ("protocolAddress", Text(protocol_address)),
                ("manufacturerIdentity", Text(hex(&d.manufacturer, "-"))),
                ("productDescription", lossy(d.product_description)),
                ("revisionData", lossy(d.revision)),
                ("userDescription", lossy(d.user_description)),
                (
                    "profileIdentifier",
                    Text(match profile {
                        Some(name) => format!("{} ({name})", hex(&d.profile, "-")),
                        None => hex(&d.profile, "-"),
                    }),
                ),
            ]
        }
        _ => return None,
    })
}

/// One answer as text, at four spaces' indent.
fn reply_text(out: &mut String, reply: &Reply) {
    let name = id_name(reply.id);
    match &reply.body {
        Body::Error { error, display } => {
            let _ = write!(
                out,
                "    {name}: error {} (0x{error:04X})",
                error_name(*error)
            );
            if !display.is_empty() {
                let _ = write!(out, ": {display}");
            }
            out.push('\n');
        }
        Body::Data(data) => match fields(reply.id, data) {
            Some(fields) => {
                let _ = writeln!(out, "    {name}");
                let width = fields.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
                for (field, value) in fields {
                    let _ = writeln!(out, "      {field:<width$}  {}", value.text());
                }
            }
            None => {
                let _ = writeln!(
                    out,
                    "    {name}: {} octets not read: {}",
                    data.len(),
                    hex(data, " ")
                );
            }
        },
    }
}

/// The outcome as text, for standard output: each clock, then each of
/// its ports that answered, then that port's answers.
pub(crate) fn render_text(outcome: &Outcome) -> String {
    let mut out = String::new();
    for r in &outcome.responders {
        let _ = writeln!(
            out,
            "{}  clock {}  (PTP {}.{})",
            r.from, r.clock, r.version.0, r.version.1
        );
        for port in &r.ports {
            let _ = writeln!(out, "  port {}", port.port);
            for reply in &port.replies {
                reply_text(&mut out, reply);
            }
        }
    }
    let n = outcome.responders.len();
    let _ = writeln!(
        out,
        "{n} clock{} answered on domain {}.",
        if n == 1 { "" } else { "s" },
        outcome.domain
    );
    out
}

/// One answer as a JSON object.
fn reply_json(out: &mut String, reply: &Reply) {
    let _ = write!(
        out,
        "{{\"managementId\":{},\"id\":{},",
        json_string(&id_name(reply.id)),
        reply.id
    );
    match &reply.body {
        Body::Error { error, display } => {
            let _ = write!(
                out,
                "\"error\":{{\"id\":{error},\"name\":{},\"display\":{}}}",
                json_string(error_name(*error)),
                json_string(display)
            );
        }
        Body::Data(data) => match fields(reply.id, data) {
            Some(fields) => {
                let body: Vec<String> = fields
                    .iter()
                    .map(|(f, v)| format!("{}:{}", json_string(f), v.json()))
                    .collect();
                let _ = write!(out, "\"data\":{{{}}}", body.join(","));
            }
            None => {
                let _ = write!(out, "\"unread\":{}", json_string(&hex(data, "")));
            }
        },
    }
    out.push('}');
}

/// The outcome as one JSON object, for standard output.
pub(crate) fn render_json(outcome: &Outcome) -> String {
    let mut out = String::new();
    let asked: Vec<String> = outcome
        .asked
        .iter()
        .map(|&i| json_string(&id_name(i)))
        .collect();
    let _ = write!(
        out,
        "{{\"to\":{},\"domain\":{},\"sourcePort\":{},\"asked\":[{}],",
        json_string(&outcome.to.to_string()),
        outcome.domain,
        outcome.source_port,
        asked.join(",")
    );
    if let Some(note) = &outcome.group_note {
        let _ = write!(out, "\"note\":{},", json_string(note));
    }
    out.push_str("\"responders\":[");
    for (n, r) in outcome.responders.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"from\":{},\"clockIdentity\":{},\"version\":\"{}.{}\",\"ports\":[",
            json_string(&r.from.to_string()),
            json_string(&r.clock.to_string()),
            r.version.0,
            r.version.1
        );
        for (k, port) in r.ports.iter().enumerate() {
            if k > 0 {
                out.push(',');
            }
            let _ = write!(out, "{{\"portNumber\":{},\"replies\":[", port.port);
            for (j, reply) in port.replies.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                reply_json(&mut out, reply);
            }
            out.push_str("]}");
        }
        out.push_str("]}");
    }
    out.push_str("]}\n");
    out
}

/// `anyway ptp query`: asks, prints, and fails when no clock answered.
pub(crate) fn run(query: &Query, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let what: Vec<String> = query.ids.iter().map(|&i| id_name(i)).collect();
    eprintln!(
        "Asking {} on domain {} for {}; waiting {} ms...",
        query.to,
        query.domain,
        what.join(", "),
        query.timeout.as_millis()
    );
    let outcome = run_query(query)
        .map_err(|error| format!("could not send the query from {}: {error}", query.interface))?;
    if let Some(note) = &outcome.group_note {
        eprintln!("Note: {note}");
    }
    if json {
        print!("{}", render_json(&outcome));
    } else {
        print!("{}", render_text(&outcome));
    }
    if outcome.responders.is_empty() {
        return Err(format!(
            "no clock answered {} on domain {} within {} ms",
            query.to,
            query.domain,
            query.timeout.as_millis()
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream::clock::ClockModel;
    use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock, Role};
    use management::{error, port_state, AES67_PROFILE};
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
    use std::sync::Arc;

    /// A test domain: never 0, where real gear is.
    const TEST_DOMAIN: u8 = 123;

    fn clock_identity() -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0xaa, 0, 0, 0xff, 0xfe, 0, 0, 0x42]),
            port: 1,
        }
    }

    /// One of our own clocks answering management on a loopback port:
    /// in memory, never sending PTP (its Announces and Syncs are dropped),
    /// on [`TEST_DOMAIN`]. Answers go to the address and port each
    /// request came from; the port of the last is kept in the second
    /// value. Runs until the flag is set.
    fn responder(stop: Arc<AtomicBool>) -> (SocketAddrV4, Arc<AtomicU16>) {
        let config = ClockConfig::preferred(TEST_DOMAIN, clock_identity(), 200, 128);
        let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
        let now = 60_000_000_000;
        let _ = clock.poll(0);
        let _ = clock.poll(now);
        assert_eq!(clock.status().role, Role::Leader);
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let at = match socket.local_addr().unwrap() {
            SocketAddr::V4(a) => a,
            SocketAddr::V6(_) => unreachable!(),
        };
        let asked_from = Arc::new(AtomicU16::new(0));
        let seen = asked_from.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while !stop.load(Ordering::Relaxed) {
                let Ok((n, from)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                seen.store(from.port(), Ordering::Relaxed);
                for t in clock.handle_message(&buf[..n], now) {
                    socket.send_to(&t.bytes, from).unwrap();
                }
            }
        });
        (at, asked_from)
    }

    /// The whole query, through real sockets on loopback, against our
    /// own OrdinaryClock: every data set read back as the clock holds it,
    /// PRIORITY1 refused with NOT_SUPPORTED, and the answers sent to the
    /// query's own port (1588-2019 C.2), not 320 and not 0.
    #[test]
    fn a_query_reads_our_own_clock_on_loopback() {
        let stop = Arc::new(AtomicBool::new(false));
        let (at, asked_from) = responder(stop.clone());
        let mut ids = ids(&[DataSet::All]);
        ids.push(id::PRIORITY1);
        let outcome = run_query(&Query {
            interface: Ipv4Addr::LOCALHOST,
            to: at,
            domain: TEST_DOMAIN,
            ids,
            timeout: Duration::from_millis(500),
            group: None,
        })
        .unwrap();
        stop.store(true, Ordering::Relaxed);
        println!("{}", render_text(&outcome));
        println!("{}", render_json(&outcome));

        let port = asked_from.load(Ordering::Relaxed);
        assert_eq!(port, outcome.source_port);
        assert!(port != 0 && port != ptp::GENERAL_PORT, "{port}");
        assert_eq!(outcome.group_note, None, "no group asked for");
        assert_eq!(outcome.responders.len(), 1, "{outcome:?}");
        let r = &outcome.responders[0];
        assert_eq!(r.clock, clock_identity().clock);
        assert_eq!(r.from, SocketAddr::V4(at));
        assert_eq!(r.version, (2, 1), "our clock sends 2.1");
        assert_eq!(r.ports.len(), 1, "one port");
        assert_eq!(r.ports[0].port, clock_identity().port);
        let replies = &r.ports[0].replies;
        let got: Vec<u16> = replies.iter().map(|x| x.id).collect();
        let mut want = ALL.to_vec();
        want.push(id::PRIORITY1);
        assert_eq!(got, want, "every answer, in the order asked");

        let data = |asked: u16| match &replies.iter().find(|x| x.id == asked).unwrap().body {
            Body::Data(d) => d.clone(),
            other => panic!("{other:?}"),
        };
        let default = DefaultDs::parse(&data(id::DEFAULT_DATA_SET)).unwrap();
        assert_eq!(default.identity, clock_identity().clock);
        assert_eq!(default.domain, TEST_DOMAIN);
        assert_eq!((default.priority1, default.priority2), (200, 128));
        assert!(!default.slave_only && default.two_step);
        let port_ds = PortDs::parse(&data(id::PORT_DATA_SET)).unwrap();
        assert_eq!(port_ds.state, port_state::MASTER);
        assert_eq!(port_ds.identity, clock_identity());
        let parent = ParentDs::parse(&data(id::PARENT_DATA_SET)).unwrap();
        assert_eq!(parent.grandmaster, clock_identity().clock);
        assert_eq!(parent.grandmaster_priority1, 200);
        let current = CurrentDs::parse(&data(id::CURRENT_DATA_SET)).unwrap();
        assert_eq!(current.steps_removed, 0);
        assert!(TimePropertiesDs::parse(&data(id::TIME_PROPERTIES_DATA_SET)).is_some());
        let description = data(id::CLOCK_DESCRIPTION);
        let description = parse_clock_description(&description).unwrap();
        assert_eq!(description.profile, AES67_PROFILE);
        assert_eq!(description.clock_type, management::CLOCK_TYPE_ORDINARY);
        assert_eq!(
            replies.last().unwrap().body,
            Body::Error {
                error: error::NOT_SUPPORTED,
                display: String::new()
            }
        );

        let text = render_text(&outcome);
        assert!(
            text.contains("      domainNumber             123\n"),
            "{text}"
        );
        assert!(
            text.contains("portState                0x06 (TIME_TRANSMITTER)"),
            "{text}"
        );
        assert!(
            text.contains("\n  port 1\n    CLOCK_DESCRIPTION\n"),
            "{text}"
        );
        assert!(text.contains("    PRIORITY1: error NOT_SUPPORTED (0x0006)\n"));
        assert!(text.ends_with("1 clock answered on domain 123.\n"));
    }

    /// No answer: an empty outcome, and `run` fails with the reason.
    #[test]
    fn no_answer_is_an_error() {
        // A loopback port nothing answers on.
        let quiet = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let to = match quiet.local_addr().unwrap() {
            SocketAddr::V4(a) => a,
            SocketAddr::V6(_) => unreachable!(),
        };
        let query = Query {
            interface: Ipv4Addr::LOCALHOST,
            to,
            domain: TEST_DOMAIN,
            ids: vec![id::DEFAULT_DATA_SET],
            timeout: Duration::from_millis(50),
            group: None,
        };
        let error = run(&query, true).unwrap_err().to_string();
        assert!(error.starts_with("no clock answered 127.0.0.1:"), "{error}");
    }

    fn response(source: PortIdentity, target: PortIdentity, seq: u16, tlv: Tlv<'_>) -> Vec<u8> {
        management::write(&Management {
            header: Header {
                message_type: MANAGEMENT,
                domain: 7,
                flags: 0,
                correction: 0,
                source,
                sequence_id: seq,
                log_interval: management::LOG_INTERVAL_NONE,
            },
            target,
            starting_boundary_hops: 0,
            boundary_hops: 0,
            action: action::RESPONSE,
            tlv,
        })
        .unwrap()
    }

    /// 15.5.4, Table 108: a MANAGEMENT_ERROR_STATUS answer is read as its
    /// managementErrorId, the managementId in error and its displayData
    /// (a PTPText, 5.3.9), and shown by name in text and JSON.
    #[test]
    fn error_status_answers_are_decoded_and_shown() {
        let me = own_identity();
        let them = clock_identity();
        let from: SocketAddr = "192.0.2.10:320".parse().unwrap();
        let mut display = Vec::new();
        management::push_text(&mut display, "no \"such\" id", 64);
        let mut responders = Vec::new();
        let bytes = response(
            them,
            me,
            100,
            Tlv::Error {
                error: error::NO_SUCH_ID,
                id: 0x2fff,
                display: &display,
            },
        );
        take(&mut responders, &bytes, from, me, 7, (100, &[0x2fff]));
        assert_eq!(
            responders[0].ports[0].replies,
            [Reply {
                id: 0x2fff,
                body: Body::Error {
                    error: error::NO_SUCH_ID,
                    display: "no \"such\" id".into()
                }
            }]
        );
        assert_eq!(responders[0].version, (2, 0));
        let outcome = Outcome {
            to: "224.0.1.129:320".parse().unwrap(),
            domain: 7,
            asked: vec![0x2fff],
            source_port: 50000,
            group_note: None,
            responders,
        };
        let text = render_text(&outcome);
        assert_eq!(
            text,
            "192.0.2.10:320  clock AA-00-00-FF-FE-00-00-42  (PTP 2.0)\n\
             \x20 port 1\n\
             \x20   0x2FFF: error NO_SUCH_ID (0x0002): no \"such\" id\n\
             1 clock answered on domain 7.\n"
        );
        let json = render_json(&outcome);
        assert!(
            json.contains(
                "{\"managementId\":\"0x2FFF\",\"id\":12287,\"error\":{\"id\":2,\
                 \"name\":\"NO_SUCH_ID\",\"display\":\"no \\\"such\\\" id\"}}"
            ),
            "{json}"
        );
        assert_eq!(error_name(0xc001), "implementation-specific");
        assert_eq!(error_name(0xe000), "profile-defined");
        assert_eq!(error_name(0x0008), "reserved");
    }

    /// Only RESPONSEs to this node exactly (15.4.1.3: not to all ones),
    /// in its domain, to its own sequenceIds (15.4.1.2), each with the
    /// managementId its GET asked, are taken; a second answer to one
    /// managementId from one port is kept once. Ports of one clock are
    /// listed under it.
    #[test]
    fn only_answers_to_this_query_are_taken() {
        let me = own_identity();
        let them = clock_identity();
        let from: SocketAddr = "192.0.2.10:320".parse().unwrap();
        let time = id::TIME_PROPERTIES_DATA_SET;
        let tlv = Tlv::Management {
            id: time,
            data: &[0, 37, 0x0c, 0xa0],
        };
        let other = PortIdentity {
            clock: ClockIdentity([1; 8]),
            port: 1,
        };
        let asked: &[u16] = &[id::DEFAULT_DATA_SET, time];
        let mut responders = Vec::new();
        let give = |responders: &mut Vec<Responder>, bytes: &[u8], domain: u8, sent| {
            take(responders, bytes, from, me, domain, sent);
        };
        give(
            &mut responders,
            &response(them, other, 6, tlv),
            7,
            (5, asked),
        );
        give(
            &mut responders,
            &response(them, PortIdentity::ALL, 6, tlv),
            7,
            (5, asked),
        );
        give(&mut responders, &response(them, me, 9, tlv), 7, (5, asked));
        give(&mut responders, &response(them, me, 6, tlv), 8, (5, asked));
        // Its sequenceId was the GET of DEFAULT_DATA_SET's.
        give(&mut responders, &response(them, me, 5, tlv), 7, (5, asked));
        let mut get_back = response(them, me, 6, tlv);
        get_back[46] = action::GET;
        give(&mut responders, &get_back, 7, (5, asked));
        assert!(responders.is_empty(), "{responders:?}");
        give(&mut responders, &response(them, me, 6, tlv), 7, (5, asked));
        give(&mut responders, &response(them, me, 6, tlv), 7, (5, asked));
        let port_2 = PortIdentity { port: 2, ..them };
        give(
            &mut responders,
            &response(port_2, me, 6, tlv),
            7,
            (5, asked),
        );
        assert_eq!(responders.len(), 1);
        let ports: Vec<(u16, usize)> = responders[0]
            .ports
            .iter()
            .map(|p| (p.port, p.replies.len()))
            .collect();
        assert_eq!(ports, [(1, 1), (2, 1)]);
        // The sequenceIds asked may wrap.
        take(
            &mut responders,
            &response(other, me, 0, tlv),
            from,
            me,
            7,
            (0xffff, asked),
        );
        assert_eq!(responders.len(), 2);
    }

    /// Text and JSON of the data sets: names as the data sets name their
    /// members, enumerations by name, TimeIntervals in nanoseconds.
    #[test]
    fn data_sets_print_readably() {
        let time = fields(id::TIME_PROPERTIES_DATA_SET, &[0, 37, 0x0c, 0xa0]).unwrap();
        assert_eq!(time[0], ("currentUtcOffset", Value::Int(37)));
        assert_eq!(time[3], ("currentUtcOffsetValid", Value::Bool(true)));
        assert_eq!(time[4], ("ptpTimescale", Value::Bool(true)));
        assert_eq!(time[7].1.text(), "0xA0 (INTERNAL_OSCILLATOR)");
        assert_eq!(
            time[7].1.json(),
            "{\"value\":160,\"meaning\":\"INTERNAL_OSCILLATOR\"}"
        );
        let current = CurrentDs {
            steps_removed: 1,
            offset_from_master: -(1500 << 16) - (1 << 15),
            mean_path_delay: 20_000 << 16,
        };
        let current = fields(id::CURRENT_DATA_SET, &current.to_bytes()).unwrap();
        assert_eq!(current[1].1.text(), "-1500.500 ns");
        assert_eq!(current[1].1.json(), "-1500.500");
        assert_eq!(current[2].1.text(), "20000.000 ns");
        assert_eq!(accuracy(0x21).text(), "0x21 (within 100 ns)");
        assert_eq!(accuracy(0x31).text(), "0x31 (more than 10 s)");
        assert_eq!(accuracy(0xfe).text(), "0xFE (unknown)");
        assert_eq!(accuracy(0x10).text(), "0x10");
        assert_eq!(clock_type(0x8000).text(), "0x8000 (ordinary clock)");
        assert_eq!(clock_type(0x4000).text(), "0x4000 (boundary clock)");
        assert_eq!(
            Value::Port(clock_identity()).text(),
            "AA-00-00-FF-FE-00-00-42 port 1"
        );
        // Too short for its managementId, or one not read: not read.
        assert_eq!(fields(id::DEFAULT_DATA_SET, &[0; 19]), None);
        assert_eq!(fields(id::PRIORITY1, &[128, 0]), None);
        let outcome = Outcome {
            to: "224.0.1.129:320".parse().unwrap(),
            domain: 0,
            asked: vec![id::PRIORITY1],
            source_port: 50000,
            group_note: Some("a note".into()),
            responders: vec![Responder {
                from: "192.0.2.10:320".parse().unwrap(),
                clock: clock_identity().clock,
                version: (2, 1),
                ports: vec![PortReplies {
                    port: 1,
                    replies: vec![Reply {
                        id: id::PRIORITY1,
                        body: Body::Data(vec![128, 0]),
                    }],
                }],
            }],
        };
        assert!(render_text(&outcome).contains("\n    PRIORITY1: 2 octets not read: 80 00\n"));
        assert_eq!(
            render_json(&outcome),
            "{\"to\":\"224.0.1.129:320\",\"domain\":0,\"sourcePort\":50000,\
             \"asked\":[\"PRIORITY1\"],\"note\":\"a note\",\"responders\":[{\
             \"from\":\"192.0.2.10:320\",\"clockIdentity\":\"AA-00-00-FF-FE-00-00-42\",\
             \"version\":\"2.1\",\"ports\":[{\"portNumber\":1,\"replies\":[{\
             \"managementId\":\"PRIORITY1\",\"id\":8197,\"unread\":\"8000\"}]}]}]}\n"
        );
    }

    /// A small JSON reader (RFC 8259), for the property below: whether
    /// `text` is one JSON value and nothing else.
    fn is_json(text: &str) -> bool {
        fn ws(b: &[u8], i: &mut usize) {
            while b.get(*i).is_some_and(|c| b" \t\n\r".contains(c)) {
                *i += 1;
            }
        }
        fn digits(b: &[u8], i: &mut usize) -> bool {
            let at = *i;
            while b.get(*i).is_some_and(u8::is_ascii_digit) {
                *i += 1;
            }
            *i > at
        }
        fn string(b: &[u8], i: &mut usize) -> bool {
            if b.get(*i) != Some(&b'"') {
                return false;
            }
            *i += 1;
            loop {
                match b.get(*i) {
                    None => return false,
                    Some(b'"') => {
                        *i += 1;
                        return true;
                    }
                    Some(b'\\') => {
                        *i += 1;
                        match b.get(*i) {
                            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => *i += 1,
                            Some(b'u') => {
                                let hex = b.get(*i + 1..*i + 5);
                                if !hex.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
                                    return false;
                                }
                                *i += 5;
                            }
                            _ => return false,
                        }
                    }
                    Some(&c) if c < 0x20 => return false,
                    Some(_) => *i += 1,
                }
            }
        }
        fn value(b: &[u8], i: &mut usize, depth: usize) -> bool {
            if depth > 32 {
                return false;
            }
            ws(b, i);
            let ok = match b.get(*i) {
                Some(b'{') => {
                    *i += 1;
                    ws(b, i);
                    if b.get(*i) == Some(&b'}') {
                        *i += 1;
                        true
                    } else {
                        loop {
                            ws(b, i);
                            if !string(b, i) {
                                break false;
                            }
                            ws(b, i);
                            if b.get(*i) != Some(&b':') {
                                break false;
                            }
                            *i += 1;
                            if !value(b, i, depth + 1) {
                                break false;
                            }
                            match b.get(*i) {
                                Some(b',') => *i += 1,
                                Some(b'}') => {
                                    *i += 1;
                                    break true;
                                }
                                _ => break false,
                            }
                        }
                    }
                }
                Some(b'[') => {
                    *i += 1;
                    ws(b, i);
                    if b.get(*i) == Some(&b']') {
                        *i += 1;
                        true
                    } else {
                        loop {
                            if !value(b, i, depth + 1) {
                                break false;
                            }
                            match b.get(*i) {
                                Some(b',') => *i += 1,
                                Some(b']') => {
                                    *i += 1;
                                    break true;
                                }
                                _ => break false,
                            }
                        }
                    }
                }
                Some(b'"') => string(b, i),
                Some(b't') if b[*i..].starts_with(b"true") => {
                    *i += 4;
                    true
                }
                Some(b'f') if b[*i..].starts_with(b"false") => {
                    *i += 5;
                    true
                }
                Some(b'n') if b[*i..].starts_with(b"null") => {
                    *i += 4;
                    true
                }
                Some(b'-' | b'0'..=b'9') => {
                    if b[*i] == b'-' {
                        *i += 1;
                    }
                    let int_at = *i;
                    if !digits(b, i) || (b[int_at] == b'0' && *i - int_at > 1) {
                        return false;
                    }
                    if b.get(*i) == Some(&b'.') {
                        *i += 1;
                        if !digits(b, i) {
                            return false;
                        }
                    }
                    if b.get(*i).is_some_and(|c| *c == b'e' || *c == b'E') {
                        *i += 1;
                        if b.get(*i).is_some_and(|c| *c == b'+' || *c == b'-') {
                            *i += 1;
                        }
                        if !digits(b, i) {
                            return false;
                        }
                    }
                    true
                }
                _ => false,
            };
            ws(b, i);
            ok
        }
        let b = text.as_bytes();
        let mut i = 0;
        value(b, &mut i, 0) && i == b.len()
    }

    #[test]
    fn the_json_reader_reads_json() {
        for good in [
            "{}",
            "[]",
            "{\"a\":[1,-0.5,2e3,true,false,null,\"x\\u00e9\\n\"]}\n",
        ] {
            assert!(is_json(good), "{good}");
        }
        for bad in [
            "",
            "{",
            "{\"a\":}",
            "[1,]",
            "\"\u{1}\"",
            "01",
            "{} {}",
            "\"\\x\"",
        ] {
            assert!(!is_json(bad), "{bad}");
        }
    }

    /// xorshift64*: the property's inputs, the same on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn bytes(&mut self, max: usize) -> Vec<u8> {
            let n = self.below(max + 1);
            (0..n).map(|_| self.next() as u8).collect()
        }
        /// Text with quotes, backslashes, controls and other symbols.
        fn text(&mut self) -> String {
            const POOL: [char; 12] = [
                'a', '"', '\\', '\n', '\u{1}', '\u{7f}', 'é', '€', '\u{202e}', ';', ' ', '😀',
            ];
            (0..self.below(20))
                .map(|_| POOL[self.below(POOL.len())])
                .collect()
        }
    }

    /// Whatever answers arrive, arbitrary bytes and arbitrary data and
    /// texts in well-formed answers alike, `take` does not panic and
    /// `render_json` gives JSON that reads (and `render_text` gives text).
    /// A property test with its own generator, so as to add no
    /// dependency.
    #[test]
    fn any_answers_give_json_that_reads() {
        let me = own_identity();
        let from: SocketAddr = "192.0.2.10:320".parse().unwrap();
        let asked: Vec<u16> = ALL.iter().copied().chain([id::PRIORITY1, 0x7777]).collect();
        let first: u16 = 0xfffe;
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut taken = 0;
        for _ in 0..300 {
            let mut responders = Vec::new();
            for _ in 0..rng.below(12) {
                let n = rng.below(asked.len());
                let source = PortIdentity {
                    clock: ClockIdentity([rng.below(3) as u8; 8]),
                    port: 1 + rng.below(3) as u16,
                };
                let description;
                let random = rng.bytes(120);
                let display = {
                    let mut d = Vec::new();
                    if rng.below(2) == 0 {
                        management::push_text(&mut d, &rng.text(), 64);
                    } else {
                        d = rng.bytes(20);
                    }
                    d
                };
                let data: &[u8] = if asked[n] == id::CLOCK_DESCRIPTION && rng.below(2) == 0 {
                    let texts: Vec<String> = (0..4).map(|_| rng.text()).collect();
                    description = management::ClockDescription {
                        clock_type: rng.next() as u16,
                        physical_layer_protocol: &texts[0],
                        physical_address: &random[..random.len().min(8)],
                        network_protocol: rng.below(3) as u16,
                        protocol_address: &random[..random.len().min(4)],
                        manufacturer: [1, 2, 3],
                        product_description: &texts[1],
                        revision: &texts[2],
                        user_description: &texts[3],
                        profile: [rng.next() as u8; 6],
                    }
                    .to_bytes();
                    &description
                } else {
                    &random
                };
                let tlv = if rng.below(4) == 0 {
                    Tlv::Error {
                        error: rng.next() as u16,
                        id: asked[n],
                        display: &display,
                    }
                } else {
                    Tlv::Management { id: asked[n], data }
                };
                let mut bytes = response(source, me, first.wrapping_add(n as u16), tlv);
                match rng.below(5) {
                    // A few octets changed anywhere.
                    0 => {
                        for _ in 0..1 + rng.below(4) {
                            let at = rng.below(bytes.len());
                            bytes[at] = rng.next() as u8;
                        }
                    }
                    // Cut short.
                    1 => bytes.truncate(rng.below(bytes.len())),
                    // Nothing like a PTP message.
                    2 => bytes = rng.bytes(200),
                    _ => {}
                }
                let before: usize = responders
                    .iter()
                    .flat_map(|r: &Responder| &r.ports)
                    .map(|p| p.replies.len())
                    .sum();
                take(&mut responders, &bytes, from, me, 7, (first, &asked));
                let after: usize = responders
                    .iter()
                    .flat_map(|r| &r.ports)
                    .map(|p| p.replies.len())
                    .sum();
                taken += after - before;
            }
            let outcome = Outcome {
                to: GROUP,
                domain: 7,
                asked: asked.clone(),
                source_port: 50000,
                group_note: Some(rng.text()),
                responders,
            };
            let json = render_json(&outcome);
            assert!(is_json(&json), "{json}");
            let _ = render_text(&outcome);
        }
        assert!(taken > 300, "too few answers taken to mean much: {taken}");
    }

    #[test]
    fn data_sets_and_targets_are_read_from_the_arguments() {
        assert_eq!(ids(&[DataSet::All]), ALL.to_vec());
        assert_eq!(ids(&[]), ALL.to_vec());
        assert_eq!(
            ids(&[DataSet::Port, DataSet::Default, DataSet::Port]),
            vec![id::DEFAULT_DATA_SET, id::PORT_DATA_SET]
        );
        assert_eq!(
            target(None).unwrap(),
            SocketAddrV4::new(Ipv4Addr::new(224, 0, 1, 129), 320)
        );
        assert_eq!(
            target(Some("192.0.2.7")).unwrap(),
            "192.0.2.7:320".parse().unwrap()
        );
        assert_eq!(
            target(Some("192.0.2.7:3200")).unwrap(),
            "192.0.2.7:3200".parse().unwrap()
        );
        assert!(target(Some("not-an-address")).is_err());
    }

    /// A GET as Table 56 lays it out: GET, to all ports, no hops, and
    /// the unicastFlag only when sent to one address.
    #[test]
    fn a_get_is_a_get() {
        let me = own_identity();
        let bytes = get(me, 9, true, 3, id::PORT_DATA_SET);
        let m = management::parse(&bytes).unwrap();
        assert_eq!(m.action, action::GET);
        assert_eq!(m.target, PortIdentity::ALL);
        assert_eq!(m.header.domain, 9);
        assert_eq!(m.header.source, me);
        assert_eq!((m.starting_boundary_hops, m.boundary_hops), (0, 0));
        assert_eq!(bytes[6] & 0x04, 0x04, "unicastFlag");
        assert_eq!(get(me, 9, false, 3, id::PORT_DATA_SET)[6] & 0x04, 0);
        assert_eq!(bytes[1], 0x02, "PTP 2.0");
    }
}
