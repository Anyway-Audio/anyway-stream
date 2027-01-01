// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-stream`: discover streams, check the PTP clock, receive to a WAV file,
//! and send a test tone.

// The Mac sound card command's parts; only macOS has the card, but they
// are built and tested everywhere.
mod card;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod card_report;
mod conformance;
mod delivery_report;
mod doctor;
mod join;
mod lines;
mod link;
mod link_status;
#[cfg(target_os = "macos")]
mod mac_card;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mapping;
mod phc;
mod ptp_audio;
mod ptp_query;
mod ptp_status;
mod ptp_sys;
mod rate_match;
mod receiver_watch;
mod record;
mod redundant;
mod strangers;
mod wav;

use std::error::Error;
use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyway_card_bridge::RateMismatch;
use anyway_dns::driver::{InterfaceChoice, Mdns, MdnsConfig};
use anyway_stream::am824::{Am824Counts, FallbackReason, PairReason, PairState, SequenceStatus};
use anyway_stream::anchor::ReceiveEvent;
use anyway_stream::browse::{Browser, Lookup, SessionKey, StreamEvent, Via};
use anyway_stream::capture::{self, CaptureSource, DEFAULT_CAPTURE_DELAY_MS};
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::describe_server::{
    self, Advertised, Catalogue, DescribeServer, Described, Prefix, ServerConfig, ServerStats,
};
use anyway_stream::follower::LockState;
use anyway_stream::net::{self, local_now_ns, LinkKind};
use anyway_stream::ordinary_clock::{
    ClockStatus, NotServing, PtpEvent, Role, COMPUTER_PRIORITY1, DEFAULT_PRIORITY,
};
use anyway_stream::playout::LinkOffset;
use anyway_stream::proto::dns;
use anyway_stream::proto::fmtp::{ChannelOrder, FormatParameters, TimestampMode};
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::sdp::{LeftOut, Limit, RefClock, Sdp, StreamInfo};
use anyway_stream::proto::text::shown;
use anyway_stream::ptp_condition::Purpose;
use anyway_stream::ptp_service::{
    pdelay_interval_refusal, DelayMechanism, GrandmasterQuality, HardwareRefusal,
    HardwareTimestamps, IdentityKey, PeerDelayStatus, PortIntervals, PtpConfig, PtpOptions,
    PtpProfile, PtpService, Timestamping,
};
use anyway_stream::ptp_unicast::{UnicastClients, UnicastState, UnicastStatus, UnicastTable};
use anyway_stream::receive_session::{
    play_allowance_ms, Health, OnSyncFailure, ReadCursor, ReceiveClock, ReceiveOptions,
    ReceiveSession, ReceiveTarget, ReceiverClass, RedundancyOptions, StreamDescription, Timing,
    Why, NETWORK_ALLOWANCE_MS, STREAM_ALLOWANCE_MS, STREAM_RECORD_BEHIND_MS,
};
use anyway_stream::receiver::ReceiverStats;
use anyway_stream::redescribe::DescriptionSource;
use anyway_stream::send_session::{
    self, PacketSource, SecondaryLeg, SendConfig, SendSession, Tone,
};
use anyway_stream::sleep::through_sleep_ns;
use anyway_stream_audio as audio;
use clap::{Parser, Subcommand, ValueEnum};
use lines::say;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// A card's cycle this far from its time means the clock or this machine
/// jumped.
const CARD_RESYNC_NS: i64 = 100_000_000;

static STOP: AtomicBool = AtomicBool::new(false);
/// Set from `--no-serve` once, before any PTP service starts.
static NO_SERVE: AtomicBool = AtomicBool::new(false);
/// The minorVersionPTP written when `--ptp-minor-version` is not given:
/// PTP 2.1.
const DEFAULT_PTP_MINOR_VERSION: u8 = 1;
/// Set from `--ptp-minor-version` once, before any PTP service starts.
static PTP_MINOR_VERSION: AtomicU8 = AtomicU8::new(DEFAULT_PTP_MINOR_VERSION);
/// Set from `--ptp-profile` and `--aes67-defaults` once, before any PTP
/// service starts ([`store_profile`]).
static PTP_PROFILE: AtomicU8 = AtomicU8::new(0);

/// Keeps the profile the flags chose for every PTP service started.
fn store_profile(profile: PtpProfile) {
    let code = match profile {
        PtpProfile::Aes67Defaults => 1,
        PtpProfile::St2059_2 => 2,
        PtpProfile::Ieee1588E2E => 3,
        PtpProfile::Ieee1588P2P => 4,
        _ => 0,
    };
    PTP_PROFILE.store(code, Ordering::Relaxed);
}

/// The profile [`store_profile`] kept: AES67 media unless set.
fn stored_profile() -> PtpProfile {
    match PTP_PROFILE.load(Ordering::Relaxed) {
        1 => PtpProfile::Aes67Defaults,
        2 => PtpProfile::St2059_2,
        3 => PtpProfile::Ieee1588E2E,
        4 => PtpProfile::Ieee1588P2P,
        _ => PtpProfile::Aes67Media,
    }
}
/// The election `--conformance` asks for, set once before any PTP service
/// starts: this program's unless set.
static PTP_ELECTION: std::sync::OnceLock<anyway_stream::ptp_service::Election> =
    std::sync::OnceLock::new();
/// Whether `receive` may time a stream that names PTP from its own
/// packets when there is no usable lock (`aes67.sync-fallback`), set from
/// `--conformance` once.
static SYNC_FALLBACK: AtomicBool = AtomicBool::new(true);
/// Whether `send` and `card` send what fell due while its thread was woken late
/// (`aes67.late-burst`), set from `--conformance` once.
static LATE_BURST: AtomicBool = AtomicBool::new(true);
/// [`LATE_BURST`], for `send` and for the sends of `card`.
fn late_burst() -> bool {
    LATE_BURST.load(Ordering::Relaxed)
}
/// Whether `send` and `card` send a stream whose packets are larger than
/// the interface takes (`st2110-10.fragments`), set from `--conformance`
/// once.
static FRAGMENTS: AtomicBool = AtomicBool::new(true);
/// [`FRAGMENTS`], for `send` and for the sends of `card`.
fn fragments() -> bool {
    FRAGMENTS.load(Ordering::Relaxed)
}
/// Whether `send` and `receive` send RTCP reports on a unicast stream, set
/// from `--rtcp` once.
static RTCP: AtomicBool = AtomicBool::new(true);
/// Whether `send` reports to a multicast group too (`--rtcp all`).
static RTCP_MULTICAST: AtomicBool = AtomicBool::new(false);
/// Set from `--ptp-management` once, before any PTP service starts.
static PTP_MANAGEMENT: AtomicBool = AtomicBool::new(true);

/// What `--ptp-management` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum OnOff {
    On,
    Off,
}

/// What `send --rtcp` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum SendRtcp {
    On,
    Off,
    All,
}

/// Set from `--ptp-on-link-only` once, before any PTP service starts.
static PTP_ON_LINK_ONLY: AtomicBool = AtomicBool::new(false);
/// Set from `--ptp-unicast-leader` once, before any PTP service starts.
static PTP_UNICAST_LEADERS: std::sync::OnceLock<UnicastTable> = std::sync::OnceLock::new();
/// Set from `--ptp-unicast-serve` and `--ptp-unicast-client` once.
static PTP_UNICAST_CLIENTS: std::sync::OnceLock<Option<UnicastClients>> =
    std::sync::OnceLock::new();
/// Set from `--ptp-max-step` once, before any PTP service starts, in
/// milliseconds; 0 when not given (the step guard off).
static PTP_MAX_STEP_MS: AtomicU64 = AtomicU64::new(0);
/// Set from `--ptp-hardware-timestamps` once: 0 auto, 1 off, 2 required.
static PTP_HARDWARE: AtomicU8 = AtomicU8::new(0);
/// Set from `--ptp-steer-card-clock` once.
static PTP_STEER_CARD: AtomicBool = AtomicBool::new(false);
/// Set from `--ptp-delay-mechanism` once: 0 the profile's, 1 E2E, 2 P2P.
static PTP_DELAY_MECHANISM: AtomicU8 = AtomicU8::new(0);
/// Set from `--ptp-pdelay-interval` once.
static PTP_PDELAY_LOG: std::sync::OnceLock<i8> = std::sync::OnceLock::new();
/// Set from `--priority1` (for a clock that only follows) and
/// `--priority2` once, before any PTP service starts.
static PTP_PRIORITIES: std::sync::OnceLock<(Option<u8>, Option<u8>)> = std::sync::OnceLock::new();
/// Set from `--ptp-announce-interval`, `--ptp-sync-interval`,
/// `--ptp-delay-req-interval` and `--ptp-announce-timeout` once.
static PTP_INTERVALS: std::sync::OnceLock<PortIntervals> = std::sync::OnceLock::new();

/// What `--ptp-delay-mechanism` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum DelayArg {
    /// The delay request-response mechanism: Delay_Req to the leader
    E2e,
    /// The peer delay mechanism: Pdelay_Req to the link's peer, on
    /// 224.0.0.107; answers the peer's whether following or serving
    P2p,
}

/// What `--ptp-hardware-timestamps` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum HardwareArg {
    /// Use the network card's stamps where it offers them and this
    /// program may use them; software stamps otherwise
    Auto,
    /// Software stamps only
    Off,
    /// The card's stamps only: do not start without them
    Required,
}

/// The PTP profiles `--ptp-profile` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ProfileArg {
    /// The AES67 media profile: domain 0 by default; serves when this
    /// machine's clock is the best on the network, or with --grandmaster
    Aes67,
    /// SMPTE ST 2059-2, follow only: domain 127 by default (0 to 127);
    /// the leader is dropped 3 of its stated Announce intervals after its
    /// last Announce; tried on loopback only, not against an ST 2059-2
    /// grandmaster
    #[value(name = "st2059-2")]
    St2059_2,
    /// IEEE 1588-2008's delay request-response default profile (J.3), at
    /// its defaults: domain 0, Syncs every second, Announces every 2 s,
    /// priority1 128, the delay request-response mechanism
    #[value(name = "1588-e2e")]
    Ieee1588E2E,
    /// IEEE 1588-2008's peer-to-peer default profile (J.4), at its
    /// defaults: as 1588-e2e, with the peer delay mechanism (a
    /// Pdelay_Req a second, --ptp-pdelay-interval)
    #[value(name = "1588-p2p")]
    Ieee1588P2P,
}

impl ProfileArg {
    fn profile(self) -> PtpProfile {
        match self {
            ProfileArg::Aes67 => PtpProfile::Aes67Media,
            ProfileArg::St2059_2 => PtpProfile::St2059_2,
            ProfileArg::Ieee1588E2E => PtpProfile::Ieee1588E2E,
            ProfileArg::Ieee1588P2P => PtpProfile::Ieee1588P2P,
        }
    }
}

/// What `--rate-mismatch` takes: what the card does about a stream at
/// another rate than its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum RateMismatchArg {
    /// keep: the card keeps its rate. On the bridge a stream at another
    /// rate is silent, with both rates. On the PipeWire cards PipeWire
    /// converts as today
    Keep,
    /// match: the first stream the card's clock can carry chooses the
    /// card's rate, once a run, if the card is not sending and offers that
    /// rate; a stream it cannot match is silent and says why. The Mac's
    /// card runs at 48000 Hz only
    Match,
}

impl From<RateMismatchArg> for RateMismatch {
    fn from(arg: RateMismatchArg) -> RateMismatch {
        match arg {
            RateMismatchArg::Keep => RateMismatch::Keep,
            RateMismatchArg::Match => RateMismatch::Match,
        }
    }
}

/// A network interface as `--interface` takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InterfaceArg {
    Address(Ipv4Addr),
    Name(String),
}

impl std::str::FromStr for InterfaceArg {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<InterfaceArg, String> {
        if let Ok(address) = text.parse() {
            return Ok(InterfaceArg::Address(address));
        }
        // A mistyped address is no name, nor is one of IPv6.
        let like_an_address =
            text.contains(':') || text.bytes().all(|b| b == b'.' || b.is_ascii_digit());
        if like_an_address || text.contains('/') {
            return Err("give the interface's IPv4 address, or its name such as eth0".into());
        }
        Ok(InterfaceArg::Name(text.into()))
    }
}

impl InterfaceArg {
    /// Its first IPv4 address now.
    fn address(&self) -> Result<Ipv4Addr> {
        match self {
            InterfaceArg::Address(address) => Ok(*address),
            InterfaceArg::Name(name) => net::interfaces()
                .into_iter()
                .find_map(|(known, address)| (known == *name).then_some(address))
                .ok_or_else(|| {
                    format!(
                        "no network interface {name} with an IPv4 address (see anyway interfaces)"
                    )
                    .into()
                }),
        }
    }

    /// Its name, whether it is there or not where a name was given.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn name(&self) -> Result<String> {
        match self {
            InterfaceArg::Address(address) => Ok(anyway_stream::foot::Foot::at(*address)?.name),
            InterfaceArg::Name(name) => Ok(name.clone()),
        }
    }
}

fn stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}

#[derive(Parser)]
#[command(name = "anyway", version, about = "AES67 audio over IP tools")]
struct Cli {
    /// The network interface to use: its address, or its name such as eth0
    /// (see `anyway interfaces`)
    #[arg(long, global = true, value_name = "ADDR|NAME")]
    interface: Option<InterfaceArg>,
    /// PTP domain [default: 0; 127 with --ptp-profile st2059-2, which
    /// takes 0 to 127]
    #[arg(long, global = true)]
    domain: Option<u8>,
    /// Serve as PTP grandmaster at --priority1 when no better clock is on
    /// the network, with an identity from the network card that is the
    /// same each run (only on a wired link). With --priority1 249 or
    /// less, taking over from any clock already serving steps the
    /// network's time to this machine's own. Without it this machine
    /// still serves whenever its clock is the best on the network: at
    /// priority1 250 with its true quality (class 248, accuracy unknown):
    /// any clock announcing priority1 249 or less leads it (a Dante unit
    /// measured at 249, a GPS-locked grandmaster at 128), and it leads one
    /// at 251 or more (simulated); on a wired link only, never on Wi-Fi;
    /// see --no-serve
    #[arg(long, global = true)]
    grandmaster: bool,
    /// Only follow PTP: never serve time, even when no leader is heard
    #[arg(long, global = true, conflicts_with = "grandmaster")]
    no_serve: bool,
    /// Election priority when --grandmaster is given; lower wins. The
    /// default, 250, is a computer's: behind any clock at 249 or less (a
    /// Dante unit measured at 249, devices left at 128); 248 or less
    /// leads such a Dante unit, 127 or less devices at 128 whatever their
    /// quality [default: 250; 128 with --aes67-defaults,
    /// --conformance strict and --ptp-profile 1588-e2e or 1588-p2p]
    #[arg(long, global = true)]
    priority1: Option<u8>,
    /// priority2, 0 to 255 (for `ptp`, `receive` and `send`): ranks clocks
    /// alike in priority1 and quality; lower wins [default: 128]
    #[arg(long, global = true, value_name = "N")]
    priority2: Option<u8>,
    /// PTP minor version written in every PTP message sent: 1 (the
    /// default) is IEEE 1588-2019, PTP 2.1; 0 is IEEE 1588-2008, PTP 2.0,
    /// for older gear that refuses 2.1. Messages of either are accepted
    /// whatever this is
    #[arg(long, global = true, value_name = "0|1",
          value_parser = clap::value_parser!(u8).range(0..=1))]
    ptp_minor_version: Option<u8>,
    /// PTP profile to follow by (for `ptp`, `receive` and `send`). With
    /// st2059-2 this machine only follows: --grandmaster is refused
    #[arg(long, global = true, value_enum, default_value_t = ProfileArg::Aes67)]
    ptp_profile: ProfileArg,
    /// Use exactly the AES67 media profile's default values (AES67 Annex
    /// A; for `ptp`, `receive` and `send`): priority1 128 (also when
    /// serving by quality), Announces every 2 s (logAnnounceInterval 1),
    /// a leader dropped 3 of its stated Announce intervals after its last
    /// (announceReceiptTimeout 3, no 6 s floor), domain 0, 8 Syncs a
    /// second, Delay_Req once a second. Without it this machine keeps its
    /// own defaults: priority1 250, Announces every second, a leader
    /// dropped 4 intervals and at least 6 s after its last
    ///
    /// Deprecated: it is `--conformance anyway,aes67.priority1=off,
    /// aes67.announce-interval=off,aes67.announce-timeout=off,
    /// ptp.foreign-window-floor=off`, said as a warning when given
    #[arg(long, global = true)]
    aes67_defaults: bool,
    /// How closely to keep to the standards (docs/conformance/README.md
    /// lists each departure and its switch): a level for all (`anyway`, the default, or `strict`), then overrides by
    /// standard (`aes67=strict`) or by departure (`ptp.serve-hold=on`),
    /// comma-separated. Overrides alone are over the default, so
    /// `aes67=strict` makes that standard strict, with those it builds on,
    /// and leaves the rest. Under `strict` the PTP
    /// election is the standard one, PTP runs with AES67 Annex A's
    /// default values, `send` says TSMODE and TSDELAY, `receive` only
    /// reports a sync failure, a sender woken late skips packets past
    /// AES67 7.5's limit, a send with packets larger than its interface
    /// takes is refused, and a flag that departs is refused (exit
    /// status 2) with the override that allows it. Said as a status line
    /// when given
    #[arg(long, global = true, value_name = "SPEC")]
    conformance: Option<String>,
    /// Answer PTP management messages (for `ptp`, `receive` and `send`):
    /// on by default, as AES67 and ST 2059-2 ask. Read-only: data sets
    /// are given, nothing can be changed, answers go by unicast to the
    /// asker and are rate-limited. Off for a network that blocks PTP
    /// management
    #[arg(long, global = true, value_enum, default_value_t = OnOff::On)]
    ptp_management: OnOff,
    /// Hear PTP only from addresses on the subnets of the interface's own
    /// addresses, or link-local ones (for `ptp`, `receive` and `send`).
    /// Off by default: a leader routed from another subnet is heard. PTP
    /// that came in on another interface is never heard
    #[arg(long, global = true)]
    ptp_on_link_only: bool,
    /// Follow the clock at this address, on a network that passes no
    /// multicast (for `ptp`, `receive` and `send`): give it up to 8 times
    /// to have a choice of clocks. The clock must serve by address (IEEE
    /// 1588-2019 16.1, unicast negotiation), and UDP ports 319 and 320
    /// must be open to and from it. This machine then neither hears nor
    /// sends PTP multicast, gives no time to other devices, and needs both
    /// PTP ports to itself: no other Anyway program or ptp4l beside it
    // The name up to 0.1.0-beta.17 is still taken.
    #[arg(long, alias = "ptp-unicast-master", global = true, value_name = "ADDR")]
    ptp_unicast_leader: Vec<std::net::IpAddr>,
    /// Give time to machines that ask for it by address, for a network
    /// that passes no multicast (for `ptp`, `receive` and `send`): while
    /// this machine's clock leads, those on its own subnet are served when
    /// they ask (up to 64), others only when listed with
    /// --ptp-unicast-client. The clock goes on by multicast beside it. No
    /// other Anyway program or ptp4l may run on this machine
    #[arg(long, global = true)]
    ptp_unicast_serve: bool,
    /// With --ptp-unicast-serve: serve the machine at this address too,
    /// beyond this machine's own subnet. Up to 32 times
    #[arg(
        long,
        global = true,
        value_name = "ADDR",
        requires = "ptp_unicast_serve"
    )]
    ptp_unicast_client: Vec<std::net::IpAddr>,
    /// Step guard (for `ptp`, `receive` and `send`): while the grandmaster
    /// stays the same, a jump in its time larger than this many
    /// milliseconds is not followed; the time held runs on and the jump is
    /// reported. Restart to follow it. Off by default: a real grandmaster's
    /// step is followed
    #[arg(long, global = true, value_name = "MS",
          value_parser = clap::value_parser!(u64).range(1..=3_600_000))]
    ptp_max_step: Option<u64>,
    /// Hardware timestamps (Linux: a card with a PTP hardware clock, such
    /// as a Raspberry Pi 5 or an Intel i210/i226): auto uses them where the
    /// card offers them and this program may set the card up (cap_net_admin,
    /// or set up beforehand) and read /dev/ptpN
    #[arg(long, global = true, value_enum, default_value = "auto")]
    ptp_hardware_timestamps: HardwareArg,
    /// Steer the card's PTP hardware clock to the time followed, and take
    /// the media clock from it once held there (needs write access to
    /// /dev/ptpN; do not use while ptp4l or phc2sys steers it)
    #[arg(long, global = true)]
    ptp_steer_card_clock: bool,
    /// How PTP measures the path delay (for `ptp`, `receive` and `send`):
    /// e2e asks the leader (Delay_Req), p2p measures the link to the peer
    /// (Pdelay_Req) and answers the peer's. Every device on a link must
    /// use the same one: a p2p follower of an e2e leader never locks
    /// [default: e2e; p2p with --ptp-profile 1588-p2p]
    #[arg(long, global = true, value_enum)]
    ptp_delay_mechanism: Option<DelayArg>,
    /// With p2p: a Pdelay_Req every 2^LOG seconds, 0 (every second, the
    /// default) to 5 (every 32 s); under st2059-2 the Sync interval (the
    /// default) to 5 more, so -3 to 2 with its default Sync interval
    #[arg(long, global = true, value_name = "LOG", allow_negative_numbers = true,
          value_parser = clap::value_parser!(i8).range(-7..=5))]
    ptp_pdelay_interval: Option<i8>,
    /// Announces every 2^LOG seconds when serving: 0 to 4 under aes67
    /// (AES67-2018 A.2.2) and 1588-e2e or 1588-p2p (IEEE 1588-2008 J.3.2,
    /// J.4.2). Under st2059-2, where this machine only follows, -3 to 1: the
    /// interval its data sets say, and which strict counts time-outs in
    /// [default: the profile's]
    #[arg(long, global = true, value_name = "LOG", allow_negative_numbers = true)]
    ptp_announce_interval: Option<i8>,
    /// Syncs every 2^LOG seconds when serving: -4 to 1 under aes67, -1 to
    /// 1 under 1588-e2e or 1588-p2p, -7 to -1 under st2059-2 (as above)
    /// [default: the profile's]
    #[arg(long, global = true, value_name = "LOG", allow_negative_numbers = true)]
    ptp_sync_interval: Option<i8>,
    /// The Delay_Req interval stated to followers when serving
    /// (logMinDelayReqInterval), 2^LOG seconds: -3 to 5 and the Sync
    /// interval's to 5 more under aes67, 0 to 5 under 1588-e2e or
    /// 1588-p2p [default: the profile's]
    #[arg(long, global = true, value_name = "LOG", allow_negative_numbers = true)]
    ptp_delay_req_interval: Option<i8>,
    /// A leader is lost N of its Announce intervals after its last, and
    /// this machine listens N of its own before it serves
    /// (announceReceiptTimeout), 2 to 10 [default:
    /// the profile's]
    #[arg(long, global = true, value_name = "N")]
    ptp_announce_timeout: Option<u8>,
    /// This machine's PTP clock identity, as eight hex bytes
    /// (02-00-00-FF-FE-00-00-01). By default it comes from the network
    /// card when --grandmaster is given, so it is the same on every run
    /// (--grandmaster serves on a wired link only; elsewhere the identity
    /// is made up for the run); set it to run two such clocks on one
    /// machine
    #[arg(long, global = true)]
    clock_id: Option<String>,
    /// Find streams without multicast: ask a DNS server for the RAVENNA
    /// sessions listed in this domain (such as audio.example.com). SAP
    /// and multicast DNS are then not used
    #[arg(long, global = true)]
    dns_domain: Option<String>,
    /// The DNS server to ask, as an address or address:port (default:
    /// the one this machine uses)
    #[arg(long, global = true)]
    dns_server: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// A part installed beside this command: `anyway route ...` runs
    /// `anyway-route ...` (Anyway Route), `anyway control ...` runs
    /// `anyway-control` (Anyway Control), found on PATH
    #[command(external_subcommand)]
    Part(Vec<OsString>),
    /// List the network interfaces that can be used, each with its link (wired, wifi or unknown)
    Interfaces,
    /// List the sound card inputs and outputs
    Devices,
    /// List the streams announced on the network
    Discover {
        /// How long to listen, in seconds of real time (any time the
        /// machine sleeps counts); devices repeat announcements about every
        /// 30 s
        #[arg(long, default_value_t = 35)]
        seconds: u64,
    },
    /// Check this computer and its network for the usual audio-over-IP
    /// problems, and print a plain report: each check OK, WARN, FAIL or
    /// SKIP (not checked), with a fix. Exit status 0 when nothing is
    /// wrong, 3 with a warning, 4 with a failure. It joins one test group
    /// and sends a small packet to it each second, asks for RAVENNA
    /// sessions as `discover` does, and otherwise only listens: no PTP is
    /// sent and no setting is changed, unless --stamp-test is given
    Doctor {
        /// Listen this many seconds of real time, 1 to 600 [default: 5;
        /// 130 with --long]
        #[arg(long, conflicts_with = "long",
              value_parser = clap::value_parser!(u64).range(1..=600))]
        seconds: Option<u64>,
        /// Listen 130 s: long enough for an IGMP querier, which asks every
        /// 125 s by default, and for devices' SAP announcements (about
        /// every 30 s)
        #[arg(long)]
        long: bool,
        /// Print the report as one JSON object on standard output
        #[arg(long)]
        json: bool,
        /// Also test the network card's stamps of what it sends (Linux, a
        /// card with a PTP clock): sends 160 PTP Delay_Reqs in 10 s on a
        /// domain nobody uses, never 0, and tells how late the slowest stamp
        /// came and how many did not. Says first what it sends, puts the
        /// card's setting back, and refuses while a PTP program runs, or
        /// may, on the card or the card's stamps are on. Listens 5 s or more
        /// first; exit status 3 or more when the test was not made
        #[arg(long)]
        stamp_test: bool,
    },
    /// Steer clocks with a card's PTP hardware clock (Linux): the system
    /// clock from the card's (`sys`), the card's from a GNSS receiver's
    /// pulse (`gnss`), or measure them (`offset`). No PTP is served
    Phc {
        #[command(subcommand)]
        command: phc::PhcCommand,
    },
    /// Follow the PTP grandmaster and report how well
    #[command(args_conflicts_with_subcommands = true)]
    Ptp {
        /// Stop after this many seconds of real time, any time the machine
        /// sleeps included (default: until Ctrl-C)
        #[arg(long)]
        seconds: Option<u64>,
        /// Also print one line a second of measurements, as key=value
        /// pairs, for a script (the offset of the last Sync from the time
        /// followed, the path delay, the jitter, and the card's, when its
        /// stamps are used)
        #[arg(long)]
        measure: bool,
        /// Give this network's time to another one this computer stands in,
        /// by the interface with this address; nothing heard there reaches
        /// the clock here. Given again, it leads several, up to 8, which all
        /// have one time. Off unless given. Look first with `anyway
        /// ptp-look`. Questions are answered with yes or no on standard
        /// input. Linux so far
        #[arg(long, value_name = "ADDR")]
        lead_on: Vec<Ipv4Addr>,
        /// Ask before the time of the networks led jumps by more than 1 ms,
        /// after the first time. Without it that is asked only when this
        /// network's clock came back worse than it was, or for its third
        /// jump within 10 minutes
        #[arg(long, requires = "lead_on")]
        lead_ask: bool,
        /// Nobody is there to answer: never ask about a jump
        #[arg(long, requires = "lead_on", conflicts_with = "lead_ask")]
        lead_unattended: bool,
        /// Do not list the clocks the time came through (for tests, and for
        /// a device that cannot bear it)
        #[arg(long, requires = "lead_on", hide = true)]
        lead_no_path_trace: bool,
        /// Do not leave a grandmaster for its steps (for tests)
        #[arg(long, requires = "lead_on", hide = true)]
        lead_no_step_rule: bool,
        #[command(subcommand)]
        query: Option<PtpCommand>,
    },
    /// Look at the PTP clocks of two networks this computer stands in, the
    /// one of --interface and the one of --lead-on: who leads in each, how
    /// far their times are apart, and which clock the second would follow if
    /// it were given the first's time. Listens for 6 s or more and sends no
    /// PTP message. Linux so far
    PtpLook {
        /// Address of the interface in the second network
        #[arg(long, value_name = "ADDR")]
        lead_on: Ipv4Addr,
    },
    /// Receive a stream and report its health, optionally recording it
    Receive {
        /// Part of the stream's announced name
        stream: Option<String>,
        /// Read the stream's description from an SDP file instead
        #[arg(long)]
        sdp: Option<PathBuf>,
        /// Fetch the stream's description from its device instead, with
        /// no searching: `rtsp://DEVICE/by-name/SESSION`
        #[arg(long)]
        rtsp: Option<String>,
        /// Record to this WAV file: 24-bit PCM, or 32-bit float for an F32
        /// stream (see --record-format)
        #[arg(long)]
        wav: Option<PathBuf>,
        /// What --wav holds: pcm24 (clipped at full scale) or f32 (every
        /// sample as received). Default: f32 for an F32 stream, else pcm24
        #[arg(long, value_name = "FORMAT", value_parser = ["pcm24", "f32"], requires = "wav")]
        record_format: Option<String>,
        /// Stop after this many seconds of real time, any time the machine
        /// sleeps included (default: until Ctrl-C)
        #[arg(long)]
        seconds: Option<u64>,
        /// Delay from a sample's timestamp to its playout (default: 10; when
        /// playing, the sound card's own delay, measured, plus 5 and the
        /// packet's length). Raised when playing if the card or the
        /// network needs more. At most 2000
        #[arg(long, value_parser = link_offset_ms)]
        link_offset_ms: Option<f64>,
        /// Play the stream on the default sound card output
        #[arg(long)]
        play: bool,
        /// Play on this output: an id, or part of a name that fits one device (see `anyway devices`)
        #[arg(long)]
        device: Option<String>,
        /// Time the stream from its own packets and ignore PTP: for Wi-Fi.
        /// The delay is steady but not tied to the network's clock
        #[arg(long)]
        stream_clock: bool,
        /// With the stream clock, follow changes in the network's delay ten
        /// times more slowly
        #[arg(long)]
        hold_delay: bool,
        /// What to do when a stream timed by PTP turns out to have a sender
        /// whose clock is not this network's PTP time (its packets drift
        /// against it by more than 10 ppm, the floor moved more than 2 ms,
        /// over two minutes): "retime" times it from its own packets from
        /// then on, until its description changes; "report" only says so
        /// [default: retime; report under --conformance strict]
        #[arg(long, value_name = "WHAT", value_parser = ["retime", "report"])]
        sync_failure: Option<String>,
        /// Make a sound card in PipeWire that programs can record the
        /// stream from, clocked by the stream; the card takes this name
        /// (Linux, in builds with the `pipewire` feature). It asks for the
        /// stream's rate; when PipeWire's graph runs at another rate
        /// PipeWire resamples, and the status line says so
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "Anyway in", conflicts_with_all = ["play", "device"])]
        card: Option<String>,
        /// With --card, how long each of the card's cycles is
        #[arg(long, value_name = "MS", default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=20))]
        card_cycle_ms: u32,
        /// Let samples beyond full scale through to a float sound card
        /// (--play, --device, --card) unclamped, for a card with headroom.
        /// Refused for a card of integer samples, which is always clamped
        /// to its full scale
        #[arg(long)]
        card_headroom: bool,
        /// Tell the sender of a unicast stream every 5 s or so that it is
        /// received (RTCP receiver reports), so that it stops when this
        /// ends. off: tell it nothing
        #[arg(long, value_enum, default_value_t = OnOff::On)]
        rtcp: OnOff,
        /// With --card: what the card does when PipeWire's graph runs at
        /// another rate. keep (the default): PipeWire converts. match: the
        /// card is made with node.force-rate at the stream's rate when nothing else
        /// uses PipeWire, and PipeWire converts as under keep when it
        /// cannot (said why)
        #[arg(long, value_enum)]
        rate_mismatch: Option<RateMismatchArg>,
        /// With --card and --rate-mismatch match: move PipeWire's graph
        /// even though other programs use it (they are named at start).
        /// PipeWire's own clock.force-rate setting still wins
        #[arg(long)]
        force_shared_rate: bool,
        /// For a stream sent twice (SMPTE ST 2022-7, a=group:DUP in its
        /// description): the interface its second leg (and any later leg)
        /// comes in on. Without it every leg is received on --interface
        /// (two groups on one network). Each packet is played from
        /// whichever leg brings it first. PTP runs on --interface only.
        /// Tested on loopback, Anyway Stream to Anyway Stream only
        #[arg(long, value_name = "ADDR")]
        secondary_interface: Option<Ipv4Addr>,
        /// For a stream sent twice: receive its first leg alone, as
        /// before ST 2022-7
        #[arg(long, conflicts_with = "secondary_interface")]
        primary_only: bool,
        /// For a stream sent twice: the receiver class (ST 2022-7 clause
        /// 7), the largest difference between the legs' delays ridden
        /// through: a, 10 ms (also meets d's 150 µs); b, 50 ms. The network
        /// is allowed 10 ms more than the class's bound, fixed at the start
        #[arg(long, value_name = "CLASS", default_value = "a", value_parser = ["a", "b", "d"])]
        redundancy_class: String,
    },
    /// Record many channels of several streams, each channel to a WAV file of
    /// its own: all begin at the same sample and are equally long, so they
    /// line up in an audio editor. Gaps are silence of the exact length,
    /// listed in recording.txt and marked in the files. Exit status 0 when
    /// nothing is missing, 3 when something is, 1 when it could not record
    Record(record::Args),
    /// Send a test tone, a sound card input or a PipeWire card as an
    /// announced stream (by default L24, 48 kHz, 1 ms packets)
    Send {
        /// Announced stream name
        #[arg(long, default_value = "Anyway tone")]
        name: String,
        /// Multicast group (default: 239.69.x.y from this machine's address),
        /// or a unicast address (ST 2110-10 clause 6.5): a stream to a
        /// unicast address is not announced over SAP; see --sdp-out
        #[arg(long)]
        dest: Option<Ipv4Addr>,
        #[arg(long, default_value_t = 5004)]
        port: u16,
        /// How many routers the stream's packets may pass, 1 to 255 (1:
        /// none) [default: 32 to a multicast group; the system's own,
        /// usually 64, to a unicast address]
        #[arg(long, value_name = "HOPS", value_parser = clap::value_parser!(u8).range(1..))]
        ttl: Option<u8>,
        #[arg(long, default_value_t = 2)]
        channels: u16,
        /// Sample rate in Hz: 44100, 48000, 88200, 96000, 176400 or 192000,
        /// for a tone, --input and --card alike. Other than 48000 tested
        /// on loopback only, not against hardware
        #[arg(long, default_value_t = 48_000)]
        rate: u32,
        /// Sample encoding: L16, L24, L20, AM824 or F32 (either case). L20
        /// is RFC 3190, not AES67: AES67 and ST 2110-30 receivers may
        /// refuse it. AM824 is ST 2110-31 (AES3): whole AES3 signals (an
        /// even --channels), at 44.1, 48 or 96 kHz, in 1 ms or 125 µs
        /// packets. F32 is Anyway Stream's 32-bit float (`x.anyway-F32`),
        /// Anyway Stream to Anyway Stream only; other makers' gear will refuse it.
        /// Each has its own payload type unless --payload-type is given
        #[arg(long, default_value = "L24", value_parser = ["L16", "L24", "L20", "AM824", "F32", "l16", "l24", "l20", "am824", "f32", "x.anyway-F32", "x.paradiso-F32"])]
        encoding: String,
        /// RTP payload type, 96 to 127 (default: 97 for L16 and L24, 120
        /// for L20, 121 for AM824, 122 for F32)
        #[arg(long, value_name = "PT", value_parser = clap::value_parser!(u8).range(96..=127))]
        payload_type: Option<u8>,
        /// Packet time as AES67 names it, in µs: 125, 250, 333, 1000 or
        /// 4000 (at 44.1 kHz, 1000 is 48 frames, about 1.088 ms)
        #[arg(long, value_name = "US", default_value_t = 1000)]
        packet_time: u32,
        /// Tone frequency in Hz
        #[arg(long, default_value_t = 1000.0)]
        tone: f64,
        /// Tone level in dBFS
        #[arg(long, default_value_t = -20.0, allow_negative_numbers = true)]
        level: f64,
        /// Send without a PTP leader, timed by this machine's clock
        #[arg(long)]
        free_run: bool,
        /// Send the default sound card input instead of a tone. It is
        /// opened at --rate when it offers it; else at its own rate, and
        /// resampled (said at start)
        #[arg(long)]
        input: bool,
        /// Send this input: an id, or part of a name that fits one device (see `anyway devices`)
        #[arg(long)]
        input_device: Option<String>,
        /// How long after capture a sample is sent; must cover the sound
        /// card's block size
        #[arg(long, default_value_t = DEFAULT_CAPTURE_DELAY_MS)]
        capture_delay_ms: f64,
        /// Send what programs play to a sound card made in PipeWire and
        /// clocked by the network; the card takes this name (Linux, in
        /// builds with the `pipewire` feature). It asks for --rate; when
        /// PipeWire's graph runs at another rate PipeWire resamples, and
        /// the status line says so
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "Anyway")]
        card: Option<String>,
        /// With --card, how long each of the card's cycles is: the time
        /// a program playing to it has to produce its audio, and delay
        /// added to it. 1 leaves a program no room to wake late
        #[arg(long, value_name = "MS", default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=20))]
        card_cycle_ms: u32,
        /// With --card: what the card does when PipeWire's graph runs at
        /// another rate. keep (the default): PipeWire converts. match: the
        /// card is made with node.force-rate at --rate when nothing else
        /// uses PipeWire, and PipeWire converts as under keep when it
        /// cannot (said why)
        #[arg(long, value_enum)]
        rate_mismatch: Option<RateMismatchArg>,
        /// With --card and --rate-mismatch match: move PipeWire's graph
        /// even though other programs use it (they are named at start).
        /// PipeWire's own clock.force-rate setting still wins
        #[arg(long)]
        force_shared_rate: bool,
        /// Stop after this many seconds of real time, any time the machine
        /// sleeps included (default: until Ctrl-C)
        #[arg(long)]
        seconds: Option<u64>,
        /// Send every packet a second time, on a second leg from this
        /// interface address (SMPTE ST 2022-7), announced as one
        /// duplicated stream. PTP runs on --interface only. Tested on
        /// loopback, Anyway Stream to Anyway Stream only
        #[arg(long, value_name = "ADDR")]
        secondary_interface: Option<Ipv4Addr>,
        /// The second leg's destination: a multicast group (default:
        /// 239.69.x.y from its address), or a unicast address when --dest
        /// is one too (one leg multicast and the other unicast is
        /// refused). Without --secondary-interface the second leg is sent
        /// from --interface, and then needs a destination of its own
        /// (another port is not enough: ST 2110-10 clause 8.5)
        #[arg(long, value_name = "GROUP")]
        secondary_dest: Option<Ipv4Addr>,
        /// The second leg's port (default: --port)
        #[arg(long, value_name = "PORT")]
        secondary_port: Option<u16>,
        /// Write the stream's description (SDP) to this file, or to
        /// standard output for `-`, when the stream starts and again at
        /// each new version (a new grandmaster, or its time becoming or
        /// ceasing to be traceable). A file is replaced whole
        /// (written beside it, then renamed over it). With `-` standard
        /// output carries the description only, and the status lines go
        /// to standard error. For a receiver given the description by
        /// hand, such as with `receive --sdp`
        #[arg(long, value_name = "FILE")]
        sdp_out: Option<std::path::PathBuf>,
        /// Declare how the channels group, in an a=fmtp line (SMPTE ST
        /// 2110-30 clause 6.2.2): grouping symbols separated by commas,
        /// first channel first, covering every channel: M (mono), DM (dual
        /// mono), ST (stereo), LtRt, 51, 71, 222, SGRP, AES3 (AM824 only), or Unn for nn
        /// channels of no defined group (U01 to U64). For example ST, or
        /// 51,ST for 8 channels. Not declared by default (receivers then
        /// take every channel as undefined)
        #[arg(long, value_name = "ORDER", value_parser = parse_channel_order)]
        channel_order: Option<ChannelOrder>,
        /// Say in an a=fmtp line that the timestamps are made anew when
        /// sent (TSMODE=NEW) and the transmission delay (TSDELAY, in µs:
        /// the packet time, and with --input the capture delay too)
        /// (SMPTE ST 2110-10 clause 8.7). Not with --card. Not said by
        /// default (receivers then presume NEW)
        #[arg(long)]
        timestamp_mode: bool,
        /// Name the PTP grandmaster only. By default a stream timed by a
        /// grandmaster whose time is traceable (PTP timescale,
        /// timeTraceable, accuracy 250 ns or better) is described by the
        /// grandmaster and then, on a second ts-refclk line, as traceable,
        /// as SMPTE ST 2110-10 clause 8.2 requires
        #[arg(long)]
        name_grandmaster: bool,
        /// With a unicast --dest: what is done when its receiver is gone
        /// (AES67-2023 clause 6.3). One never heard is sent to all the
        /// same, with a warning, unless --conformance is strict
        #[arg(long, value_enum, value_name = "WHAT", default_value_t)]
        keep_alive: receiver_watch::KeepAliveArg,
        /// With a unicast --dest: send RTCP reports to the port after
        /// --port every 5 s or so, which a receiver of Anyway Stream
        /// answers. off: for a receiver that uses that port for another
        /// stream. all: to a multicast group too (sender reports, AES67-2023
        /// clause 6.3), for a receiver that needs them
        #[arg(long, value_enum, default_value_t = SendRtcp::On)]
        rtcp: SendRtcp,
        /// Serve the stream's description (SDP) on this machine's
        /// --interface address, at /sdp/SESSION-ID.sdp and
        /// /by-name/NAME, over HTTP (GET) and RTSP (DESCRIBE) alike,
        /// both on --sdp-port (ST 2110-10 clause 8.1); and list the stream
        /// the RAVENNA way, as an _rtsp._tcp service of subtype
        /// _ravenna_session over multicast DNS on that interface. Only
        /// loopback, that interface's subnet and --sdp-allow may connect.
        /// Off by default
        #[arg(long)]
        serve_sdp: bool,
        /// The TCP port --serve-sdp listens on, for HTTP and RTSP alike
        /// (554, RTSP's own, needs the privilege to bind it)
        #[arg(
            long,
            value_name = "PORT",
            default_value_t = 8554,
            requires = "serve_sdp"
        )]
        sdp_port: u16,
        /// Let --serve-sdp answer this address or prefix too (such as
        /// 203.0.113.0/24; /8 or longer), besides loopback and the
        /// interface's subnet. May be given more than once
        #[arg(long, value_name = "PREFIX", requires = "serve_sdp")]
        sdp_allow: Vec<Prefix>,
    },
    /// Carry audio between two sites over a private network or a VPN
    /// (Tailscale, WireGuard): one end listens, the other calls, and audio
    /// goes either way or both. Lost packets are asked for again, and the
    /// delay is chosen from the line and held. Public internet addresses
    /// are refused: the link does not encrypt yet. No PTP, announcements or
    /// control cross it. See docs/linking-sites.md
    Link {
        #[command(subcommand)]
        command: link::LinkCommand,
    },
    /// Put streams on the Mac sound card's inputs and send its outputs,
    /// with the card on the network's clock (macOS)
    ///
    /// Needs the Anyway Card plug-in, which `cargo install` does not
    /// provide. In a clone of the repository run macos-driver/build.sh, then
    /// sudo macos-driver/install.sh (it restarts Core Audio). Then, for
    /// example: anyway card --send "Mac Out@1-2". The whole of it is in
    /// macos-driver/docs/sound-card.md.
    Card {
        /// A mapping file (TOML) of the streams and the card's size
        #[arg(long)]
        file: Option<PathBuf>,
        /// Receive a stream onto input channels: "NAME@1-8" (repeatable)
        #[arg(long, value_name = "NAME@CHANNELS")]
        receive: Vec<String>,
        /// Send output channels as a stream: "NAME@1-2" (repeatable)
        #[arg(long, value_name = "NAME@CHANNELS")]
        send: Vec<String>,
        /// The card's input channels (default: as it is, grown to fit)
        #[arg(long)]
        inputs: Option<u32>,
        /// The card's output channels (default: as it is, grown to fit)
        #[arg(long)]
        outputs: Option<u32>,
        /// Run without waiting for a PTP leader: sends are timed by this
        /// Mac's clock until PTP locks, then the card moves to PTP and the
        /// sends are announced again with the PTP clock
        #[arg(long)]
        free_run: bool,
        /// Time received streams from their own packets and ignore PTP: for
        /// Wi-Fi, and for receive-only use: with any --send the card is on
        /// PTP or this Mac's clock and every receive stays silent. PTP stays
        /// off (unless sends need it), so a leader that appears later does
        /// not take the card's clock
        #[arg(long)]
        stream_clock: bool,
        /// With the stream clock, follow changes in the network's delay ten
        /// times more slowly
        #[arg(long)]
        hold_delay: bool,
        /// Delay from a received sample's timestamp to the card's input
        /// (default: 10, or 250 when timed from the stream's packets; at
        /// least 5: less is raised to 5, and said so at start)
        #[arg(long)]
        link_offset_ms: Option<f64>,
        /// Stop after this long (default: until Ctrl-C)
        #[arg(long)]
        seconds: Option<u64>,
        /// Let samples beyond full scale through to the card's inputs
        /// unclamped (the card takes floats; by default they are clamped
        /// to full scale)
        #[arg(long)]
        card_headroom: bool,
        /// What the card does about a stream at another rate than its own
        /// [default: keep; or the mapping file's rate_mismatch]
        #[arg(long, value_enum)]
        rate_mismatch: Option<RateMismatchArg>,
        /// For the PipeWire cards only: refused here
        #[arg(long)]
        force_shared_rate: bool,
    },
}

#[derive(Subcommand)]
enum PtpCommand {
    /// Keep the system clock (CLOCK_REALTIME) on the PTP leader's time,
    /// as ptp4l -S does on a machine whose network card has no PTP
    /// hardware clock (software timestamps, or the card's where it has
    /// them). Follows only: never announces, never serves. Follows
    /// --domain (default 0) on --interface. Steering needs CAP_SYS_TIME
    /// and refuses while chronyd, ntpd, systemd-timesyncd, phc2sys,
    /// timemaster or another steering program runs, unless --alongside;
    /// --observe measures and steers nothing. See docs/ptp-sys.md
    Sys(ptp_sys::PtpSysArgs),
    /// Whether the PTP clocks of Anyway that run on this computer are ready,
    /// and why not: `ptp`, `ptp sys`, and the clock of `receive`, `send` and
    /// `link --ptp`. Exit status 0 when ready, 3 when not, 1 when no clock runs
    /// or one does not answer. --interface and --domain choose among several
    Status(ptp_status::StatusArgs),
    /// Let the network card's clock follow the audio leader, from every start
    /// of the computer, for programs that read that clock: PipeWire's AES67,
    /// Inferno. NTP keeps the time of day. Linux with systemd, and a card
    /// with a clock, as in a Raspberry Pi 5. Without a word after it, it
    /// looks, says what it would do and changes nothing. See
    /// docs/ptp-audio.md
    Audio(ptp_audio::AudioArgs),
    /// Ask PTP clocks for their data sets with PTP management GETs, as a
    /// management node does (IEEE 1588 clause 15), and print each clock's
    /// answers. Read-only: GET only, never SET or COMMAND; serves no time.
    /// Asks --domain (default 0) through --interface
    Query {
        /// The data sets to ask for, one or more
        #[arg(value_enum, num_args = 0.., default_values_t = [ptp_query::DataSet::All])]
        what: Vec<ptp_query::DataSet>,
        /// Ask one clock at this address (ADDR or ADDR:PORT, port 320 by
        /// default) instead of the PTP group 224.0.1.129
        #[arg(long, value_name = "ADDR[:PORT]")]
        to: Option<String>,
        /// How long to wait for answers, in milliseconds
        #[arg(long, value_name = "MS", default_value_t = 1000,
              value_parser = clap::value_parser!(u64).range(1..=60_000))]
        timeout_ms: u64,
        /// Print the answers as one JSON object on standard output
        #[arg(long)]
        json: bool,
    },
}

/// The stack the command runs on. Windows gives the main thread 1 MiB, and a
/// debug build of the command line (a long `match` over every command, and
/// the parser of every flag) needs more than that before it has read an
/// argument: `anyway.exe --version` overflowed it. The other systems give
/// 8 MiB. A release build was well under.
const STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() {
    // `exit` is called from the thread itself; a panic there ends the process
    // as it would on the main thread (status 101, the message already said).
    let ran = std::thread::Builder::new()
        .name("main".into())
        .stack_size(STACK_BYTES)
        .spawn(command);
    match ran.map(|thread| thread.join()) {
        Ok(Ok(())) => {}
        Ok(Err(_)) => std::process::exit(101),
        Err(error) => {
            lines::last_words(format!("error: cannot start the command's thread: {error}"));
            std::process::exit(1);
        }
    }
}

fn command() {
    let cli = Cli::parse();
    let _ = ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed));
    if let Err(error) = run(cli) {
        // A command line `--conformance` refuses: said as the setting
        // says it, exit status 2 (Anyway Base's docs/design/conformance.md, 3.3).
        if let Some(refused) = error.downcast_ref::<conformance::Refused>() {
            lines::last_words(refused.to_string());
            std::process::exit(2);
        }
        lines::last_words(format!("error: {error}"));
        std::process::exit(1);
    }
    lines::finish_said();
}

/// The departures the command line's flags switch on, for
/// [`conformance::choose`].
fn conformance_flags(cli: &Cli) -> conformance::Flags {
    let mut flags = conformance::Flags {
        management_off: cli.ptp_management == OnOff::Off,
        step_guard: cli.ptp_max_step.is_some(),
        p2p: cli.ptp_profile == ProfileArg::Aes67 && cli.ptp_delay_mechanism == Some(DelayArg::P2p),
        lead_on: matches!(
            &cli.command,
            Command::Ptp { lead_on, .. } if !lead_on.is_empty()
        ),
        ..conformance::Flags::default()
    };
    match &cli.command {
        Command::Receive {
            stream_clock,
            sync_failure,
            ..
        } => {
            flags.no_ptp = *stream_clock;
            flags.sync_failure_retime = sync_failure.as_deref() == Some("retime");
        }
        Command::Record(args) => flags.no_ptp = args.stream_clock(),
        Command::Send {
            free_run,
            name_grandmaster,
            keep_alive,
            ..
        } => {
            flags.no_ptp = *free_run;
            flags.name_grandmaster = *name_grandmaster;
            flags.never_stops = *keep_alive != receiver_watch::KeepAliveArg::Stop;
        }
        Command::Ptp {
            query: Some(PtpCommand::Sys(args)),
            ..
        } => {
            flags.ptp_sys = true;
            flags.allow_list = args.has_allow_list();
        }
        _ => {}
    }
    flags
}

/// Resolves `--conformance` (and the deprecated `--aes67-defaults`) for
/// the command line, says what it gives, and sets what it asks of the
/// commands into `cli`.
fn apply_conformance(cli: &mut Cli) -> Result<conformance::Choice> {
    if cli.aes67_defaults {
        say!("{}", conformance::aes67_defaults_warning());
    }
    let setting = conformance::setting(cli.conformance.as_deref(), cli.aes67_defaults)?;
    let given = cli.conformance.is_some() || cli.aes67_defaults;
    let mut choice = conformance::choose(&setting, conformance_flags(cli), given)?;
    if choice.annex_a && cli.ptp_profile == ProfileArg::Aes67 {
        cli.aes67_defaults = true;
    }
    match &mut cli.command {
        Command::Receive { sync_failure, .. } if sync_failure.is_none() => {
            let word = if choice.sync_failure_report {
                "report"
            } else {
                "retime"
            };
            *sync_failure = Some(word.to_string());
        }
        Command::Send {
            timestamp_mode,
            card,
            ..
        } if choice.timestamp_mode => {
            // A card's delay to the send is not known (TSDELAY): there
            // st2110-10.tsmode stays as it is, residual in the status line
            // and said below.
            if card.is_none() {
                *timestamp_mode = true;
            } else {
                choice.timestamp_mode = false;
                choice
                    .stays
                    .insert(anyway_stream::conformance::id("st2110-10.tsmode"));
                say!(
                    "Conformance: with --card, TSMODE and TSDELAY are not said \
                     (st2110-10.tsmode stays on): the card's delay to the send is not known"
                );
            }
        }
        _ => {}
    }
    if choice.given {
        say!("{}", choice.status_line());
        let runs_ptp = matches!(
            cli.command,
            Command::Ptp { .. }
                | Command::Receive { .. }
                | Command::Record(_)
                | Command::Send { .. }
                | Command::Card { .. }
        );
        let card = matches!(cli.command, Command::Card { .. });
        for warning in choice.warnings(runs_ptp.then(|| cli_profile(cli)), card) {
            say!("{warning}");
        }
    }
    Ok(choice)
}

/// One line of `anyway interfaces`: the name, the address, and the kind
/// of link as one word (`wired`, `wifi` or `unknown`), two spaces apart.
fn interface_line(name: &str, address: Ipv4Addr, kind: net::LinkKind) -> String {
    let word = match kind {
        net::LinkKind::Wired => "wired",
        net::LinkKind::Wireless => "wifi",
        // `Absent` (the address went away since it was listed) and any
        // kind added later are not known to be either.
        _ => "unknown",
    };
    format!("{name}  {address}  {word}")
}

/// `anyway NAME ARGS...`: runs `anyway-NAME ARGS...` from PATH, with this
/// process's standard streams, and exits with its status. A part has its own
/// options; none of this command's are passed on, so options given before
/// the part's name are refused rather than dropped.
fn run_part(args: &[OsString]) -> Result<()> {
    let name = args[0].to_string_lossy();
    let program = format!("anyway-{name}");
    let given = std::env::args_os().count();
    if given > args.len() + 1 {
        return Err(format!(
            "options before `{name}` are not passed to `{program}`: put them after `{name}`, \
             where the part reads them"
        )
        .into());
    }
    match std::process::Command::new(&program)
        .args(&args[1..])
        .status()
    {
        Ok(status) => {
            lines::finish_said();
            std::process::exit(status.code().unwrap_or(1))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let near = <Cli as clap::CommandFactory>::command()
                .get_subcommands()
                .map(|c| c.get_name().to_string())
                .find(|c| is_near(c, &name));
            let hint = near
                .map(|c| format!("; did you mean `{c}`?"))
                .unwrap_or_default();
            Err(format!(
                "`{name}` is not a command of this program, and no `{program}` is installed \
                 (Anyway Route is `anyway-route`, Anyway Control is `anyway-control`){hint}"
            )
            .into())
        }
        Err(error) => Err(format!("could not run `{program}`: {error}").into()),
    }
}

/// Whether `typed` is close enough to the built-in `command` to suggest it:
/// within 2 edits, or within 1 when the command has 4 letters or fewer (a
/// short name is within 2 edits of almost any short word).
fn is_near(command: &str, typed: &str) -> bool {
    let limit = if command.chars().count() <= 4 { 1 } else { 2 };
    edit_distance(command, typed) <= limit
}

/// Levenshtein distance between two short words.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

fn run(mut cli: Cli) -> Result<()> {
    if let Command::Part(args) = &cli.command {
        return run_part(args);
    }
    let choice = apply_conformance(&mut cli)?;
    let _ = PTP_ELECTION.set(choice.election);
    SYNC_FALLBACK.store(!choice.sync_failure_report, Ordering::Relaxed);
    LATE_BURST.store(choice.late_burst, Ordering::Relaxed);
    FRAGMENTS.store(choice.fragments, Ordering::Relaxed);
    receiver_watch::set_unheard_goes_on(choice.unheard_goes_on);
    if let Command::Interfaces = cli.command {
        for (name, address) in net::interfaces() {
            println!(
                "{}",
                interface_line(&name, address, net::link_kind(address))
            );
        }
        return Ok(());
    }
    if let Command::Devices = cli.command {
        return audio::list_devices();
    }
    let cli = match cli {
        Cli {
            command: Command::Link { command },
            interface,
            domain,
            ..
        } => {
            let interface = interface.map(|i| i.address()).transpose()?;
            return link::run(command, interface, domain);
        }
        other => other,
    };
    if let Command::Phc { command } = &cli.command {
        return phc::run(command, &STOP);
    }
    if let Command::Ptp {
        query: Some(PtpCommand::Status(args)),
        ..
    } = &cli.command
    {
        let interface = cli.interface.as_ref().map(InterfaceArg::address);
        let code = ptp_status::run(args, interface.transpose()?, cli.domain, stopped)?;
        if code != 0 {
            lines::finish_said();
            std::process::exit(code);
        }
        return Ok(());
    }
    if let Command::Ptp {
        query: Some(PtpCommand::Audio(args)),
        ..
    } = &cli.command
    {
        if let Some(why) = ptp_audio_flags_refused(&cli) {
            return Err(why.into());
        }
        let code = ptp_audio::run(args, cli.interface.as_ref(), cli.domain)?;
        if code != 0 {
            lines::finish_said();
            std::process::exit(code);
        }
        return Ok(());
    }
    let profile = cli_profile(&cli);
    let domain = cli.domain.unwrap_or(profile.default_domain());
    if let Some(why) = profile_flags_refused(&cli, profile, domain) {
        return Err(why.into());
    }
    let interface = match &cli.interface {
        Some(given) => given.address()?,
        None => {
            let (name, address) = net::interfaces()
                .into_iter()
                .next()
                .ok_or("no network interface with an IPv4 address")?;
            say!("Using interface {name} ({address}); choose another with --interface");
            address
        }
    };
    let identity = match &cli.clock_id {
        Some(text) => Some(
            ClockIdentity::parse(text)
                .ok_or("--clock-id takes eight hex bytes, like 02-00-00-FF-FE-00-00-01")?,
        ),
        None => None,
    };
    let mut options = PtpOptions::default();
    options.domain = domain;
    options.grandmaster = cli.grandmaster;
    options.priority1 = priority1(&cli, profile);
    options.identity = identity;
    options.ptp_minor_version = cli.ptp_minor_version.unwrap_or(DEFAULT_PTP_MINOR_VERSION);
    if let Some(refusal) = card_force_shared_rate_refused(&cli) {
        return Err(refusal.into());
    }
    if let Some(refusal) = card_rate_flags_refused(&cli) {
        return Err(refusal.into());
    }
    if let Command::Ptp {
        query: Some(PtpCommand::Sys(args)),
        ..
    } = &cli.command
    {
        let given = ptp_sys::Refused {
            grandmaster: cli.grandmaster,
            priority1: cli.priority1.is_some(),
            steer_card_clock: cli.ptp_steer_card_clock,
            max_step: cli.ptp_max_step.is_some(),
        };
        if let Some(refusal) = ptp_sys::refusal(given, args) {
            return Err(refusal.into());
        }
    }
    NO_SERVE.store(cli.no_serve, Ordering::Relaxed);
    PTP_MINOR_VERSION.store(
        cli.ptp_minor_version.unwrap_or(DEFAULT_PTP_MINOR_VERSION),
        Ordering::Relaxed,
    );
    store_profile(profile);
    PTP_MANAGEMENT.store(cli.ptp_management == OnOff::On, Ordering::Relaxed);
    PTP_ON_LINK_ONLY.store(cli.ptp_on_link_only, Ordering::Relaxed);
    let _ = PTP_UNICAST_LEADERS.set(UnicastTable::new(&cli.ptp_unicast_leader)?);
    let clients = UnicastClients::new(&cli.ptp_unicast_client)?;
    let _ = PTP_UNICAST_CLIENTS.set(cli.ptp_unicast_serve.then_some(clients));
    PTP_MAX_STEP_MS.store(cli.ptp_max_step.unwrap_or(0), Ordering::Relaxed);
    PTP_HARDWARE.store(
        match cli.ptp_hardware_timestamps {
            HardwareArg::Auto => 0,
            HardwareArg::Off => 1,
            HardwareArg::Required => 2,
        },
        Ordering::Relaxed,
    );
    PTP_STEER_CARD.store(cli.ptp_steer_card_clock, Ordering::Relaxed);
    PTP_DELAY_MECHANISM.store(
        match cli.ptp_delay_mechanism {
            None => 0,
            Some(DelayArg::E2e) => 1,
            Some(DelayArg::P2p) => 2,
        },
        Ordering::Relaxed,
    );
    if let Some(log) = cli.ptp_pdelay_interval {
        let _ = PTP_PDELAY_LOG.set(log);
    }
    let _ = PTP_PRIORITIES.set((cli.priority1, cli.priority2));
    let _ = PTP_INTERVALS.set(cli_intervals(&cli));
    let lookup = match (cli.dns_domain, cli.dns_server) {
        (Some(domain), server) => {
            let server = match server {
                Some(text) => text
                    .parse::<SocketAddrV4>()
                    .or_else(|_| {
                        text.parse()
                            .map(|ip| SocketAddrV4::new(ip, dns::SERVER_PORT))
                    })
                    .map_err(|_| "--dns-server takes an address, or address:port")?,
                None => SocketAddrV4::new(
                    net::system_dns_server()
                        .ok_or("this machine lists no DNS server; give one with --dns-server")?,
                    dns::SERVER_PORT,
                ),
            };
            Lookup::Dns { server, domain }
        }
        (None, Some(_)) => {
            return Err("--dns-server needs --dns-domain, the domain whose sessions to list".into())
        }
        (None, None) => Lookup::Multicast,
    };
    match cli.command {
        Command::Interfaces
        | Command::Devices
        | Command::Part(_)
        | Command::Phc { .. }
        | Command::Link { .. } => Ok(()),
        Command::Doctor {
            seconds,
            long,
            json,
            stamp_test,
        } => {
            let code = doctor::run(doctor::Options {
                interface,
                domain,
                seconds: doctor::listen_seconds(seconds, long),
                json,
                stamp_test,
                lookup: &lookup,
            });
            if code != 0 {
                use std::io::Write as _;
                let _ = std::io::stdout().flush();
                lines::finish_said();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Discover { seconds } => discover(interface, seconds, &lookup),
        Command::Ptp {
            query: Some(PtpCommand::Sys(args)),
            ..
        } => ptp_sys::run(
            interface,
            ptp_config_with_profile(
                options,
                true,
                PTP_MINOR_VERSION.load(Ordering::Relaxed),
                profile,
            ),
            &args,
            &STOP,
        ),
        Command::Ptp {
            query:
                Some(PtpCommand::Query {
                    what,
                    to,
                    timeout_ms,
                    json,
                }),
            ..
        } => ptp_query::run(
            &ptp_query::Query {
                interface,
                to: ptp_query::target(to.as_deref())?,
                domain,
                ids: ptp_query::ids(&what),
                timeout: Duration::from_millis(timeout_ms),
                group: Some(ptp_query::GROUP),
            },
            json,
        ),
        // Answered above, before an interface is chosen.
        Command::Ptp {
            query: Some(PtpCommand::Status(_) | PtpCommand::Audio(_)),
            ..
        } => Ok(()),
        Command::PtpLook { lead_on } => join::look(interface, lead_on, domain, stopped),
        Command::Ptp {
            seconds,
            measure,
            lead_on,
            lead_ask,
            lead_unattended,
            lead_no_path_trace,
            lead_no_step_rule,
            query: None,
        } => {
            let lead = (!lead_on.is_empty()).then_some(join::LeadOn {
                addresses: lead_on,
                ask: lead_ask,
                unattended: lead_unattended,
                path_trace: !lead_no_path_trace,
                step_rule: !lead_no_step_rule,
            });
            ptp(interface, options, seconds, measure, lead)
        }
        Command::Receive {
            stream,
            sdp,
            rtsp,
            wav,
            record_format,
            seconds,
            link_offset_ms,
            play,
            device,
            stream_clock,
            hold_delay,
            sync_failure,
            card,
            card_cycle_ms,
            card_headroom,
            rate_mismatch,
            force_shared_rate,
            secondary_interface,
            primary_only,
            redundancy_class,
            rtcp,
        } => {
            headroom_has_a_card(card_headroom, play || device.is_some() || card.is_some())?;
            let output = match (play, device) {
                (_, Some(name)) => Output::Named(name),
                (true, None) => Output::Default,
                (false, None) => Output::None,
            };
            let source = match (sdp, rtsp, stream) {
                (Some(path), ..) => StreamSource::SdpFile(path),
                (None, Some(url), _) => StreamSource::Rtsp(url),
                (None, None, Some(name)) => StreamSource::Named(name, lookup),
                (None, None, None) => {
                    return Err("name a stream, or give --rtsp <url> or --sdp <file>".into())
                }
            };
            RTCP.store(rtcp == OnOff::On, Ordering::Relaxed);
            receive(
                interface,
                options,
                source,
                wav.map(|path| (path, record_format)),
                seconds,
                link_offset_ms,
                output,
                stream_clock,
                hold_delay,
                on_sync_failure(sync_failure.as_deref().unwrap_or("retime")),
                card.map(|name| CardAsk {
                    name,
                    cycle_ms: card_cycle_ms,
                    mismatch: rate_mismatch.map_or(RateMismatch::Keep, RateMismatch::from),
                    force_shared: force_shared_rate,
                }),
                card_headroom,
                TwoLegs {
                    secondary: secondary_interface,
                    primary_only,
                    class: redundant::class_of(&redundancy_class),
                },
            )
        }
        Command::Record(args) => {
            let code = record::run(args, interface, options, &lookup)?;
            if code != 0 {
                lines::finish_said();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Send {
            name,
            dest,
            port,
            ttl,
            channels,
            rate,
            encoding,
            payload_type,
            packet_time,
            tone,
            level,
            free_run,
            input,
            input_device,
            capture_delay_ms,
            card,
            card_cycle_ms,
            rate_mismatch,
            force_shared_rate,
            seconds,
            secondary_interface,
            secondary_dest,
            secondary_port,
            sdp_out,
            channel_order,
            timestamp_mode,
            name_grandmaster,
            serve_sdp,
            sdp_port,
            sdp_allow,
            keep_alive,
            rtcp,
        } => {
            RTCP.store(rtcp != SendRtcp::Off, Ordering::Relaxed);
            RTCP_MULTICAST.store(rtcp == SendRtcp::All, Ordering::Relaxed);
            let describing = Describing {
                keep_alive,
                channel_order,
                timestamp_mode,
                name_grandmaster,
                serving: serve_sdp.then_some(ServeSdp {
                    port: sdp_port,
                    allow: sdp_allow,
                }),
            };
            let secondary = secondary_leg(
                interface,
                secondary_interface,
                secondary_dest,
                secondary_port,
            );
            let format = send_format(rate, &encoding, packet_time, channels)?;
            let source = if let Some(name) = card {
                Source::Card(CardAsk {
                    name,
                    cycle_ms: card_cycle_ms,
                    mismatch: rate_mismatch.map_or(RateMismatch::Keep, RateMismatch::from),
                    force_shared: force_shared_rate,
                })
            } else if input || input_device.is_some() {
                Source::Input {
                    device: input_device,
                    delay_ms: capture_delay_ms,
                }
            } else {
                Source::Tone {
                    frequency: tone,
                    level_db: level,
                }
            };
            send(
                interface,
                options,
                name,
                dest,
                port,
                ttl,
                channels,
                format,
                payload_type,
                source,
                free_run,
                seconds,
                secondary,
                sdp_out,
                describing,
            )
        }
        #[cfg(target_os = "macos")]
        Command::Card {
            file,
            receive,
            send,
            inputs,
            outputs,
            free_run,
            stream_clock,
            hold_delay,
            link_offset_ms,
            seconds,
            card_headroom,
            rate_mismatch,
            ..
        } => mac_card::run(
            interface,
            options,
            lookup,
            mac_card::CardArgs {
                file,
                receives: receive,
                sends: send,
                inputs,
                outputs,
                free_run,
                stream_clock,
                hold_delay,
                link_offset_ms,
                seconds,
                card_headroom,
                rate_mismatch: rate_mismatch.map(RateMismatch::from),
            },
        ),
        #[cfg(not(target_os = "macos"))]
        Command::Card { .. } => Err(card_report::NOT_MACOS.into()),
    }
}

/// When `seconds` of the local clock, which stops while the machine
/// sleeps, have passed: awake time. Kept for the Mac card command; the
/// others count real time with [`until`].
fn deadline(seconds: Option<u64>) -> i64 {
    seconds.map_or(i64::MAX, |s| local_now_ns() + s as i64 * 1_000_000_000)
}

/// When `--seconds` runs out, on a clock that runs on while the machine
/// sleeps ([`through_sleep_ns`]): `--seconds 600` ends 600 s of real time
/// after the start, however much of it the machine slept, and at once on
/// waking if the time ran out meanwhile. (On a system where a sleep cannot
/// be told, it is the local clock.) Compare with [`running`].
fn until(seconds: Option<u64>) -> i64 {
    seconds.map_or(i64::MAX, |s| {
        through_sleep_ns().saturating_add(s as i64 * 1_000_000_000)
    })
}

/// Whether to carry on: not stopped, and [`until`] not reached.
fn running(until: i64) -> bool {
    !stopped() && through_sleep_ns() < until
}

/// "locked", or how far off the time may be, and what that leaves out.
fn lock_words(follower: &anyway_stream::follower::Status) -> String {
    match (follower.state, follower.time_error_ns) {
        (LockState::Unsure, Some(error)) => {
            format!(
                "unsure (its time may be {:.0} µs off, and by half of what one direction always takes longer)",
                error as f64 / 1e3
            )
        }
        (LockState::Unsure, None) => "unsure".to_string(),
        _ => "locked".to_string(),
    }
}

fn ptp_line(status: &ClockStatus) -> String {
    let follower = &status.follower;
    let grandmaster = status
        .grandmaster()
        .map(|g| g.to_string())
        .unwrap_or_default();
    // The followed leader's PTP version, from its Announce, when known.
    let version = status
        .leader_minor_version
        .map(|minor| format!("v2.{minor}"));
    match (status.role, follower.state) {
        (Role::Leader, _) => format!(
            "PTP grandmaster (this machine) {grandmaster} (v2.{})",
            status.ptp_minor_version
        ),
        (Role::Listening, _) => match status.lesser_heard {
            Some(lesser) => format!(
                "PTP hears {} (priority {}/{}), a lesser clock{}",
                lesser.grandmaster,
                lesser.priority1,
                lesser.priority2,
                if status.not_serving.is_none() {
                    ": will serve"
                } else {
                    ""
                }
            ),
            None => "PTP no leader".to_string(),
        },
        (Role::Follower, state) if state.has_time() => format!(
            "PTP {} {grandmaster}{}  delay {:.1} µs  jitter {:.1} µs  drift {:+.2} ppm",
            lock_words(follower),
            version.map(|v| format!(" ({v})")).unwrap_or_default(),
            follower.path_delay_ns.unwrap_or(0) as f64 / 1e3,
            follower.jitter_ns / 1e3,
            follower.drift_ppm,
        ),
        (Role::Follower, _) => {
            let syncs = follower.sync_count;
            match version {
                Some(v) => format!("PTP locking to {grandmaster} ({v}, {syncs} syncs)"),
                None => format!("PTP locking to {grandmaster} ({syncs} syncs)"),
            }
        }
        // A role a newer library added.
        (_, _) => format!("PTP {grandmaster}"),
    }
}

/// How the flags ask this machine to take part in PTP: preferred with
/// --grandmaster, never serving with --no-serve, and otherwise serving
/// whenever its clock is the best on the network (priority1 250,
/// true quality), on a wired link; writing minorVersionPTP
/// `minor_version`.
fn ptp_config(options: PtpOptions, no_serve: bool, minor_version: u8) -> PtpConfig {
    let mut config = if options.grandmaster {
        PtpConfig::prefer(options.domain, options.priority1)
    } else if no_serve {
        PtpConfig::follow(options.domain)
    } else {
        PtpConfig::serve_by_quality(options.domain)
    };
    config.identity = options.identity;
    config.ptp_minor_version = minor_version;
    config
}

/// What this machine's PTP clock sends, said once as it starts: the
/// version every message carries, and how to get the other.
pub(crate) fn ptp_sends_line(minor_version: u8) -> String {
    match minor_version {
        0 => "PTP: sends version 2.0 (IEEE 1588-2008), as --ptp-minor-version 0 asks; \
              2.0 and 2.1 are both heard"
            .to_string(),
        minor => format!(
            "PTP: sends version 2.{minor} (IEEE 1588-2019); 2.0 and 2.1 are both heard. \
             For older gear that drops 2.1, give --ptp-minor-version 0"
        ),
    }
}

/// Why `card` refuses `--force-shared-rate`: the Mac's card has no graph
/// shared with other programs (resampler-design §6.1).
fn card_force_shared_rate_refused(cli: &Cli) -> Option<&'static str> {
    matches!(
        cli.command,
        Command::Card {
            force_shared_rate: true,
            ..
        }
    )
    .then_some("--force-shared-rate: there is no shared graph on this card")
}

/// Why `receive` or `send` refuses `--rate-mismatch` or
/// `--force-shared-rate` as given (resampler-design §6.1).
fn card_rate_flags_refused(cli: &Cli) -> Option<String> {
    match &cli.command {
        Command::Receive {
            rate_mismatch,
            force_shared_rate,
            card,
            play,
            device,
            ..
        } => rate_match::flags_refused(
            rate_mismatch.map(RateMismatch::from),
            *force_shared_rate,
            card.is_some(),
            *play || device.is_some(),
        ),
        Command::Send {
            rate_mismatch,
            force_shared_rate,
            card,
            input,
            input_device,
            ..
        } => rate_match::flags_refused(
            rate_mismatch.map(RateMismatch::from),
            *force_shared_rate,
            card.is_some(),
            *input || input_device.is_some(),
        ),
        _ => None,
    }
}

/// The profile the flags ask for: `--ptp-profile`, with `--aes67-defaults`
/// giving [`PtpProfile::Aes67Defaults`] under AES67.
fn cli_profile(cli: &Cli) -> PtpProfile {
    match cli.ptp_profile {
        ProfileArg::Aes67 if cli.aes67_defaults => PtpProfile::Aes67Defaults,
        other => other.profile(),
    }
}

/// The priority1 asked for with --grandmaster: --priority1, else 128
/// under `--aes67-defaults` (AES67-2018 A.2.2) and IEEE 1588's default
/// profiles (I.3.2, I.4.2), and a computer's 250 otherwise.
fn priority1(cli: &Cli, profile: PtpProfile) -> u8 {
    cli.priority1
        .unwrap_or(if profile.serves_by_quality_at_128() {
            DEFAULT_PRIORITY
        } else {
            COMPUTER_PRIORITY1
        })
}

/// Why the PTP flags cannot be taken together under `profile`, with
/// the domain they come to: a domain over 127 under any profile (128 to
/// 255 are reserved, IEEE 1588-2019 7.1.4); --grandmaster under the
/// follow-only ST 2059-2 profile; --aes67-defaults with another profile
/// than AES67; `--ptp-management off` or any profile but AES67 for `card`.
fn profile_flags_refused(cli: &Cli, profile: PtpProfile, domain: u8) -> Option<String> {
    if cli.ptp_management == OnOff::Off && matches!(cli.command, Command::Card { .. }) {
        return Some(
            "--ptp-management off is for `ptp`, `receive` and `send`. `card` does not \
             take it: its PTP answers management, read-only"
                .into(),
        );
    }
    if cli.aes67_defaults && cli.ptp_profile != ProfileArg::Aes67 {
        return Some(
            "--aes67-defaults gives the AES67 media profile's own values; it does not \
             go with another --ptp-profile"
                .into(),
        );
    }
    if (cli.ptp_delay_mechanism.is_some() || cli.ptp_pdelay_interval.is_some())
        && matches!(cli.command, Command::Card { .. })
    {
        return Some(
            "--ptp-delay-mechanism and --ptp-pdelay-interval are for `ptp`, `receive` and \
             `send`. `card` does not take them: its PTP uses the delay request-response \
             mechanism"
                .into(),
        );
    }
    if let Some(refusal) = unicast_flags_refused(cli) {
        return Some(refusal.into());
    }
    if cli.priority2.is_some() && matches!(cli.command, Command::Card { .. }) {
        return Some(
            "--priority2 is for `ptp`, `receive` and `send`. `card` does not take it: \
             its PTP runs at 128"
                .into(),
        );
    }
    let intervals = cli_intervals(cli);
    if let Some(refusal) = intervals
        .refusal(profile)
        .or_else(|| pdelay_interval_refusal(&intervals, cli.ptp_pdelay_interval, profile))
    {
        // Named by flag, with the data set field it sets.
        let mut said = refusal;
        for (field, flag) in [
            ("logAnnounceInterval", "--ptp-announce-interval"),
            ("logSyncInterval", "--ptp-sync-interval"),
            ("logMinDelayReqInterval", "--ptp-delay-req-interval"),
            ("announceReceiptTimeout", "--ptp-announce-timeout"),
            ("logMinPdelayReqInterval", "--ptp-pdelay-interval"),
        ] {
            said = said.replace(field, &format!("{flag} ({field})"));
        }
        return Some(said);
    }
    if profile == PtpProfile::Aes67Media {
        return domain_refused(profile, domain);
    }
    if matches!(cli.command, Command::Card { .. }) {
        return Some(
            "--ptp-profile and --aes67-defaults are for `ptp`, `receive` and `send`. \
             `card` does not take them: its PTP is started by its own session, under \
             the AES67 media profile with this program's defaults"
                .into(),
        );
    }
    if cli.grandmaster && profile.follow_only() {
        return Some(format!(
            "the {} profile follows only: this version does not serve PTP under \
             it. Drop --grandmaster to follow, or serve under --ptp-profile aes67",
            profile.name()
        ));
    }
    domain_refused(profile, domain)
}

/// Why `--ptp-unicast-leader` does not go with the other flags.
fn unicast_flags_refused(cli: &Cli) -> Option<&'static str> {
    if cli.ptp_unicast_serve {
        if matches!(cli.command, Command::Card { .. }) {
            return Some(
                "--ptp-unicast-serve is for `ptp`, `receive` and `send`. `card` does not \
                 take it: its PTP serves by multicast",
            );
        }
        if !cli.ptp_unicast_leader.is_empty() {
            return Some(
                "--ptp-unicast-serve and --ptp-unicast-leader do not go together: a clock \
                 given the addresses of the clocks to follow gives no time to others",
            );
        }
        if cli.no_serve || cli_profile(cli).follow_only() {
            return Some(
                "--ptp-unicast-serve needs a clock that may serve: not with --no-serve or \
                 --ptp-profile st2059-2",
            );
        }
    }
    if cli.ptp_unicast_leader.is_empty() {
        return None;
    }
    if matches!(cli.command, Command::Card { .. }) {
        return Some(
            "--ptp-unicast-leader is for `ptp`, `receive` and `send`. `card` does not take \
             it: its PTP follows by multicast",
        );
    }
    if cli.grandmaster {
        return Some(
            "--ptp-unicast-leader and --grandmaster do not go together: a clock given the \
             addresses of the clocks to follow gives no time to others",
        );
    }
    if cli.ptp_on_link_only {
        return Some(
            "--ptp-unicast-leader and --ptp-on-link-only do not go together: only the \
             addresses given are heard, on this link or beyond it",
        );
    }
    None
}

/// Why `anyway ptp audio` refuses the flags given, if it does: it takes
/// --interface and --domain, and settles the rest itself.
fn ptp_audio_flags_refused(cli: &Cli) -> Option<&'static str> {
    if !cli.ptp_unicast_leader.is_empty() {
        return Some(
            "`anyway ptp audio` cannot follow a clock by its address: that way messages are \
             stamped by the system so far, and the card's clock needs the card's stamps",
        );
    }
    if cli.grandmaster || cli.priority1.is_some() || cli.ptp_unicast_serve {
        return Some("`anyway ptp audio` only follows: it never gives time to others");
    }
    let intervals = cli_intervals(cli) != PortIntervals::default();
    let others = cli.priority2.is_some()
        || cli.ptp_minor_version.is_some()
        || cli.ptp_profile != ProfileArg::Aes67
        || cli.ptp_management != OnOff::On
        || cli.ptp_on_link_only
        || cli.ptp_max_step.is_some()
        || cli.ptp_hardware_timestamps != HardwareArg::Auto
        || cli.ptp_steer_card_clock
        || cli.ptp_delay_mechanism.is_some()
        || cli.ptp_pdelay_interval.is_some()
        || cli.clock_id.is_some()
        || intervals;
    others.then_some("`anyway ptp audio` takes --interface and --domain, and no other PTP option")
}

/// Why `domain` is refused under `profile`: 128 to 255 are reserved.
fn domain_refused(profile: PtpProfile, domain: u8) -> Option<String> {
    (!profile.allows_domain(domain)).then(|| {
        format!(
            "--domain {domain} is outside the {} profile's domains, 0 to 127: 128 to 255 \
             are reserved (IEEE 1588-2019 7.1.4)",
            profile.name()
        )
    })
}

/// [`ptp_config`] under `profile`: a follow-only profile (ST 2059-2) is
/// asked to follow only, whatever `no_serve` says.
fn ptp_config_with_profile(
    options: PtpOptions,
    no_serve: bool,
    minor_version: u8,
    profile: PtpProfile,
) -> PtpConfig {
    let leaders = PTP_UNICAST_LEADERS.get().copied().unwrap_or_default();
    let follows_only = no_serve || profile.follow_only() || !leaders.is_empty();
    let mut config = ptp_config(options, follows_only, minor_version);
    config.unicast.leaders = leaders;
    if let Some(Some(clients)) = PTP_UNICAST_CLIENTS.get() {
        config.unicast.serve = true;
        config.unicast.clients = *clients;
    }
    config.profile = profile;
    config.on_link_only = PTP_ON_LINK_ONLY.load(Ordering::Relaxed);
    config.max_step_ns = max_step_ns(PTP_MAX_STEP_MS.load(Ordering::Relaxed));
    config.answers_management = PTP_MANAGEMENT.load(Ordering::Relaxed);
    config.hardware_timestamps = match PTP_HARDWARE.load(Ordering::Relaxed) {
        1 => HardwareTimestamps::Off,
        2 => HardwareTimestamps::Required,
        _ => HardwareTimestamps::Auto,
    };
    config.steer_card_clock = PTP_STEER_CARD.load(Ordering::Relaxed);
    config.delay_mechanism = match PTP_DELAY_MECHANISM.load(Ordering::Relaxed) {
        1 => Some(DelayMechanism::E2E),
        2 => Some(DelayMechanism::P2P),
        _ => None,
    };
    config.log_min_pdelay_req_interval = PTP_PDELAY_LOG.get().copied();
    if let Some(&(priority1, priority2)) = PTP_PRIORITIES.get() {
        config.priority1 = priority1;
        config.priority2 = priority2;
    }
    if let Some(intervals) = PTP_INTERVALS.get() {
        config.intervals = *intervals;
    }
    if let Some(election) = PTP_ELECTION.get() {
        config.election = *election;
    }
    config
}

/// The portDS values asked for by flag (`--ptp-announce-interval` and the
/// others), for IEEE 1588's default profiles.
fn cli_intervals(cli: &Cli) -> PortIntervals {
    let mut intervals = PortIntervals::default();
    intervals.log_announce_interval = cli.ptp_announce_interval;
    intervals.log_sync_interval = cli.ptp_sync_interval;
    intervals.log_min_delay_req_interval = cli.ptp_delay_req_interval;
    intervals.announce_receipt_timeout = cli.ptp_announce_timeout;
    intervals
}

/// The step guard for `--ptp-max-step` given as `ms` milliseconds: off
/// for 0 (not given).
fn max_step_ns(ms: u64) -> Option<i64> {
    (ms > 0).then(|| ms as i64 * 1_000_000)
}

/// Said as a clock that follows by address starts: what it stops doing.
const BY_ADDRESS: &str =
    "PTP: follows the clock addresses given, and no others. This machine will \
     not give time to other devices: any that took it from here need another clock";

/// What each clock address given is doing, a line each, when it changes.
/// The seconds in them do not count as a change.
#[derive(Default)]
struct UnicastNarration {
    said: Vec<Option<UnicastState>>,
}

impl UnicastNarration {
    fn lines(&mut self, status: Option<UnicastStatus>) -> Vec<String> {
        let leaders: Vec<_> = status
            .iter()
            .flat_map(|status| status.leaders)
            .flatten()
            .collect();
        self.said.resize(leaders.len(), None);
        let mut lines = Vec::new();
        for (said, leader) in self.said.iter_mut().zip(leaders) {
            let state = match leader.state {
                UnicastState::NoAnswer { .. } => UnicastState::NoAnswer { for_s: 0 },
                UnicastState::Followed {
                    too_far,
                    unmeasured_s,
                    ..
                } => UnicastState::Followed {
                    granted_s: None,
                    too_far,
                    unmeasured_s: unmeasured_s.map(|_| 0),
                },
                other => other,
            };
            // A first request on its way is no news yet.
            let waiting = leader.state == UnicastState::NoAnswer { for_s: 0 };
            if *said != Some(state) && !waiting {
                *said = Some(state);
                lines.push(format!("  clock {leader}"));
            }
        }
        lines
    }
}

/// With --ptp-steer-card-clock: the programs that may set the card's clock
/// already. Which card is theirs is not known, so it is said, not refused.
fn steers_beside() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        use anyway_stream::phc_tools::linux::{look_for_steerers, PHC_STEERERS};
        if !PTP_STEER_CARD.load(Ordering::Relaxed) {
            return None;
        }
        let (found, _) = look_for_steerers(PHC_STEERERS);
        let names: Vec<String> = found
            .into_iter()
            .map(|found| format!("{} (process {})", found.name, found.pid))
            .collect();
        (!names.is_empty()).then(|| {
            format!(
                "PTP: also running here: {}. If one of them sets this card's clock too, the two \
                 work against each other: stop one",
                names.join(", ")
            )
        })
    }
    #[cfg(not(target_os = "linux"))]
    None
}

/// Starts the PTP service the flags ask for (see [`ptp_config`]).
fn start_ptp(interface: Ipv4Addr, options: PtpOptions) -> std::io::Result<PtpService> {
    if let Some(line) = steers_beside() {
        say!("{line}");
    }
    let profile = stored_profile();
    let ptp = PtpService::start_with(
        interface,
        ptp_config_with_profile(
            options,
            NO_SERVE.load(Ordering::Relaxed),
            PTP_MINOR_VERSION.load(Ordering::Relaxed),
            profile,
        ),
    )?;
    say!("{}", ptp_sends_line(ptp.status().ptp_minor_version));
    if ptp.unicast_status().is_some() {
        say!("{BY_ADDRESS}");
    }
    if ptp.identity_is_for_this_run_only() {
        say!(
            "PTP: this clock's identity is made up for this run, as the system gave \
             no card address to make it from (or none could be held); other devices \
             will see a new clock at each start (give one with --clock-id)"
        );
    }
    if let Some(key) = ptp.identity_key() {
        say!(
            "PTP: this clock's identity {} is made from the network card's address and keyed \
             with {key}{}",
            ptp.status().identity,
            match key {
                IdentityKey::Machine => "",
                IdentityKey::Account =>
                    "; another account, or a container started again, may have another \
                     (give one with --clock-id)",
                _ => "; the address can be guessed from it",
            }
        );
    }
    if let Some(warning) = ptp.dscp_warning() {
        say!("PTP: {warning}");
    }
    if let Some(warning) = ptp.on_link_warning() {
        say!("PTP: {warning}");
    }
    match (ptp.hardware_status(), ptp.hardware_refusal()) {
        (Some(card), _) => say!(
            "PTP: hardware timestamps from the network card's clock /dev/ptp{}{}",
            card.phc_index,
            if card.steering {
                ", its clock steered to the time followed"
            } else {
                ""
            }
        ),
        (None, Some(HardwareRefusal::Off)) | (None, None) => {}
        (None, Some(why)) => say!("PTP: software timestamps: {}", why.explain()),
    }
    Ok(ptp)
}

/// Why a clock only follows: `--no-serve`, or the ST 2059-2 profile.
fn follow_only_words(st2059_2: bool) -> &'static str {
    if st2059_2 {
        "--ptp-profile st2059-2 follows only"
    } else {
        "--no-serve given"
    }
}

/// The tool's words for why this machine does not serve PTP time, on a
/// link that [`net::link_kind`] read as `link`.
fn why_not_serving(why: NotServing, link: LinkKind) -> &'static str {
    match why {
        NotServing::FollowOnly if PTP_UNICAST_LEADERS.get().is_some_and(|t| !t.is_empty()) => {
            "--ptp-unicast-leader given"
        }
        NotServing::FollowOnly => follow_only_words(stored_profile().follow_only()),
        NotServing::Wireless => "the interface is on Wi-Fi",
        NotServing::UnknownLink if link == LinkKind::Absent => {
            "no interface holds this address, so its link is not known to be wired"
        }
        NotServing::UnknownLink => {
            "the interface is not known to be wired (it is loopback, a tunnel or \
             VPN, a virtual or container device, a phone tether, or a port the \
             system does not describe), and serving needs a wired link"
        }
        NotServing::IdentityClash => {
            "another clock uses this one's identity (give one with --clock-id)"
        }
        NotServing::HeardBetterClock => "waiting, as a better clock was heard lately",
        _ => "for a reason this version does not name",
    }
}

/// [`ptp_line`], then whether this machine follows, serves, or does not
/// serve, and why.
fn ptp_serve_line(status: &ClockStatus, link: LinkKind) -> String {
    let serving = match (status.serving(), status.role, status.not_serving) {
        (true, ..) if status.late_sync_stamps > 0 => {
            format!("serving; {} slow Sync sends", status.late_sync_stamps)
        }
        (true, ..) => "serving".to_string(),
        (_, Role::Follower, None) => "following; serves if it becomes the best clock".to_string(),
        (_, Role::Follower, Some(why)) => {
            format!("following; not serving: {}", why_not_serving(why, link))
        }
        (_, _, None) if status.lesser_heard.is_some() => "not following it".to_string(),
        (_, _, None) => "serves if no better clock is heard".to_string(),
        (_, _, Some(why)) => format!("not serving: {}", why_not_serving(why, link)),
    };
    format!("{}  ({serving})", ptp_line(status))
}

/// `--sync-failure`'s word as the library's choice.
fn on_sync_failure(word: &str) -> OnSyncFailure {
    match word {
        "report" => OnSyncFailure::Report,
        _ => OnSyncFailure::Retime,
    }
}

/// The tool's words for why a stream is timed from its own packets.
fn why_words(why: &Why) -> String {
    match why {
        Why::Asked => "--stream-clock".to_string(),
        Why::NoLock => "no PTP lock in 15 s".to_string(),
        other => other.to_string(),
    }
}

/// Why a stream that names PTP is not played when there is no usable lock
/// and `--conformance` has `aes67.sync-fallback` off: it would be timed
/// from its own packets instead (AES67-2023 4.0). A stream that was asked
/// for so, or that names no PTP time to use, is not a fallback.
fn fallback_refused(why: &Why, allowed: bool) -> Option<String> {
    (!allowed && matches!(why, Why::NoLock | Why::NoisyLock { .. })).then(|| {
        format!(
            "{}, and the setting does not let the stream be timed from its own packets \
             (AES67-2023 4.0, departure aes67.sync-fallback). To allow it, add \
             aes67.sync-fallback=on to --conformance",
            why_words(why)
        )
    })
}

/// How far behind its clock a receive reads a stream timed as
/// `stream_timed` says, as it would have from the start: what was given
/// (`given`), else for a card the allowance it plays with, else what a
/// session reads by default.
fn retimed_offset(
    stream_timed: bool,
    card: bool,
    given: Option<u32>,
    ms_to_frames: impl Fn(f64) -> u32,
) -> u32 {
    match (given, card, stream_timed) {
        (Some(frames), _, _) => frames,
        (None, true, true) => ms_to_frames(STREAM_ALLOWANCE_MS),
        (None, false, true) => ms_to_frames(STREAM_RECORD_BEHIND_MS),
        (None, _, false) => ms_to_frames(NETWORK_ALLOWANCE_MS),
    }
}

/// Waits for the PTP clock to have a time, reporting progress.
fn wait_for_lock(ptp: &PtpService, seconds: u64) -> Option<ClockModel> {
    let give_up = local_now_ns() + seconds as i64 * 1_000_000_000;
    let mut last = String::new();
    while !stopped() && local_now_ns() < give_up {
        if let Some(model) = ptp.clock() {
            say!("{}", ptp_serve_line(&ptp.status(), ptp.link()));
            return Some(model);
        }
        let status = ptp.status();
        let line = match status.role {
            Role::Follower => format!(
                "PTP: locking to {}...",
                status.grandmaster().unwrap_or_default()
            ),
            _ => match status.not_serving {
                Some(why) => format!(
                    "PTP: listening for a leader (not serving: {})...",
                    why_not_serving(why, ptp.link())
                ),
                None => "PTP: listening for a leader...".to_string(),
            },
        };
        if line != last {
            say!("{line}");
            last = line;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

// ---------------------------------------------------------------- discover

fn discover(interface: Ipv4Addr, seconds: u64, lookup: &Lookup) -> Result<()> {
    let mut browser = start_browser(interface, lookup)?;
    let mut told = browser.ravenna_unavailable().is_some();
    match lookup {
        Lookup::Multicast => {
            say!("Listening for SAP announcements and RAVENNA sessions for {seconds} s...")
        }
        Lookup::Dns { server, domain } => say!(
            "Asking the DNS server {server} for RAVENNA sessions in {domain} for {seconds} s \
             (no multicast)..."
        ),
        // A way of looking a newer library added.
        _ => say!("Looking for streams for {seconds} s..."),
    }
    let mut ravenna_sessions: Vec<SessionKey> = Vec::new();
    let mut events = Vec::new();
    let until = until(Some(seconds));
    while running(until) {
        browser.poll(&mut events)?;
        say_unavailable(&browser, &mut told);
        for event in events.drain(..) {
            // A stream sent twice (ST 2022-7) is one line, its first leg's,
            // naming the others.
            let pair = match &event {
                StreamEvent::Found { stream, key, .. } => browser
                    .description_of(key)
                    .and_then(|text| redundant::leg_of(text, stream).zip(Some(text)))
                    .map(|((leg, _), text)| (leg, redundant::discovery_note(text, stream))),
                _ => None,
            };
            match pair {
                Some((0, note)) => {
                    println!("{}{}", discovery_line(&event), note.unwrap_or_default())
                }
                Some(_) => {}
                None => println!("{}", discovery_line(&event)),
            }
            match event {
                StreamEvent::Found {
                    via: Via::Ravenna { .. },
                    key,
                    ..
                } => count_ravenna(&mut ravenna_sessions, key, true),
                StreamEvent::Lost {
                    via: Via::Ravenna { .. },
                    key,
                    ..
                } => count_ravenna(&mut ravenna_sessions, key, false),
                _ => {}
            }
        }
    }
    say!(
        "{} session(s) announced over SAP, {} listed by RAVENNA devices.",
        browser.sap_sessions(),
        ravenna_sessions.len()
    );
    if browser.left_out() > 0 {
        say!(
            "{} stream(s) left out (marked !): over a limit, protected (SRTP), or in a profile or an encoding it cannot read, not offered.",
            browser.left_out()
        );
    }
    Ok(())
}

/// Keeps the sessions RAVENNA devices list, one per announcement: a
/// session is told apart by the name it is listed under and the device's
/// address, so two devices that list one name count twice and one of them
/// withdrawing leaves the other counted. `found` is false for a withdrawal.
/// Streams of other kinds of session are not counted.
fn count_ravenna(held: &mut Vec<SessionKey>, key: SessionKey, found: bool) {
    if !matches!(key, SessionKey::Ravenna { .. }) {
        return;
    }
    if found {
        if !held.contains(&key) {
            held.push(key);
        }
    } else {
        held.retain(|other| *other != key);
    }
}

/// Starts looking for streams, saying so when RAVENNA sessions cannot be
/// looked for (streams announced over SAP are still found without that).
fn start_browser(interface: Ipv4Addr, lookup: &Lookup) -> Result<Browser> {
    let browser = Browser::start(interface, lookup)?;
    say_unavailable(&browser, &mut false);
    Ok(browser)
}

/// Says once that RAVENNA sessions cannot be looked for, and when they can
/// again: a way to the DNS server may come and go while a program runs.
fn say_unavailable(browser: &Browser, told: &mut bool) {
    match browser.ravenna_unavailable() {
        Some(error) if !*told => say!("Not looking for RAVENNA sessions: {error}"),
        None if *told => say!("Looking for RAVENNA sessions."),
        _ => {}
    }
    *told = browser.ravenna_unavailable().is_some();
}

/// Looks for streams until one is named like `text`; with where its
/// description can be read again.
/// What `discover` prints for an event. Names from the network are shown
/// escaped ([`anyway_stream::proto::text::shown`]): a stream whose name holds
/// escapes is still selected with `--receive` by a plain part of its name,
/// or by the escaped form printed here. A text more than one stream
/// contains is refused, the streams listed, unless one is named exactly;
/// `NAME@ADDRESS` picks the sender ([`anyway_stream::browse::Browser::choose`]).
/// For a stream announced over SAP from another address than the one it
/// names, that address is said.
fn discovery_line(event: &StreamEvent) -> String {
    let by = event
        .key()
        .announced_by_another()
        .map(|sender| format!(", announced by {sender}"))
        .unwrap_or_default();
    match event {
        StreamEvent::Found {
            stream,
            from,
            via: Via::Sap,
            ..
        } => format!("+ {stream}  from {from}{by}{}", encoding_label(stream)),
        StreamEvent::Found {
            stream,
            from,
            via: Via::Ravenna { session },
            ..
        } => format!(
            "+ {stream}  from {from} (RAVENNA session \"{}\"){}",
            shown(session),
            encoding_label(stream)
        ),
        StreamEvent::Lost {
            name,
            via: Via::Sap,
            ..
        } => format!("- \"{}\" withdrawn{by}", shown(name)),
        StreamEvent::Lost {
            name,
            via: Via::Ravenna { .. },
            ..
        } => format!("- \"{}\" withdrawn (RAVENNA session)", shown(name)),
        StreamEvent::LeftOut { left_out, from, .. } => format!("! {left_out}  from {from}{by}"),
        StreamEvent::WithdrawnByAnother {
            name, from, sender, ..
        } => format!(
            "? \"{}\" from {from}: {sender}, which did not announce it, asks for its withdrawal; still listed",
            shown(name)
        ),
        // An event a newer library added.
        other => format!("? {other:?}"),
    }
}

/// Why a stream left out is not received: what was said of it, and for a
/// protected one that it is refused, not played.
fn left_out_refusal(left_out: &LeftOut) -> String {
    match left_out.limit {
        Limit::Protected => format!(
            "the stream {left_out}; refusing to receive it: its audio is encrypted and would \
             play as noise"
        ),
        Limit::Profile | Limit::Encoding => {
            format!("the stream {left_out}; refusing to receive it")
        }
        _ => format!("the stream {left_out}"),
    }
}

/// The first stream a description (an `--sdp` file, an RTSP answer) offers
/// to be received. One that is protected, over a limit, or in a profile or
/// an encoding this build cannot read is refused, with the reason, rather
/// than said to hold no stream.
fn description_stream(sdp: &str) -> Result<StreamInfo> {
    let sdp = Sdp::parse(sdp)?;
    if let Some(stream) = sdp.streams().into_iter().next() {
        return Ok(stream);
    }
    match sdp.left_out().first() {
        Some(left_out) => Err(left_out_refusal(left_out).into()),
        None => Err("the description holds no audio stream this build can read".into()),
    }
}

fn find_stream(
    interface: Ipv4Addr,
    text: &str,
    lookup: &Lookup,
) -> Result<(StreamInfo, StreamDescription, String)> {
    let mut browser = start_browser(interface, lookup)?;
    let mut told = browser.ravenna_unavailable().is_some();
    let mut events = Vec::new();
    say!(
        "Looking for a stream named like \"{}\" (up to 35 s)...",
        shown(text)
    );
    let until = deadline(Some(35));
    while !stopped() && local_now_ns() < until {
        browser.poll(&mut events)?;
        say_unavailable(&browser, &mut told);
        events.clear();
        // Exactly one, or an exact name; never the first of several.
        match browser.choose_with_description(text) {
            Ok(Some(found)) => return Ok(found),
            Ok(None) => {}
            Err(ambiguous) => return Err(ambiguous.to_string().into()),
        }
    }
    if let Some(left_out) = browser.left_out_named(text) {
        return Err(left_out_refusal(left_out).into());
    }
    let heard: Vec<String> = browser
        .heard()
        .iter()
        .map(|name| format!("\"{}\"", shown(name)))
        .collect();
    Err(format!(
        "no stream named like \"{}\" was found; heard: [{}]",
        shown(text),
        heard.join(", ")
    )
    .into())
}

/// Notices a stream whose packets have stopped arriving, which the
/// counts of lost and late packets never show.
#[derive(Default)]
struct Quiet {
    heard_s: u32,
    quiet_s: u32,
    told: bool,
}

/// A stream that stops this many seconds after it starts, or later, up to
/// the next bound, may be one the machine's firewall cut off by dropping
/// IGMP. Seen three times out of three at 64 to 71 s on one network: the
/// margins around that are a guess, UNVERIFIED elsewhere. A stream that ran
/// longer than this was received well, and its stopping is the sender's or
/// the network's.
const IGMP_STOP_FROM_S: u32 = 45;
const IGMP_STOP_UNTIL_S: u32 = 75;

impl Quiet {
    /// Takes the number of packets that arrived in the last second, and
    /// gives something to say when the stream stops or comes back.
    /// `interface_away`: the network interface is known to be away, which
    /// explains the silence.
    fn second(&mut self, packets: u64, interface_away: bool) -> Option<String> {
        /// Quiet for this long is worth a line.
        const QUIET_S: u32 = 5;
        if packets > 0 {
            self.quiet_s = 0;
            if self.told {
                self.told = false;
                self.heard_s = 1;
                return Some("Packets are arriving again.".to_string());
            }
            self.heard_s += 1;
            return None;
        }
        self.quiet_s += 1;
        if self.quiet_s != QUIET_S || self.told {
            return None;
        }
        self.told = true;
        Some(if self.heard_s == 0 && cfg!(windows) {
            format!(
                "No packets have arrived in {QUIET_S} s. First the Windows firewall: it drops \
                 them for a program without an inbound rule; anyway doctor says whether this one \
                 has one, and the command that makes it. Then check that the sender is running \
                 and that the network sends multicast this way."
            )
        } else if self.heard_s == 0 {
            format!(
                "No packets have arrived in {QUIET_S} s. Check that the sender is running, that \
                 this machine's firewall lets the stream's port in, and that the network \
                 sends multicast this way."
            )
        } else if interface_away {
            format!(
                "No packets for {QUIET_S} s: the stream stopped after {} s, and the network \
                 interface is away.",
                self.heard_s
            )
        } else {
            let stopped = format!(
                "No packets for {QUIET_S} s: the stream stopped after {} s. Either the sender \
                 stopped, or the network stopped sending it here.",
                self.heard_s
            );
            if (IGMP_STOP_FROM_S..=IGMP_STOP_UNTIL_S).contains(&self.heard_s) {
                format!(
                    "{stopped} A stream that stops a minute or so after it starts, every time, \
                     usually means this machine's firewall drops IGMP, so the network never \
                     hears that the stream is still wanted (with firewalld: sudo firewall-cmd \
                     --add-protocol=igmp)."
                )
            } else {
                stopped
            }
        })
    }
}

/// Holds back the advice to raise the link offset until the readings can be
/// trusted: not in the seconds after packets stopped, the machine slept, the
/// interface came back or the sender restarted (the first readings of the
/// stream's return include packets that were queued or stamped for another
/// time), and only once the need has held in 3 of the last 5 seconds.
#[derive(Default)]
struct OffsetAdvice {
    calm_s: u32,
    /// The last seconds' readings, newest in bit 0: 1 where it asked.
    wanted: u8,
    disturbances: u64,
}

impl OffsetAdvice {
    /// Seconds without a disturbance before a reading counts.
    const SETTLE_S: u32 = 5;
    /// The advice is given when the need holds in this many of the last
    /// [`Self::WINDOW_S`] seconds (not in a row: a jittery stream asks in
    /// some seconds only).
    const HOLD_S: u32 = 3;
    const WINDOW_S: u32 = 5;

    /// Takes one second: the packets that arrived in it, the running total
    /// of disturbances (stops and returns, sleeps, interface returns, sender
    /// restarts: anything that only grows), whether the stream's own clock
    /// has settled, and whether this second's reading asks for a bigger
    /// offset. Gives whether to say so.
    fn second(&mut self, packets: u64, disturbances: u64, settled: bool, wanted: bool) -> bool {
        if packets == 0 || disturbances != self.disturbances || !settled {
            self.calm_s = 0;
            self.wanted = 0;
            self.disturbances = disturbances;
            return false;
        }
        self.calm_s += 1;
        if self.calm_s <= Self::SETTLE_S {
            return false;
        }
        self.wanted = (self.wanted << 1 | wanted as u8) & ((1 << Self::WINDOW_S) - 1);
        wanted && self.wanted.count_ones() >= Self::HOLD_S
    }
}

/// How long PTP must have stayed locked to one leader on a wired link with
/// its jitter above [`JITTER_HINT_NS`] before the hint is said. Both come
/// from one network (a wired link whose switch mishandled PTP showed 11 to
/// 18 µs, and 1 to 3 µs once its AES67 profile was on; on a healthy network
/// the figure sat at 11 to 16 µs for over 30 s after a change of
/// grandmaster, then fell to 1 to 2 µs, hence 60 s) and are UNVERIFIED on
/// any other. The count restarts when the leader changes or PTP relocks.
const JITTER_HINT_AFTER_S: u32 = 60;
const JITTER_HINT_NS: f64 = 10_000.0;

/// Says, once per run, that high PTP jitter on a wired link points at the
/// switch.
#[derive(Default)]
struct JitterHint {
    high_s: u32,
    told: bool,
    leader: Option<String>,
}

impl JitterHint {
    /// Takes one second of PTP: the follower's jitter if this machine is
    /// locked to a leader, the link kind, and whether the platform is one
    /// the hint is given on (Linux only: on a Mac with a USB adapter 14 to
    /// 77 µs is normal on a correct switch).
    fn second(&mut self, jitter_ns: Option<f64>, link: LinkKind, linux: bool) -> Option<String> {
        match jitter_ns {
            Some(jitter) if linux && link == LinkKind::Wired && jitter > JITTER_HINT_NS => {
                self.high_s += 1
            }
            _ => self.high_s = 0,
        }
        if self.told || self.high_s < JITTER_HINT_AFTER_S {
            return None;
        }
        self.told = true;
        Some(format!(
            "PTP jitter has stayed above {:.0} µs for {JITTER_HINT_AFTER_S} s on a wired link. \
             Either a switch is delaying PTP messages (look for an AES67 or pro-AV profile on a \
             managed switch), or this machine's own network adapter is (USB adapters often \
             do); other devices may then disagree with this machine about the time. See \
             docs/TROUBLESHOOTING.md, \"Crunchy or stuttering audio at a Dante device playing \
             our stream\".",
            JITTER_HINT_NS / 1e3
        ))
    }

    /// As [`JitterHint::second`], from a clock's status.
    fn status(&mut self, status: &ClockStatus, link: LinkKind) -> Option<String> {
        let following = status.role == Role::Follower && status.follower.state.has_time();
        let leader = status.grandmaster().map(|g| g.to_string());
        if leader != self.leader {
            self.leader = leader;
            self.high_s = 0;
        }
        self.second(
            following.then_some(status.follower.jitter_ns),
            link,
            cfg!(target_os = "linux"),
        )
    }
}

/// Takes the session's health as it is now and gives something to say when
/// it has changed kind since it was last taken, once per change: a read from
/// the network that starts failing (and not again while the error's words
/// change), working again, or the receiving thread ending, which is for good.
fn health_change(told: &mut Health, now: Health) -> Option<String> {
    if std::mem::discriminant(told) == std::mem::discriminant(&now) {
        return None;
    }
    let line = match (&*told, &now) {
        (_, Health::Failing { error }) => {
            format!(
                "Reading from the network is failing: {}.",
                error.trim_end_matches('.')
            )
        }
        (Health::Failing { .. }, Health::Running) => {
            "Reading from the network works again.".to_string()
        }
        (_, Health::Stopped) => {
            "The receiving thread has stopped; no more packets will arrive.".to_string()
        }
        // Stopped does not come back.
        (_, Health::Running) => return None,
        // A state a newer library added: not said.
        _ => return None,
    };
    *told = now;
    Some(line)
}

/// Lateness beyond any delay is said at most this often.
const LATE_SAID_GAP_NS: i64 = 10_000_000_000;

/// A line for `count` counted resyncs of the player since the last line,
/// naming the rule that made the last of them and how far off the read
/// position was, so that a run on hardware says why it jumped.
/// One line, said with the once-a-second figures: how many resyncs since
/// the last line, which rule made the last, and what the card's callback
/// and the clock did in its block (`detail`, from
/// [`anyway_stream_audio::ResyncDetail`]'s words).
fn resync_line(
    count: u64,
    last: Option<(anyway_stream::playout::ResyncRule, f64)>,
    detail: Option<&str>,
) -> Option<String> {
    let (rule, error_ms) = last?;
    let why = match rule {
        anyway_stream::playout::ResyncRule::Step => format!(
            "the read position was {error_ms:+.3} ms from where the clock says, beyond 2 ms \
             for 3 blocks in a row"
        ),
        anyway_stream::playout::ResyncRule::Jump => format!(
            "the read position was {error_ms:+.3} ms from where the clock says, beyond 50 ms \
             at once"
        ),
        anyway_stream::playout::ResyncRule::Asked => "the stream was re-anchored".to_string(),
        _ => format!("{error_ms:+.3} ms off"),
    };
    Some(format!(
        "Playback resynced{}: the last because {why}{}.",
        match count {
            1 => String::new(),
            n => format!(" {n} times since the last line"),
        },
        match detail {
            Some(detail) => format!(" ({detail})"),
            None => String::new(),
        }
    ))
}

/// The most `anyway receive --link-offset-ms` takes: three times the
/// latest a packet was seen to run anywhere (Wi-Fi stalls of up to 640
/// ms), and the receiver's buffer holds twice it.
const MAX_LINK_OFFSET_MS: f64 = 2000.0;

fn link_offset_ms(text: &str) -> std::result::Result<f64, String> {
    let ms: f64 = text
        .parse()
        .map_err(|_| format!("{text:?} is not a number"))?;
    if !(0.0..=MAX_LINK_OFFSET_MS).contains(&ms) {
        return Err(format!(
            "{ms} ms is out of range: 0 to {MAX_LINK_OFFSET_MS:.0}"
        ));
    }
    Ok(ms)
}

/// The delay a recording card should move to, when packets have been
/// running `late` frames behind the earliest and that is more than the
/// delay allows: that much and `spare` more, up to `ceiling`. `None`
/// while the delay covers it.
fn raised_delay(delay: u32, late: u32, spare: u32, ceiling: u32) -> Option<u32> {
    let needed = (late + spare).min(ceiling);
    (late > delay && needed > delay).then_some(needed)
}

// --------------------------------------------------------------------- ptp

fn ptp(
    interface: Ipv4Addr,
    options: PtpOptions,
    seconds: Option<u64>,
    measure: bool,
    lead: Option<join::LeadOn>,
) -> Result<()> {
    let service = Arc::new(start_ptp(interface, options)?);
    let reporter = ptp_status::Reporter::start("ptp", Purpose::Audio, &service);
    let mut joined = lead
        .map(|lead| join::Joined::start(&service, interface, &lead))
        .transpose()?;
    say!(
        "PTP domain {}, {}",
        options.domain,
        stamping_words(service.timestamping(), service.kernel_timestamps())
    );
    let until = until(seconds);
    let (mut cursor, mut said) = (0, PtpNarration::default());
    let mut jitter_hint = JitterHint::default();
    let mut next_status = local_now_ns() + 1_000_000_000;
    let mut counted = String::new();
    let mut another_program = false;
    let mut peer_said = String::new();
    let mut unicast_said = UnicastNarration::default();
    let mut serving_said = Default::default();
    let mut quality_said = String::new();
    let mut card_said = (false, false);
    let mut requests_said = None;
    let mut departures_said = None;
    while running(until) {
        std::thread::sleep(Duration::from_millis(50));
        // What happened, as it happens, then the lock it left.
        for timed in service.events(&mut cursor) {
            if let Some(line) = said.event(&timed.event, service.link()) {
                println!("{line}");
            }
        }
        let status = service.status();
        if let Some(line) = said.lock(status.locked()) {
            println!("{line}");
        }
        for line in reporter.lines() {
            println!("{line}");
        }
        for line in joined.iter_mut().flat_map(|joined| joined.lines(&service)) {
            println!("{line}");
        }
        if let Some(joined) = &joined {
            reporter.leading(joined.leading());
        }
        if local_now_ns() < next_status {
            continue;
        }
        next_status = local_now_ns() + 1_000_000_000;
        println!("{}", ptp_serve_line(&status, service.link()));
        for line in unicast_said.lines(service.unicast_status()) {
            println!("{line}");
        }
        if let Some(serving) = service.unicast_serving().filter(|now| *now != serving_said) {
            println!("  {serving}");
            serving_said = serving;
        }
        if measure {
            println!("{}", measure_line(&service, &status));
            for line in joined.iter().flat_map(join::Joined::measure_lines) {
                println!("{line}");
            }
        }
        let uncertain = service.departure_stamps().uncertainty_ns;
        if let Some(line) = departures_line(&mut departures_said, uncertain) {
            println!("{line}");
        }
        if let Some(card) = service.hardware_status() {
            let now = (card.fallen_back, card.failing);
            if now != card_said {
                let why = card.why.map(HardwareRefusal::explain).unwrap_or_default();
                if card.failing {
                    say!(
                        "PTP: ERROR: not timing: {why}, and --ptp-hardware-timestamps required \
                         forbids software stamps"
                    );
                } else if card.fallen_back {
                    say!(
                        "PTP: software timestamps until the network card can be used again: {why}"
                    );
                } else if card_said.0 {
                    say!("PTP: the network card can be used again: hardware timestamps");
                }
                card_said = now;
            }
            if card.delay_reqs != requests_said {
                requests_said = card.delay_reqs;
                if let Some(why) = requests_said {
                    let how = match PTP_HARDWARE.load(Ordering::Relaxed) {
                        2 => "are not answered",
                        _ => "are answered with software timestamps",
                    };
                    say!(
                        "PTP: some followers' Delay_Reqs {how}; the others keep the card's. {}",
                        why.explain()
                    );
                }
            }
        }
        // What the grandmaster says of its time, when it changes.
        if let Some(line) = status
            .grandmaster_quality
            .map(quality_line)
            .filter(|line| *line != quality_said)
        {
            println!("{line}");
            quality_said = line;
        }
        // The link to the peer, on a P2P port, when it changes by a
        // tenth of a microsecond or more.
        if let Some(line) = peer_delay_line(&status.peer_delay).filter(|line| *line != peer_said) {
            println!("{line}");
            peer_said = line;
        }
        // ptp4l, say, beside this one: when it comes and when it goes.
        if status.another_program != another_program {
            another_program = status.another_program;
            say!("{}", another_program_line(another_program));
        }
        // What was not measured, when it changes.
        if let Some(line) = ptp_counted_line(&status).filter(|line| *line != counted) {
            println!("{line}");
            counted = line;
        }
        if let Some(line) = jitter_hint.status(&status, service.link()) {
            say!("{line}");
        }
        if let (LockState::Locking, Some(a)) = (status.follower.state, status.follower.announce) {
            println!(
                "  grandmaster priority {}/{} class {} accuracy 0x{:02x} steps {}",
                a.priority1, a.priority2, a.clock_class, a.clock_accuracy, a.steps_removed
            );
        }
    }
    Ok(())
}

/// Which PTP messages are stamped by what, said once as `anyway ptp`
/// starts: with the card's stamps, event messages (Sync, Delay_Req) both
/// ways by the card, general ones (Announce, Follow_Up, Delay_Resp) on
/// arrival by the kernel or this program, which only their order needs.
fn stamping_words(stamping: Timestamping, kernel: bool) -> String {
    let general = if kernel { "the kernel" } else { "this program" };
    match stamping {
        Timestamping::Hardware => format!(
            "event messages (Sync, Delay_Req) stamped both ways by the network card; \
             general messages (Announce, Follow_Up, Delay_Resp), which are not timed, on \
             arrival by {general}"
        ),
        _ => format!(
            "event messages stamped on arrival by {general}, and on departure by the kernel \
             where it does (Linux, with most drivers), else by this program"
        ),
    }
}

/// What to say of departures timed by nothing better than their send call
/// (`uncertain`: how far off they may be, ns): the first time, when it
/// grows to twice what was `said`, and when it is over.
fn departures_line(said: &mut Option<i64>, uncertain: Option<i64>) -> Option<String> {
    match (*said, uncertain) {
        (None, Some(ns)) => {
            *said = uncertain;
            Some(format!(
                "departures are not stamped by the system or the network card: taken as the \
                 middle of the send call, and may be off by up to {:.1} µs",
                ns as f64 / 1e3
            ))
        }
        (Some(before), Some(ns)) if ns >= before.saturating_mul(2) => {
            *said = uncertain;
            Some(format!(
                "departures may now be off by up to {:.1} µs",
                ns as f64 / 1e3
            ))
        }
        (Some(_), None) => {
            *said = None;
            Some("departures are stamped by the system or the network card again".to_string())
        }
        _ => None,
    }
}

/// One line of `anyway ptp --measure`: key=value pairs, `-` for none.
fn measure_line(service: &PtpService, status: &ClockStatus) -> String {
    let some = |value: Option<i64>| value.map_or("-".to_string(), |v| v.to_string());
    let stamping = match service.timestamping() {
        Timestamping::Hardware => "hardware",
        Timestamping::Kernel => "kernel",
        _ => "software",
    };
    let mut line = format!(
        "measure t_ns={} stamping={stamping} locked={} offset_ns={} delay_ns={} jitter_ns={:.0} drift_ppm={:.3} time_error_ns={}",
        local_now_ns(),
        status.locked(),
        some(status.offset_ns),
        some(status.follower.path_delay_ns),
        status.follower.jitter_ns,
        status.follower.drift_ppm,
        some(status.follower.time_error_ns),
    );
    line.push_str(&format!(
        " last_delay_ns={} negative_delays={}",
        some(status.follower.last_path_delay_ns),
        status.follower.negative_path_delays,
    ));
    let left = service.departure_stamps();
    line.push_str(&format!(
        " tx_card={} tx_kernel={} tx_middle={} tx_dropped={} tx_uncertainty_ns={}",
        left.card,
        left.kernel,
        left.middle,
        left.dropped,
        some(left.uncertainty_ns),
    ));
    // The time given against the system's own (TAI), which says how right it
    // is where both ends keep one system clock, as in network namespaces.
    let before = local_now_ns();
    let system = net::system_tai_ns();
    let at = before + (local_now_ns() - before) / 2;
    line.push_str(&format!(
        " minus_system_tai_ns={}",
        some(service.clock().map(|model| model.ptp_ns(at) - system)),
    ));
    if status.peer_delay.mechanism == DelayMechanism::P2P {
        line.push_str(&format!(
            " link_delay_ns={} last_link_delay_ns={} negative_link_delays={} neighbor_rate_ppm={} \
             pdelay_multiple={} pdelay_held={} pdelay_clean_needed={}",
            some(status.peer_delay.mean_link_delay_ns),
            some(status.peer_delay.last_link_delay_ns),
            status.peer_delay.negative_link_delays,
            status
                .peer_delay
                .neighbor_rate_ratio
                .map_or("-".to_string(), |r| format!("{:.3}", (r - 1.0) * 1e6)),
            status.peer_delay.multiple_responders,
            status.peer_delay.rounds_held,
            status.peer_delay.clean_rounds_needed,
        ));
    }
    if let Some(card) = service.hardware_status() {
        line.push_str(&format!(
            " card_offset_ns={} card_freq_ppb={:.1} card_locked={} card_steps={} tx_stamped={} tx_missed={} rx_unstamped={} rx_local_software={} across_step={} heals={} fallen_back={} cross_window_ns={} media_from_card={}",
            some(card.offset_ns),
            card.frequency_ppb,
            card.servo_locked,
            card.steps,
            card.tx_stamped,
            card.tx_missed,
            card.rx_unstamped,
            card.rx_local_software,
            card.across_step,
            card.heals,
            card.fallen_back,
            card.cross_window_ns,
            card.media_from_card,
        ));
    }
    line
}

/// What the peer delay mechanism measures, on a P2P port: the link delay
/// to the peer (to a tenth of a microsecond), the peer, and how often it
/// is asked. `None` on an E2E port. Its rate against this clock is in
/// `--measure`'s lines.
fn peer_delay_line(peer: &PeerDelayStatus) -> Option<String> {
    if peer.mechanism != DelayMechanism::P2P {
        return None;
    }
    let link = peer
        .mean_link_delay_ns
        .map_or("not measured yet".to_string(), |ns| {
            format!("{:.1} µs", ns as f64 / 1e3)
        });
    let to = peer
        .peer
        .map_or(String::new(), |p| format!(" to {}", p.clock));
    let held = match peer.clean_rounds_needed {
        0 => String::new(),
        n => format!(
            "; more than one port answers: held until {n} more requests are answered by one"
        ),
    };
    Some(format!(
        "  peer delay (P2P): link {link}{to}, {}{held}",
        match peer.log_min_pdelay_req_interval.clamp(-7, 5) {
            log if log < 0 => format!("{} Pdelay_Reqs a second", 1u32 << -log),
            log => format!("a Pdelay_Req every {} s", 1u32 << log),
        }
    ))
}

/// What the followed grandmaster's Announce says of its time.
fn quality_line(quality: GrandmasterQuality) -> String {
    let traceable = match (quality.time_traceable, quality.frequency_traceable) {
        (true, true) => "time and frequency traceable",
        (true, false) => "time traceable",
        (false, true) => "frequency traceable",
        (false, false) => "not traceable",
    };
    format!(
        "  grandmaster time: {traceable}, {} timescale, UTC offset {} s{}, class {}, \
         accuracy 0x{:02x}, source 0x{:02x}",
        if quality.ptp_timescale { "PTP" } else { "ARB" },
        quality.utc_offset,
        if quality.utc_offset_valid {
            ""
        } else {
            " (not valid)"
        },
        quality.clock_class,
        quality.clock_accuracy,
        quality.time_source
    )
}

/// Said when another PTP program is found on this computer, and when it has
/// gone ([`ClockStatus::another_program`]).
fn another_program_line(there: bool) -> &'static str {
    if there {
        "PTP: another PTP program, or another Anyway, runs on this computer (it has UDP port 319 \
         too). Let only one of them serve: they may not hear each other"
    } else {
        "PTP: the other PTP program on this computer has gone"
    }
}

/// What the PTP service dropped, did not answer, or noticed, since it
/// started, when any: the counts in [`ClockStatus`] that the bounds keep.
fn ptp_counted_line(status: &ClockStatus) -> Option<String> {
    let counts = [
        (status.syncs_refused, "Syncs dropped (over 512 a second)"),
        (status.duplicate_syncs, "duplicate Syncs"),
        (status.delay_resps_refused, "Delay_Resps refused"),
        (
            status.off_link_discarded,
            "messages from another interface or subnet",
        ),
        (
            status.arrivals_unchecked,
            "messages heard unchecked (interface not found)",
        ),
        (status.path_delay_changes, "path delay changes"),
        (status.delay_reqs_refused, "Delay_Reqs unanswered"),
        (status.leader_contested, "times the leader was contested"),
        (
            status.peer_delay.responses_missing,
            "Pdelay_Reqs with no answer",
        ),
        (
            status.peer_delay.responses_refused,
            "Pdelay answers refused",
        ),
        (
            status.peer_delay.multiple_responders,
            "Pdelay_Reqs answered by more than one port",
        ),
        (
            status.peer_delay.rounds_held,
            "Pdelay answers held after more than one port answered",
        ),
        (
            status.peer_delay.requests_refused,
            "Pdelay_Reqs unanswered (rate)",
        ),
        (
            status.peer_delay.other_mechanism,
            "messages of the other delay mechanism ignored",
        ),
    ];
    let said: Vec<String> = counts
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
    (!said.is_empty()).then(|| format!("  counted: {}", said.join(", ")))
}

/// A signed time, in the unit that suits it: "+276.000 s", "-3.5 µs".
fn signed_time(ns: i64) -> String {
    let sign = if ns < 0 { "-" } else { "+" };
    format!("{sign}{}", time_words(ns.unsigned_abs()))
}

/// A length of time, in the unit that suits it.
fn time_words(ns: u64) -> String {
    let ns_f = ns as f64;
    match ns {
        0..1_000 => format!("{ns} ns"),
        1_000..1_000_000 => format!("{:.1} µs", ns_f / 1e3),
        1_000_000..1_000_000_000 => format!("{:.3} ms", ns_f / 1e6),
        _ => format!("{:.3} s", ns_f / 1e9),
    }
}

/// What the `ptp` command says of the clock's events and lock as they
/// happen, in lines with no time of day in them.
#[derive(Default)]
struct PtpNarration {
    /// Whether this machine was serving, after the last event.
    serving: bool,
    /// Whether it had a time to give at the last look; `None` before the
    /// first.
    locked: Option<bool>,
    /// Whether it lost its lock at some point after having one.
    lost: bool,
}

impl PtpNarration {
    /// The line for one event, if it gets one.
    fn event(&mut self, event: &PtpEvent, link: LinkKind) -> Option<String> {
        let line = match *event {
            PtpEvent::Serving { carried_on } => {
                self.serving = true;
                if carried_on {
                    "PTP: took over as grandmaster, carrying on the time it followed".to_string()
                } else {
                    "PTP: took over as grandmaster, serving its own time".to_string()
                }
            }
            PtpEvent::Following { grandmaster } if self.serving => {
                self.serving = false;
                format!("PTP: yielded to {grandmaster}")
            }
            PtpEvent::Following { grandmaster } => format!("PTP: following {grandmaster}"),
            PtpEvent::Locked { grandmaster } => format!("PTP: locked to {grandmaster}"),
            PtpEvent::LeaderLost { grandmaster } => format!("PTP: lost grandmaster {grandmaster}"),
            PtpEvent::LockFailed {
                grandmaster,
                off_by_ns,
            } => format!(
                "PTP: the lock to {grandmaster} was a false one (a Sync {} off it); no time \
                 until relocked",
                signed_time(off_by_ns)
            ),
            PtpEvent::LeaderContested { leader } => format!(
                "PTP: another host seems to be sending Syncs as leader {} port {}; PTP is \
                 unauthenticated and the time given can be pulled by it: find it on the network",
                leader.clock, leader.port
            ),
            PtpEvent::PathDelayChanged {
                grandmaster,
                from_ns,
                to_ns,
            } => format!(
                "PTP: the path delay to {grandmaster} went from {} to {}; no time until \
                 relocked",
                signed_time(from_ns),
                signed_time(to_ns)
            ),
            PtpEvent::NoSync {
                grandmaster,
                barred_ns: None,
            } => format!(
                "PTP: grandmaster {grandmaster} announces but sends no Sync; still followed, no \
                 lock, until its Syncs return"
            ),
            PtpEvent::NoSync {
                grandmaster,
                barred_ns: Some(barred_ns),
            } => format!(
                "PTP: grandmaster {grandmaster} announces but sends no Sync; another leader is \
                 followed, and it is not for {} s",
                barred_ns / 1_000_000_000
            ),
            PtpEvent::Slewing { by_ns, duration_ns } => format!(
                "PTP: slewing from offset {} over {}",
                signed_time(by_ns),
                time_words(duration_ns.unsigned_abs())
            ),
            PtpEvent::TimeStepped { by_ns } => {
                format!("PTP: time stepped by {}", signed_time(by_ns))
            }
            PtpEvent::AnnounceIntervalDiffers {
                leader,
                stated_log,
                own_log,
            } => format!(
                "PTP: warning: {leader} announces every {} s and this machine expects every {} s, \
                 which strict counts its time-outs in: give both the same interval \
                 (--ptp-announce-interval {stated_log}){}",
                2f64.powi(stated_log.into()),
                2f64.powi(own_log.into()),
                if stated_log > own_log {
                    ", or they may take the lead from each other again and again"
                } else {
                    ""
                },
            ),
            PtpEvent::UtcOffsetDisputed { leaders_s, host_s } => format!(
                "PTP: serving the time of the grandmaster that went, with its UTC offset, {leaders_s} \
                 s, though this machine has {host_s} s; not announced as valid"
            ),
            PtpEvent::NotServing(why) => {
                self.serving = false;
                format!("PTP: not serving: {}", why_not_serving(why, link))
            }
            PtpEvent::LateSyncStamps {
                count,
                slowest_send_ns,
            } => format!(
                "PTP: {count} Sync{} sent slowly (up to {}); their Follow_Ups went, their \
                 times less exact",
                if count == 1 { "" } else { "s" },
                time_words(slowest_send_ns.unsigned_abs())
            ),
            PtpEvent::StepHeld { grandmaster, by_ns } => format!(
                "PTP: grandmaster {grandmaster}'s time jumped by {}, beyond --ptp-max-step; \
                 held, not followed (restart to follow it)",
                signed_time(by_ns)
            ),
            PtpEvent::GrandmasterRefused { grandmaster } => {
                format!("PTP: grandmaster {grandmaster} is not on the allow-list; not followed")
            }
            PtpEvent::Resumed { slept_ns } => {
                let then = if self.serving {
                    "stopped serving, listening again"
                } else {
                    "no time until relocked"
                };
                self.serving = false;
                format!(
                    "PTP: resumed after sleeping {}; {then}",
                    time_words(slept_ns.unsigned_abs())
                )
            }
            _ => return None,
        };
        Some(line)
    }

    /// A line when the clock loses its time, or has one again after losing
    /// it.
    fn lock(&mut self, locked: bool) -> Option<String> {
        let before = self.locked.replace(locked);
        match (before, locked) {
            (Some(true), false) => {
                self.lost = true;
                Some("PTP: lock lost".to_string())
            }
            (Some(false), true) if self.lost => Some("PTP: lock regained".to_string()),
            _ => None,
        }
    }
}

// ----------------------------------------------------------------- receive

/// Where received audio is played.
enum Output {
    None,
    Default,
    Named(String),
}

/// How the stream to receive is described.
enum StreamSource {
    /// Found by name on the network.
    Named(String, Lookup),
    /// Fetched from its device, whose address is known.
    Rtsp(String),
    SdpFile(PathBuf),
}

/// `receive --card-headroom` is refused when there is no card to play to
/// (`has_card`: `--play`, `--device` or `--card`), rather than ignored.
fn headroom_has_a_card(card_headroom: bool, has_card: bool) -> Result<()> {
    if card_headroom && !has_card {
        return Err(
            "--card-headroom needs a sound card to play to: give --play, --device or --card".into(),
        );
    }
    Ok(())
}

/// The guard's words for a status line, after `before`, when it changed
/// anything on the way to the card; nothing when it did not.
fn guard_note(counts: anyway_stream::output_guard::GuardCounts, before: &str) -> String {
    anyway_stream::output_guard::guard_words(counts)
        .map(|words| format!("{before}{words}"))
        .unwrap_or_default()
}

/// `receive`'s choices for a stream sent twice (SMPTE ST 2022-7).
struct TwoLegs {
    /// `--secondary-interface`.
    secondary: Option<Ipv4Addr>,
    /// `--primary-only`.
    primary_only: bool,
    /// `--redundancy-class`.
    class: ReceiverClass,
}

#[allow(clippy::too_many_arguments)]
fn receive(
    interface: Ipv4Addr,
    options: PtpOptions,
    source: StreamSource,
    wav_path: Option<(PathBuf, Option<String>)>,
    seconds: Option<u64>,
    link_offset_ms: Option<f64>,
    output: Output,
    stream_clock: bool,
    hold_delay: bool,
    sync_failure: OnSyncFailure,
    card: Option<CardAsk>,
    card_headroom: bool,
    two_legs: TwoLegs,
) -> Result<()> {
    // The first stream (a description that offers none readable is refused
    // with the reason), and what its description says beyond it: the
    // sources its include-mode source filter allows (none for a stream
    // without one, with an exclude filter, or naming a source by host name:
    // those are received from any source), and its media clock
    // (`mediaclk`).
    let first_stream = |sdp: &str| -> Result<(StreamInfo, StreamDescription)> {
        let stream = description_stream(sdp)?;
        let described = StreamDescription::from_sdp(&Sdp::parse(sdp)?, &stream);
        Ok((stream, described))
    };
    // Where its description came from is where it is read again, should
    // the sender restart on a new media clock offset.
    let (mut stream, mut described, text) = match source {
        StreamSource::SdpFile(path) => {
            let text = std::fs::read_to_string(&path)?;
            let (stream, described) = first_stream(&text)?;
            (stream, described, text)
        }
        StreamSource::Rtsp(url) => {
            let sdp = anyway_stream::ravenna::describe_url(&url, Duration::from_secs(3))
                .map_err(|error| format!("could not fetch {url}: {error}"))?;
            let (stream, described) = first_stream(&sdp)?;
            (
                stream,
                described.read_again_from(DescriptionSource::Rtsp { url }),
                sdp,
            )
        }
        StreamSource::Named(name, lookup) => {
            // The browser leaves the sources to be read from the text.
            let (stream, found, text) = find_stream(interface, &name, &lookup)?;
            let described = StreamDescription::from_sdp(&Sdp::parse(&text)?, &stream);
            (stream, described.read_again_from(found.source), text)
        }
    };
    // A stream sent twice (ST 2022-7) is received on each of its legs,
    // each from its own section's sources.
    let sdp = Sdp::parse(&text)?;
    let plan = redundant::plan(
        &sdp,
        &stream,
        interface,
        two_legs.secondary,
        two_legs.primary_only,
    );
    if let Some(note) = &plan.note {
        say!("{note}");
    }
    // The group's first leg, where the stream chosen is another of its
    // legs: what is received alone, and what a fallback to one leg takes.
    if let Some(primary) = plan.primary.filter(|p| *p != stream) {
        described = described.sources(sdp.include_sources(primary.destination).unwrap_or_default());
        stream = primary;
    }
    let one_leg = (stream.clone(), described.clone());
    let mut legs = plan.legs;
    if legs.is_some() {
        // Each leg's sources are its own, so the description's are not
        // taken for the session.
        described = described.sources(Vec::new());
    }
    say!("Receiving {stream}");
    if let Some(note) = encoding_note(stream.encoding) {
        say!("receive: {note}.");
    }

    let rate = stream.sample_rate;
    let channels = stream.channels as usize;
    let ms_to_frames = |ms: f64| (ms * rate as f64 / 1000.0).round() as u32;
    let frames_to_ms = |frames: f64| frames * 1000.0 / rate as f64;

    // The clock the stream names, if it is to be used at all: not for a
    // stream whose media clock is the sender's own, which is timed from
    // its packets whatever clock it names.
    let names_ptp = matches!(
        stream.ref_clock,
        RefClock::Ptp { .. } | RefClock::PtpTraceable
    );
    let ptp = if names_ptp && !stream_clock && described.media_clock.follows_reference() {
        let options = match &stream.ref_clock {
            RefClock::Ptp { domain, .. } => {
                let mut changed = options;
                changed.domain = *domain;
                changed
            }
            _ => options,
        };
        Some(Arc::new(start_ptp(interface, options)?))
    } else {
        None
    };
    // `anyway ptp status` shows it: a thread of its own, not this one.
    let _reporter = ptp
        .as_ref()
        .map(|ptp| ptp_status::Reporter::start("receive", Purpose::Audio, ptp));
    let locked = ptp
        .as_ref()
        .is_some_and(|ptp| wait_for_lock(ptp, 15).is_some());
    let receive_options = {
        let mut options = ReceiveOptions::default();
        options.no_reports = !RTCP.load(Ordering::Relaxed);
        options.stream_clock = stream_clock;
        options.hold_delay = hold_delay;
        options.read_behind_frames = link_offset_ms.map(ms_to_frames);
        options.on_sync_failure = sync_failure;
        options
    };
    let redundancy = RedundancyOptions::new(two_legs.class);
    let two = match &legs {
        Some(each) => match ReceiveSession::start_redundant(
            each,
            ReceiveClock::Ptp(ptp.clone()),
            receive_options,
            redundancy,
            described.clone(),
        ) {
            Ok(session) => Some(session),
            Err(error) => {
                // Played on one leg, as before ST 2022-7, rather than not
                // at all.
                say!(
                    "receive: the stream's legs cannot be received together ({error}); \
                     receiving its first leg alone (--primary-only says so from the start)."
                );
                legs = None;
                (stream, described) = one_leg.clone();
                None
            }
        },
        None => None,
    };
    let sources = described.sources.clone();
    let session = match two {
        Some(session) => session,
        None => ReceiveSession::start_with(
            ReceiveTarget::one(interface, &stream),
            ReceiveClock::Ptp(ptp.clone()),
            receive_options,
            described,
        )?,
    };
    if let Some(legs) = &legs {
        say!(
            "{}",
            redundant::start_line(legs, two_legs.class, redundancy.network_allowance_ms())
        );
        for leg in 0..legs.len() {
            if let Some(warning) = session.leg_source_warning(leg) {
                say!("receive: leg {}: {warning}", redundant::leg_name(leg));
            }
        }
    }
    let path = |interface, stream: &StreamInfo, sources: &[Ipv4Addr]| strangers::Path {
        interface,
        group: stream.destination,
        port: stream.port,
        sources: sources.to_vec(),
    };
    let mut strangers = strangers::Strangers::new(match &legs {
        Some(legs) => legs
            .iter()
            .map(|leg| path(leg.interface, &leg.stream, &leg.sources))
            .collect(),
        None => vec![path(interface, &stream, &sources)],
    });
    if let Some(warning) = session.source_warning() {
        say!("receive: {warning}");
    }
    // Changed when a description read again re-times the stream (see
    // `ReceiveEvent::RetimedFromPackets`).
    let mut stream_timed = session.stream_timed();
    match session.timing() {
        Timing::Ptp => {
            if let (Some(ptp), RefClock::Ptp { grandmaster, .. }) = (&ptp, &stream.ref_clock) {
                if ptp.status().grandmaster() != Some(*grandmaster) {
                    say!(
                        "warning: the stream is timed by grandmaster {grandmaster}, \
                         but this network's grandmaster is {}",
                        ptp.status().grandmaster().unwrap_or_default()
                    );
                }
            }
        }
        Timing::Stream { why } => {
            if let Some(refused) = fallback_refused(why, SYNC_FALLBACK.load(Ordering::Relaxed)) {
                return Err(refused.into());
            }
            say!("Timing from the stream's own packets: {}.", why_words(why))
        }
        // A way of timing a newer library added.
        other => say!("Timing: {other:?}."),
    }
    if legs.is_some() && stream_timed {
        say!(
            "receive: timed from its own packets, the network is allowed {STREAM_ALLOWANCE_MS} ms: \
             losing either leg is not heard while they are no further apart than the class allows."
        );
    }
    if hold_delay && !stream_timed {
        say!("--hold-delay applies only when the stream is timed from its own packets; ignored.");
    }
    // A lock that comes after all is worth a word.
    let mut awaiting_lock = stream_timed && ptp.is_some() && !locked;

    let clock = session.clock();
    // Read again each pass: a sender that restarts may be re-anchored on
    // a new offset (see anyway_stream::anchor).
    let mut media = session.media();
    let mut session_events = 0u64;
    let mut ptp_events = 0u64;
    // Said as the `ptp` command says it (one formatter for both).
    let mut narration = PtpNarration::default();
    if let Some(ptp) = &ptp {
        // What it did while locking was said, or not needed.
        ptp.events(&mut ptp_events);
    }
    let running_late = session.running_late();
    // The offset this loop reads the stream at, for the file and the
    // level; the sound card keeps its own (see audio::start_playback).
    // A card is heard as it plays, so it reads as close behind as playing
    // would.
    let mut link_offset = match (&card, link_offset_ms) {
        (Some(_), None) if stream_timed => ms_to_frames(STREAM_ALLOWANCE_MS),
        _ => session.read_behind_frames(),
    };
    let mut reader = session.reader();

    let mut wav = match &wav_path {
        Some((path, format)) => Some(wav::WavWriter::create(
            path,
            stream.channels,
            rate,
            record_format(format.as_deref(), stream.encoding),
        )?),
        None => None,
    };

    let device_name = match &output {
        Output::None => None,
        Output::Default => Some(None),
        Output::Named(name) => Some(Some(name.as_str())),
    };
    let player = match device_name {
        Some(name) => {
            let offset = match link_offset_ms {
                Some(ms) => LinkOffset::fixed(rate, ms_to_frames(ms)),
                None if stream_timed => LinkOffset::told(rate, ms_to_frames(STREAM_ALLOWANCE_MS)),
                // Fixed at the start (ST 2022-7 clause 7): raised when a
                // leg fails, it would be the gap the other leg prevents.
                None if legs.is_some() => LinkOffset::redundant(
                    rate,
                    ms_to_frames(redundancy.network_allowance_ms()),
                    ms_to_frames(anyway_stream::playout::MAX_OFFSET_MS as f64),
                ),
                None => LinkOffset::automatic(
                    rate,
                    ms_to_frames(play_allowance_ms(stream.frames_per_packet, rate)),
                ),
            };
            let player = audio::start_playback_anchored_with(
                name,
                reader.clone(),
                clock.clone(),
                running_late.clone(),
                media,
                offset,
                channels,
                session.anchor(),
                audio::OutputOptions::default().with_card_headroom(card_headroom),
            )?;
            say!("Playing on {}", player.description);
            Some(player)
        }
        None => None,
    };

    let until = until(seconds);
    let mut reading = ReadCursor::default();
    let mut audio = Vec::new();
    let mut peak = 0f32;
    let mut frames_written = 0u64;
    let mut last = session.stats();
    // What the sound card was given, exactly (see `anyway_stream::delivery`):
    // the totals each interval, and the runs of silence as they end.
    let played_rate = player.as_ref().map_or(0, |p| p.device_rate());
    let mut dropouts = player.as_ref().map(|p| {
        delivery_report::DropoutWatch::new(&p.stats.delivery_log(), local_now_ns(), played_rate)
    });
    let mut last_report_ns = local_now_ns();
    let totals = |player: &Option<audio::Player>| delivery_report::Totals {
        played: player
            .as_ref()
            .map(|p| delivery_report::Played::of(&p.stats.delivery())),
        packets: delivery_report::Packets::of(
            &session.counts(),
            stream.frames_per_packet as i64 * 1_000_000_000 / stream.sample_rate.max(1) as i64,
        ),
    };
    let mut last_totals = totals(&player);
    // Said once, as the sender says it: the receive thread's request for
    // real-time scheduling refused.
    let mut told_realtime = false;
    let mut last_gaps = 0u64;
    let mut last_faded = 0u64;
    let mut last_raises = 0u64;
    // An AM824 stream's AES3 signals: each said as it changes.
    let mut am824 = session.status_reader().map(Am824Display::new);
    let mut quiet = Quiet::default();
    let mut offset_advice = OffsetAdvice::default();
    let mut interface_away = false;
    let mut jitter_hint = JitterHint::default();
    let mut health = Health::Running;
    // A sound card's failure is said once, when it first appears.
    let mut told_failure = false;
    // A clock that goes away is carried on from the last it gave.
    let mut held: Option<ClockModel> = None;
    let mut next_report = local_now_ns() + 1_000_000_000;
    // Whether the stream may be read (see anyway_stream::anchor), and the frames
    // written as silence because it could not.
    let anchor = session.anchor();
    let mut held_frames = 0u64;
    // When lateness beyond any delay was last said, and the resyncs then.
    let mut late_said: Option<i64> = None;
    let mut resyncs_said = 0u64;
    // Why the session ended by itself, if it did.
    let mut ended = None;
    // Why the recording ended before the stream did, if it did.
    let mut unrecorded: Option<String> = None;
    // Not printed here: the card's cycles, and the recording, are this
    // thread's (see `lines`). Before it asks for real-time scheduling.
    let mut lines = lines::Lines::start()?;

    // A card in the sound server that programs record from. It runs when
    // this loop says so: one cycle each time a cycle's worth of the
    // stream is due by the stream's clock, so programs record at the
    // network's rate and hear the samples that were sent.
    let cycle = card
        .as_ref()
        .map_or(0, |ask| ms_to_frames(ask.cycle_ms as f64));
    // Under --rate-mismatch match, what PipeWire's survey allows, and the
    // probe of the force that follows (resampler-design §5).
    let mut card_watch = None;
    let mut card = match &card {
        Some(ask) => {
            let (force, said) = ask.plan(rate);
            for line in said {
                lines.say(line);
            }
            let card = card::start_source(&ask.name, channels, rate, cycle, force)?;
            card_watch = Some(rate_match::Watch::new(
                rate,
                force.is_some(),
                local_now_ns(),
            ));
            if card_headroom {
                card.allow_headroom();
            }
            lines.say(format!(
                "Programs can record from {}, {:.0} ms behind the stream",
                card.description,
                frames_to_ms(link_offset as f64)
            ));
            if !anyway_stream::realtime::promote_current_thread(1_000_000, 100_000) {
                lines.say("Real-time scheduling was refused; the card's timing will be looser.");
            }
            Some(card)
        }
        None => None,
    };
    // How the card meets PipeWire's graph, as last told.
    let mut card_told = card::GraphRate::Unknown;
    // The frame, by the stream's clock, at which the card's next cycle
    // is due.
    let mut cycle_due: Option<i64> = None;
    // How far behind the stream the card reads. Over Wi-Fi packets come
    // in bunches, and the delay grows to cover how late they run, unless
    // it was given.
    let mut card_delay = link_offset;
    let mut card_delay_grows = stream_timed && link_offset_ms.is_none();

    while running(until) && !lines.closed() {
        // Every pass (at most a few ms apart), not once a second: the log
        // of runs holds 64.
        if let Some(watch) = &mut dropouts {
            watch.drain(|line| lines.say(line));
        }
        for event in session.events(&mut session_events) {
            lines.say(format!("{event}"));
            match event {
                ReceiveEvent::SourcesFollowed { sources } => strangers.followed(&sources),
                ReceiveEvent::InterfaceGone => interface_away = true,
                ReceiveEvent::InterfaceBack { .. } => interface_away = false,
                ReceiveEvent::RetimedFromPackets { .. }
                | ReceiveEvent::RetimedByPtp { .. }
                | ReceiveEvent::SyncFailure { retimed: true, .. } => {
                    // Read as the stream would have been read had it
                    // started so; the sound card's offset follows by
                    // itself (`LinkOffset::follow_timing`: 60 ms and told
                    // how late packets run when timed from them).
                    stream_timed = matches!(session.timing_now(), Timing::Stream { .. });
                    link_offset = retimed_offset(
                        stream_timed,
                        card.is_some(),
                        link_offset_ms.map(ms_to_frames),
                        ms_to_frames,
                    );
                    if legs.is_some() && !stream_timed && link_offset_ms.is_none() {
                        // Timed by PTP again: the class's allowance, so
                        // the slower leg's repairs are in time.
                        link_offset = ms_to_frames(redundancy.network_allowance_ms());
                    }
                    card_delay = link_offset;
                    card_delay_grows = stream_timed && link_offset_ms.is_none();
                    awaiting_lock = false;
                    reading = ReadCursor::default();
                    cycle_due = None;
                    lines.say(format!(
                        "Now reading the stream {:.0} ms behind its clock.",
                        frames_to_ms(link_offset as f64)
                    ));
                }
                _ => {}
            }
        }
        if let Some(ptp) = &ptp {
            for timed in ptp.events(&mut ptp_events) {
                if let Some(line) = narration.event(&timed.event, ptp.link()) {
                    lines.say(line);
                }
            }
        }
        if let Some(reason) = session.ended() {
            ended = Some(reason);
            break;
        }
        let now_media = session.media();
        if now_media.offset != media.offset {
            // Re-anchored: the card's cycles are timed afresh.
            media = now_media;
            cycle_due = None;
        }
        let current = clock.clock();
        held = current.or(held);
        let block = match (&card, held) {
            (Some(_), Some(model)) => {
                let due_frame = *cycle_due.get_or_insert_with(|| {
                    let frame = media.frame(model.ptp_ns(local_now_ns()));
                    frame - frame.rem_euclid(cycle as i64) + cycle as i64
                });
                let due = model.local_ns(media.ptp_ns(due_frame));
                if (local_now_ns() - due).abs() > CARD_RESYNC_NS {
                    // This machine stalled, or the clock stepped: rejoin
                    // the present.
                    cycle_due = None;
                    continue;
                }
                net::sleep_until(due);
                cycle_due = Some(due_frame + cycle as i64);
                let late = running_late.load(Ordering::Relaxed);
                let (spare, ceiling) = (ms_to_frames(5.0), rate / 2);
                match raised_delay(card_delay, late, spare, ceiling) {
                    Some(delay) if card_delay_grows => {
                        card_delay = delay;
                        lines.say(format!(
                            "Card delay raised to {:.0} ms: packets were running late.",
                            frames_to_ms(delay as f64)
                        ));
                    }
                    _ => {}
                }
                let end = media.timestamp(due_frame).wrapping_sub(card_delay);
                Some((end.wrapping_sub(cycle), cycle as usize))
            }
            (Some(_), None) => {
                // No clock yet: nothing can be timed.
                std::thread::sleep(Duration::from_millis(5));
                None
            }
            (None, _) => {
                std::thread::sleep(Duration::from_millis(5));
                let target = held.map(|model| {
                    media
                        .timestamp_at(model.ptp_ns(local_now_ns()))
                        .wrapping_sub(link_offset)
                });
                reading.advance(reader.head(), target, rate)
            }
        };
        if let (false, Some(error)) = (told_failure, player.as_ref().and_then(|p| p.failed())) {
            lines.say(format!("audio device: {error}"));
            told_failure = true;
        }
        let now = local_now_ns();
        if let Some((from, frames)) = block {
            audio.resize(frames * channels, 0.0);
            if anchor.read().playing {
                reader.read(from, &mut audio);
            } else {
                // Held: the timestamps cannot be read with the offset in
                // use, so nothing is read with it.
                audio.fill(0.0);
                held_frames += frames as u64;
            }
            peak = audio.iter().fold(peak, |p, s| p.max(s.abs()));
            if let Some(card) = &mut card {
                card.put(&audio);
                card.start_cycle();
            }
            if let Some(file) = &mut wav {
                match file.write(&audio) {
                    Ok(false) => {}
                    Ok(true) => lines.say(format!(
                        "receive: the recording stopped after {:.1} s: a WAV file holds at \
                         most 4 GiB. The stream is still received.",
                        file.seconds(rate)
                    )),
                    // The sound goes on: only the recording ends.
                    Err(error) => {
                        let why = recording_failed(file.seconds(rate), &error);
                        lines.say(format!("receive: {why}. The stream is still received."));
                        (wav, unrecorded) = (None, Some(why));
                    }
                }
            }
            frames_written += frames as u64;
        }

        if now >= next_report {
            next_report = lines::next_due(next_report, now);
            let (stats, transit) = (session.stats(), session.take_transit());
            let counts = session.counts();
            let disturbances = counts.slept + counts.away + counts.sender_away + counts.restarts();
            let packets_now = stats.packets - last.packets;
            let timed = match (&ptp, current) {
                (_, Some(model)) if stream_timed && session.settled() => format!(
                    "stream-timed, {:+.1} ppm{}",
                    model.drift * 1e6,
                    if hold_delay { ", holding delay" } else { "" }
                ),
                _ if stream_timed => "stream-timed, settling".to_string(),
                (Some(ptp), Some(_)) => match ptp.status().role {
                    Role::Leader => "PTP grandmaster".to_string(),
                    _ => format!(
                        "PTP {}, jitter {:.0} µs",
                        lock_words(&ptp.status().follower),
                        ptp.status().follower.jitter_ns / 1e3
                    ),
                },
                _ => "PTP unlocked".to_string(),
            };
            if awaiting_lock && ptp.as_ref().is_some_and(|ptp| ptp.clock().is_some()) {
                awaiting_lock = false;
                lines.say("PTP lock is now available; restart to use it.");
            }
            // Audio is read one link offset behind the clock, so a packet
            // must be in by then. Senders that stamp audio with the time it
            // was captured (a sound card input) can be tens of
            // milliseconds behind.
            let needed = transit.map(|(_, high)| high + stream.frames_per_packet as i32);
            let transit = match transit {
                Some((low, high)) => format!(
                    "{:.2} to {:.2} ms",
                    frames_to_ms(low as f64),
                    frames_to_ms(high as f64)
                ),
                None => "n/a".to_string(),
            };
            let advise = offset_advice.second(
                packets_now,
                disturbances,
                !stream_timed || session.settled(),
                needed.is_some_and(|needed| needed > link_offset as i32) && player.is_none(),
            );
            let transit = match needed {
                Some(needed) if advise => format!(
                    "{transit} (audio arrives after it is read: raise --link-offset-ms to {:.0})",
                    (frames_to_ms(needed as f64) + 2.0).ceil()
                ),
                _ => transit,
            };
            let others = match stats.other_senders - last.other_senders {
                0 => String::new(),
                n => format!(" | {n} pkt/s ignored from another sender on this address"),
            };
            let level = if peak > 0.0 {
                format!("{:.1} dBFS", 20.0 * peak.log10())
            } else {
                "silent".to_string()
            };
            let recording = match (&mut card, &mut card_watch) {
                (Some(card), Some(watch)) => {
                    let graph = card.graph();
                    if graph != card_told {
                        if let Some(words) = graph.words(rate, cycle, card::Way::Record) {
                            lines.say(words);
                        }
                        card_told = graph;
                    }
                    let state = rate_match::tick(
                        watch,
                        now,
                        card.graph_rate(),
                        card.not_driving(),
                        graph.short(),
                        || card.remake_unforced(),
                        &mut |line| lines.say(line),
                    )?;
                    format!(
                        " | card: {} cycles with nothing new, {}{}{}",
                        card.empty(),
                        state,
                        tap_words(card.tap_counts()),
                        guard_note(card.guarded(), ", ")
                    )
                }
                _ => String::new(),
            };
            let card = match &player {
                Some(player) => {
                    let (ppm, error_ms, resyncs) = player.stats.read();
                    if resyncs > resyncs_said {
                        let detail = player.stats.last_resync_detail();
                        let words = detail.map(|d| d.to_string());
                        if let Some(line) = resync_line(
                            resyncs - resyncs_said,
                            detail.map(|d| (d.rule, d.error_ms)),
                            words.as_deref(),
                        ) {
                            lines.say(line);
                        }
                        resyncs_said = resyncs;
                    }
                    if let Some(ms) = player.stats.take_late_beyond_ms() {
                        if late_said.is_none_or(|at| now - at >= LATE_SAID_GAP_NS) {
                            late_said = Some(now);
                            lines.say(format!(
                                "warning: audio is arriving {ms:.0} ms late, beyond the {} ms \
                                 the delay can cover: it plays as silence (counted as packets \
                                 late).",
                                anyway_stream::playout::MAX_OFFSET_MS
                            ));
                        }
                    }
                    let margin = margin_text(player.stats.take_margin_ms(), packets_now);
                    let offset = match player.stats.offset() {
                        None => "offset learning the card".to_string(),
                        Some((ms, 0)) => format!("offset {ms:.1} ms"),
                        Some((ms, raised)) => format!("offset {ms:.1} ms (raised {raised}x)"),
                    };
                    format!(
                        " | card {ppm:+.1} ppm, off {error_ms:+.3} ms, resyncs {resyncs}, {offset}, margin {margin}{}",
                        guard_note(player.guarded(), ", ")
                    )
                }
                None => String::new(),
            };
            // A raised delay undoes any measurement made across it.
            if let Some((ms, raises)) = player.as_ref().and_then(|p| p.stats.offset()) {
                if raises > last_raises {
                    last_raises = raises;
                    lines.say(format!(
                        "Delay raised to {ms:.1} ms: packets were running late, \
                         or the sound card needed longer."
                    ));
                }
            }
            let faded = player.as_ref().map_or(0, |p| p.stats.gaps());
            let fades = match faded - last_faded {
                0 => String::new(),
                n => format!(" | {n} gaps faded"),
            };
            last_faded = faded;
            // What the sound card played as silence, when there is one;
            // otherwise what this loop read as silence.
            let gaps = match &player {
                Some(player) => player.stats.underrun_frames(),
                None => reader.underrun_frames(),
            };
            // Appended after everything the line always said.
            let now_totals = totals(&player);
            let delivered = delivery_report::interval_text(&last_totals, &now_totals, played_rate);
            let float = float_status(counts.non_finite, counts.subnormal);
            let aes3 = am824_status(counts.am824.as_ref());
            if let Some(display) = &mut am824 {
                for line in display.changes() {
                    lines.say(line);
                }
            }
            let leg_status = match session.leg_count() {
                0 | 1 => String::new(),
                count => redundant::status_text(
                    &(0..count)
                        .map(|leg| {
                            (
                                session.leg_counts(leg).unwrap_or_default(),
                                session.leg_state(leg),
                            )
                        })
                        .collect::<Vec<_>>(),
                    session.protected(),
                ),
            };
            let line = format!(
                "{timed} | {} pkt/s  lost {}  late {}  reordered {} | arrival jitter {:.3} ms  \
                 TS-DF {:.3} ms | transit {transit} | gaps {:.1} ms | peak {level}{card}{others}{fades}{recording}{float}{aes3}{leg_status}{delivered}",
                stats.packets - last.packets,
                stats.lost,
                stats.too_late,
                stats.reordered,
                stats.jitter_ns / 1e6,
                counts.ts_df_ns as f64 / 1e6,
                frames_to_ms((gaps - last_gaps) as f64),
            );
            lines.status(line, false);
            last_totals = now_totals;
            // The recording's lengths, so it reads whole up to here if
            // the program is killed.
            if let Some(file) = &mut wav {
                if let Err(error) = file.sync() {
                    let why = recording_failed(file.seconds(rate), &error);
                    lines.say(format!("receive: {why}. The stream is still received."));
                    (wav, unrecorded) = (None, Some(why));
                }
            }
            last_report_ns = now;
            // Every leg's interface, for a stream sent twice: one alone
            // gone leaves the stream playing from the other.
            let interface_away = interface_away
                || match &legs {
                    Some(legs) => legs
                        .iter()
                        .all(|leg| !anyway_stream::link::interface_present(leg.interface)),
                    None => !anyway_stream::link::interface_present(interface),
                };
            if let Some(line) = strangers.second(packets_now) {
                lines.say(line);
            }
            // Not "check the sender" as well, where another one was named.
            let line = quiet.second(packets_now, interface_away);
            if let Some(line) = line.filter(|_| !strangers.told()) {
                lines.say(line);
            }
            if let Some(ptp) = &ptp {
                if let Some(line) = jitter_hint.status(&ptp.status(), ptp.link()) {
                    lines.say(line);
                }
            }
            if let Some(line) = health_change(&mut health, session.health()) {
                lines.say(line);
            }
            if !told_realtime && session.realtime() == Some(false) {
                told_realtime = true;
                lines.say(
                    "Real-time scheduling was refused for the receive thread; on a busy \
                     machine packets will reach the player later.",
                );
            }
            last = stats;
            last_gaps = gaps;
            peak = 0.0;
        }
    }

    let nobody_reads = lines.closed();
    // Not printed here, at the end either: an output that is not read must
    // not keep the command from ending.
    lines.settle();
    let stats = session.stats();
    lines.say(done_text(
        &stats,
        stream.frames_per_packet as i64 * 1_000_000_000 / stream.sample_rate.max(1) as i64,
        frames_written,
        held_frames,
        rate,
        wav_path
            .as_ref()
            .filter(|_| unrecorded.is_none())
            .map(|(path, _)| path.as_path()),
    ));
    if last_faded > 0 {
        lines.say(format!(
            "{last_faded} gaps in the audio played were faded at their edges."
        ));
    }
    if session.leg_count() > 1 {
        let counts: Vec<_> = (0..session.leg_count())
            .map(|leg| session.leg_counts(leg).unwrap_or_default())
            .collect();
        for line in redundant::summary_lines(&counts) {
            lines.say(line);
        }
    }
    // The dropouts not yet said, the part of a second since the last
    // status line, then the totals.
    let final_totals = totals(&player);
    if let Some(watch) = &mut dropouts {
        watch.drain(|line| lines.say(line));
    }
    lines.settle();
    if !nobody_reads {
        lines.print(delivery_report::last_interval_text(
            &last_totals,
            &final_totals,
            played_rate,
            (local_now_ns() - last_report_ns) as f64 / 1e9,
        ));
    }
    lines.settle();
    lines.say(delivery_report::summary_text(&final_totals, played_rate));
    let counts = session.counts();
    let float = float_status(counts.non_finite, counts.subnormal);
    if !float.is_empty() {
        lines.say(format!("{}.", float.trim_start_matches(" | ")));
    }
    if let Some(watch) = &card_watch {
        for line in rate_match::closing(watch) {
            lines.say(line);
        }
    }
    if let Some(c) = &counts.am824 {
        lines.say(format!(
            "AES3: {} blocks, {} data frames, {} ST 337 bursts ({} unconfirmed matches), {} \
             fallbacks;{}.",
            c.blocks,
            c.data_frames,
            c.st337_bursts,
            c.st337_unconfirmed,
            c.fallbacks,
            am824_status(Some(c)).trim_start_matches(" | AES3:")
        ));
    }
    lines.finish();
    if let Some(wav) = wav {
        wav.finish()?;
    }
    match (ended, unrecorded) {
        (Some(reason), _) => Err(format!("stopped receiving: {reason}").into()),
        (None, Some(why)) => Err(why.into()),
        (None, None) if nobody_reads => Err(NOBODY_READS.into()),
        (None, None) => Ok(()),
    }
}

// -------------------------------------------------------------------- send

/// What a sent stream carries.
enum Source {
    Tone {
        frequency: f64,
        level_db: f64,
    },
    Input {
        device: Option<String>,
        delay_ms: f64,
    },
    /// What programs play to a card this sender clocks (see [`card`]).
    Card(CardAsk),
}

/// A PipeWire card asked for with `--card`, by `receive` or `send`.
struct CardAsk {
    name: String,
    /// The length of the card's cycle asked for, in ms: for `send`, a
    /// whole number of packets as near it as fits ([`card::cycle_for`]).
    cycle_ms: u32,
    /// `--rate-mismatch`, and `--force-shared-rate`.
    mismatch: RateMismatch,
    force_shared: bool,
}

impl CardAsk {
    /// The rate to force at `rate`, if any, and what to say first
    /// (resampler-design §5.2): the survey runs only under match.
    fn plan(&self, rate: u32) -> (Option<u32>, Vec<String>) {
        let judged =
            (self.mismatch == RateMismatch::Match).then(|| rate_match::judge(self.force_shared));
        rate_match::start_plan(self.mismatch, rate, judged)
    }
}

/// A sound card input, read at the network's rate.
struct InputSource {
    /// Captures while held.
    _input: audio::Input,
    source: CaptureSource,
}

/// An error the input device reported, as the command says it. It may be
/// told on the audio thread, which must not wait for a terminal: so by
/// `say!`.
fn input_error_line(error: &dyn std::fmt::Display) -> String {
    format!("audio device: {error}")
}

/// The device channels a stream of `channels` sends: in order, and the
/// first where the device has too few, so that a mono device feeds every
/// channel.
fn input_pick(channels: u16, device_channels: usize) -> Vec<u16> {
    (0..channels)
        .map(|channel| match (channel as usize) < device_channels {
            true => channel,
            false => 0,
        })
        .collect()
}

/// What `receive --card`'s status line adds of the stream's frames never
/// handed to PipeWire, those handed on as silence (both a whole block at a
/// time: a cycle the receiver was late for, or PipeWire's converter at
/// another rate), and those PipeWire asked for beyond its buffer
/// (`card::Source::tap_counts`): nothing while all are 0.
fn tap_words((dropped, padded, short): (u64, u64, u64)) -> String {
    let mut words = match (dropped, padded) {
        (0, 0) => String::new(),
        _ => format!(
            ", {dropped} frames dropped and {padded} silent (late cycles or rate conversion)"
        ),
    };
    if short > 0 {
        words.push_str(&format!(", {short} frames asked beyond the card's buffer"));
    }
    words
}

/// What `send --input` says of the rate it captures at, for a stream at
/// `stream_rate` from a device opened at `device_rate`. Only a device
/// known to be the card's own hardware (`hardware`; see
/// `audio::known_hardware`) is said to convert nothing at all: any other
/// may be a sound server's plug-in, converting from its own rate. `listed`
/// is false when the device would not say what rates it offers.
fn input_rate_line(device_rate: u32, stream_rate: u32, hardware: bool, listed: bool) -> String {
    let drift = "the card's clock is not the network's, so its drift is steered out (the \
                 samples are not the card's own, bit for bit)";
    if device_rate == stream_rate && hardware {
        format!(
            "The input, a hardware device, runs at the stream's {stream_rate} Hz: nothing is \
             converted, but {drift}."
        )
    } else if device_rate == stream_rate {
        // Linux's sound servers are named; elsewhere the system's own.
        let server = if cfg!(target_os = "linux") {
            "a sound server (PipeWire, PulseAudio)"
        } else {
            "the system's audio service"
        };
        format!(
            "The input is opened at the stream's {stream_rate} Hz: Anyway Stream converts no rate, \
             but the device is not known to be hardware, and {server} behind it may convert \
             from its own rate. Also, {drift}."
        )
    } else if !listed {
        format!(
            "The input would not list the rates it offers: it is captured at its own \
             {device_rate} Hz and resampled to the stream's {stream_rate} Hz."
        )
    } else {
        format!(
            "The input does not offer {stream_rate} Hz: it is captured at {device_rate} Hz and \
             resampled to the stream's {stream_rate} Hz."
        )
    }
}

/// A card in the sound server that runs when the sender says so: one
/// cycle, and so a few packets of audio, every few packets.
struct CardSource {
    card: card::Card,
    /// The card's rate and cycle, in frames, and how it meets PipeWire's
    /// graph as last told.
    rate: u32,
    cycle: u32,
    told: card::GraphRate,
    /// The match's probe, under --rate-mismatch match.
    watch: rate_match::Watch,
    /// The length of a cycle, in packets.
    cycle_packets: u32,
    /// Packets still to go before the next cycle starts.
    cycle_due: u32,
    peak: f32,
}

impl PacketSource for CardSource {
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        // A packet of what an earlier cycle produced was played "now" by
        // the network's clock; and every few packets the next cycle starts.
        self.card.feed.take(samples);
        if self.cycle_due == 0 && self.card.start_cycle() {
            self.cycle_due = self.cycle_packets;
        }
        self.cycle_due = self.cycle_due.saturating_sub(1);
        self.peak = samples.iter().fold(self.peak, |p, s| p.max(s.abs()));
        frame
    }
}

enum Feeding {
    Tone(Tone),
    Input(Box<InputSource>),
    Card(Box<CardSource>),
}

/// What `send` sends: rate, encoding, and frames in a packet.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SendFormat {
    rate: u32,
    encoding: Encoding,
    frames: u32,
}

/// The format `--rate`, `--encoding` and `--packet-time` ask for, checked
/// as the session will check it, or why it is refused: the same for a
/// tone, a sound card input and `--card`, each of which runs at the rate
/// and packet asked.
fn send_format(
    rate: u32,
    encoding: &str,
    packet_time_us: u32,
    channels: u16,
) -> std::result::Result<SendFormat, String> {
    let encoding =
        cli_encoding(encoding).ok_or(format!("{encoding:?} is not L16, L24, L20, AM824 or F32"))?;
    if !send_session::SEND_RATES.contains(&rate) {
        return Err(format!(
            "--rate {rate}: the rates sent are 44100, 48000, 88200, 96000, 176400 and 192000"
        ));
    }
    let frames = send_session::frames_for_packet_time(rate, packet_time_us).ok_or(format!(
        "--packet-time {packet_time_us}: the packet times sent are 125, 250, 333, 1000 and 4000 µs"
    ))?;
    send_session::check_format(rate, encoding, channels, frames).map_err(|e| e.to_string())?;
    Ok(SendFormat {
        rate,
        encoding,
        frames,
    })
}

/// What `receive --wav` records: as `--record-format` says, or by default
/// float for a float stream and 24-bit PCM for the rest.
fn record_format(asked: Option<&str>, encoding: Encoding) -> wav::WavFormat {
    match asked {
        Some("f32") => wav::WavFormat::F32,
        Some(_) => wav::WavFormat::Pcm24,
        None if encoding == Encoding::F32 => wav::WavFormat::F32,
        None => wav::WavFormat::Pcm24,
    }
}

/// The encoding `--encoding` names: L16, L24, L20, AM824 or F32
/// (Anyway Stream's `x.anyway-F32`, which is also taken by that name), in
/// either case.
fn cli_encoding(name: &str) -> Option<Encoding> {
    if name.eq_ignore_ascii_case("F32") {
        return Some(Encoding::F32);
    }
    Encoding::from_name(name)
}

/// What to say once of an encoding that is not one of AES67's: who can
/// receive it. `None` for L16 and L24.
fn encoding_note(encoding: Encoding) -> Option<&'static str> {
    match encoding {
        Encoding::F32 => Some(
            "F32 (x.anyway-F32) is Anyway Stream's own 32-bit float, Anyway Stream to Anyway Stream only: \
             it is not AES67, and other makers' gear will refuse it. Send L24 (the default) \
             for them",
        ),
        Encoding::L20 => {
            Some("L20 is RFC 3190, not AES67: AES67 and ST 2110-30 receivers may refuse it")
        }
        Encoding::Am824 => Some(
            "AM824 is SMPTE ST 2110-31 (AES3), not AES67: ST 2110-31 receivers take it, \
             AES67 and ST 2110-30 ones may refuse it. Each AES3 signal plays only while its \
             channel status says linear PCM",
        ),
        _ => None,
    }
}

/// The label `discover` puts after a stream of an encoding that is not one
/// of AES67's: for AM824, how many AES3 signals it carries.
fn encoding_label(stream: &StreamInfo) -> String {
    match stream.encoding {
        Encoding::F32 => "  [F32 (Anyway Stream only)]".to_string(),
        Encoding::L20 => "  [L20 (not AES67)]".to_string(),
        Encoding::Am824 => match stream.channels {
            n if n % 2 == 1 => format!("  [AM824 {}×AES3 + 1 unpaired subframe]", n / 2),
            n => format!("  [AM824 {}×AES3]", n / 2),
        },
        _ => String::new(),
    }
}

/// What a status line adds for an AM824 stream: how many AES3 signals are
/// muted, and the validity (V), parity (P), misalignment and CRCC counts.
/// Nothing for another encoding.
fn am824_status(am824: Option<&Am824Counts>) -> String {
    match am824 {
        None => String::new(),
        Some(c) => format!(
            " | AES3: {} muted, V {}, P {}, misaligned {} blocks {} packets, CRC errors {}",
            c.muted_pairs,
            c.invalid_samples,
            c.parity_errors,
            c.block_misaligned,
            c.frame_misaligned,
            c.crc_errors
        ),
    }
}

/// Why an AES3 signal plays or not, in words.
fn pair_reason_words(state: &PairState) -> String {
    let words = match state.reason {
        PairReason::Audio => "playing".to_string(),
        PairReason::Waiting => "muted: waiting for channel status".to_string(),
        PairReason::NonAudio => "muted: data (non-audio)".to_string(),
        PairReason::NonAudioUnverified => {
            "muted: data (non-audio, in a block not yet verified)".to_string()
        }
        PairReason::NonAudioValidity => "muted: data (validity bits)".to_string(),
        PairReason::St337 => "muted: ST 337 data".to_string(),
        PairReason::PartnerCarriesData => format!(
            "muted: data in subframe {}{}",
            state.data_sequence.map_or(1, |s| s + 1),
            if state.subframe_mode {
                " (subframe mode)"
            } else {
                ""
            }
        ),
        PairReason::Fallback(reason) => format!(
            "playing without channel status: {}",
            match reason {
                FallbackReason::NoBlockStart => "no block start seen",
                FallbackReason::BlocksMisaligned => "every block misaligned",
                FallbackReason::BlocksIncomplete => "every block cut by lost packets",
                FallbackReason::CrcFailing => "blocks' CRCC failing",
                FallbackReason::BlocksUnusable => "no block could be trusted",
                _ => "no usable block",
            }
        ),
        _ => "muted".to_string(),
    };
    if state.unconfirmed_st337 {
        format!("{words} (an unconfirmed ST 337 match)")
    } else {
        words
    }
}

/// A subframe sequence's last channel-status block, in words: the
/// professional meanings (AES3-2 5.5.0, 5.5.4, 5.5.11); a consumer block
/// (IEC 60958-3) is not interpreted past its audio bit.
fn block_words(block: Option<&SequenceStatus>) -> String {
    let Some(block) = block else {
        return "no block yet".to_string();
    };
    let status = &block.status;
    let kind = if status.non_audio() {
        "non-audio"
    } else {
        "audio"
    };
    if !status.professional() {
        return format!("consumer, {kind}");
    }
    let rate = match status.sample_rate() {
        Some(rate) => format!("{} kHz", rate as f64 / 1000.0),
        None => "rate not stated".to_string(),
    };
    let crc = match block.crc_ok {
        Some(false) => "CRC failed",
        _ => "CRC ok",
    };
    format!("professional, {kind}, {rate}, {crc}")
}

/// The line `receive` prints for AES3 signal `pair` (from 0) of an AM824
/// stream of `channels` subframes when its state or channel status
/// changes; a fallback is a warning.
fn pair_line(
    pair: usize,
    channels: usize,
    state: &PairState,
    first: Option<&SequenceStatus>,
    second: Option<&SequenceStatus>,
) -> String {
    let warning = if matches!(state.reason, PairReason::Fallback(_)) {
        "warning: "
    } else {
        ""
    };
    let (a, b) = (2 * pair + 1, 2 * pair + 2);
    if b > channels {
        return format!(
            "{warning}AES3 {} (channel {a}, unpaired): {} | {}",
            pair + 1,
            pair_reason_words(state),
            block_words(first)
        );
    }
    format!(
        "{warning}AES3 {} (channels {a}-{b}): {} | subframe 1: {}; subframe 2: {}",
        pair + 1,
        pair_reason_words(state),
        block_words(first),
        block_words(second)
    )
}

/// What was said of an AES3 signal: its state, and each subframe's last
/// block and CRCC result.
type Shown = (
    PairState,
    [Option<(anyway_stream::am824::ChannelStatus, Option<bool>)>; 2],
);

/// What `receive` last said of each AES3 signal of an AM824 stream, to
/// say it again only when it changes.
struct Am824Display {
    reader: anyway_stream::am824::StatusReader,
    shown: Vec<Option<Shown>>,
}

impl Am824Display {
    fn new(reader: anyway_stream::am824::StatusReader) -> Self {
        let pairs = reader.pairs();
        Am824Display {
            reader,
            shown: vec![None; pairs],
        }
    }

    /// The lines for the signals whose state or channel status changed
    /// since last asked. A retired reader (the session ended) says
    /// nothing more.
    fn changes(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.reader.is_retired() {
            return lines;
        }
        let channels = self.reader.sequences();
        for pair in 0..self.reader.pairs() {
            let mut state = self.reader.pair(pair);
            let blocks = [2 * pair, 2 * pair + 1]
                .map(|k| (k < channels).then(|| self.reader.read(k)).flatten());
            let key = blocks.map(|b| b.map(|b| (b.status, b.crc_ok)));
            // The frame it changed at is not shown, so not compared.
            state.changed_at = 0;
            if self.shown[pair] == Some((state, key)) {
                continue;
            }
            self.shown[pair] = Some((state, key));
            lines.push(pair_line(
                pair,
                channels,
                &state,
                blocks[0].as_ref(),
                blocks[1].as_ref(),
            ));
        }
        lines
    }
}

/// What a status line adds for a float stream's samples that came, or
/// were given, as NaN or ±infinity, or subnormal: each written as zero.
/// Nothing while there are none.
fn float_status(non_finite: u64, subnormal: u64) -> String {
    match (non_finite, subnormal) {
        (0, 0) => String::new(),
        (n, s) => format!(
            " | float: {n} NaN or infinite samples made +0.0, {s} subnormal made 0.0 of their sign"
        ),
    }
}

/// Writes a sent stream's description to `path`, whole, replacing what was
/// there; `-` is standard output.
///
/// A file is replaced atomically: the text is written to a temporary file
/// in the same directory (`.NAME.RANDOM.tmp`, made new, never through a
/// link: see `write_description_file`), made readable by all and
/// writable by its owner (0644 on Unix, whatever the umask), flushed to
/// disk, and renamed over `path`, so that a reader sees the old
/// description or the new one, never part of one.
fn write_description(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if path == std::path::Path::new("-") {
        let mut out = std::io::stdout().lock();
        out.write_all(text.as_bytes())?;
        return out.flush();
    }
    write_description_file(path, text, random_suffix)
}

/// A suffix for a temporary file's name that another user cannot guess:
/// the standard library's per-process random hash keys, over the time and
/// a count.
fn random_suffix() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(COUNT.fetch_add(1, Ordering::Relaxed));
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos()),
    );
    hasher.finish()
}

/// How many temporary names are tried before giving up when each is
/// already taken.
const TEMP_TRIES: u32 = 16;

/// [`write_description`] to a file: the temporary file is
/// `.NAME.SUFFIX.tmp` beside `path`, `suffix` giving each try's. It is
/// made new (`create_new`: an existing file or symbolic link at that name
/// is never opened or followed, and another name is tried, at most
/// [`TEMP_TRIES`]), created 0644 on Unix (no less strict at any moment;
/// set to exactly 0644 once written, whatever the umask), and removed on
/// any failure after it was made.
fn write_description_file(
    path: &std::path::Path,
    text: &str,
    mut suffix: impl FnMut() -> u64,
) -> std::io::Result<()> {
    use std::io::Write;
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} names no file", path.display()),
        )
    })?;
    let mut tries = 0;
    let (temp, mut file) = loop {
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(name);
        temp_name.push(format!(".{:016x}.tmp", suffix()));
        let temp = path.with_file_name(temp_name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o644);
        }
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                tries += 1;
                if tries >= TEMP_TRIES {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    };
    let written = (|| {
        file.write_all(text.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        }
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    drop(file);
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// The most a description handed to [`DescriptionWriter`] may hold: a
/// SAP packet's, which holds the description, is never more.
const DESCRIPTION_ROOM: usize = 65_536;

/// What the sending thread and the description's writer share: the newest
/// text not yet written, if any (a channel of one, the newest winning),
/// and whether to stop.
struct DescriptionSlot {
    text: Vec<u8>,
    fresh: bool,
    stop: bool,
}

/// Writes the stream's description (with [`write_description`]) on a
/// thread of its own, so that the sending thread neither blocks nor
/// allocates for it: [`DescriptionWriter::offer`] copies the text into
/// room made when the writer was made, under a lock it only tries for
/// (the writer holds it just to swap buffers), and wakes the writer. A
/// text offered before the last was written replaces it.
struct DescriptionWriter {
    shared: Arc<(std::sync::Mutex<DescriptionSlot>, std::sync::Condvar)>,
    /// A text the lock was not had for: offered again by
    /// [`DescriptionWriter::owed`].
    owed: bool,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DescriptionWriter {
    fn start(path: std::path::PathBuf) -> std::io::Result<DescriptionWriter> {
        let shared = Arc::new((
            std::sync::Mutex::new(DescriptionSlot {
                text: Vec::with_capacity(DESCRIPTION_ROOM),
                fresh: false,
                stop: false,
            }),
            std::sync::Condvar::new(),
        ));
        let theirs = shared.clone();
        let thread = std::thread::Builder::new()
            .name("sdp-out".to_string())
            .spawn(move || {
                let (slot, wake) = &*theirs;
                let mut spare = Vec::with_capacity(DESCRIPTION_ROOM);
                loop {
                    let mut taken = slot.lock().unwrap_or_else(|e| e.into_inner());
                    while !taken.fresh && !taken.stop {
                        taken = wake.wait(taken).unwrap_or_else(|e| e.into_inner());
                    }
                    if !taken.fresh {
                        return;
                    }
                    std::mem::swap(&mut taken.text, &mut spare);
                    taken.fresh = false;
                    drop(taken);
                    let text = String::from_utf8_lossy(&spare);
                    if let Err(error) = write_description(&path, &text) {
                        say!("The new description could not be written: {error}");
                    }
                }
            })?;
        Ok(DescriptionWriter {
            shared,
            owed: false,
            thread: Some(thread),
        })
    }

    /// Hands `text` to the writer, for the sending thread: no allocation
    /// and no wait. If the writer holds the lock this moment, the text is
    /// owed (see [`DescriptionWriter::owed`]). One longer than
    /// [`DESCRIPTION_ROOM`] (never the case) is not written.
    fn offer(&mut self, text: &str) {
        let (slot, wake) = &*self.shared;
        let mut slot = match slot.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                self.owed = true;
                return;
            }
        };
        self.owed = false;
        if text.len() > slot.text.capacity() {
            return;
        }
        slot.text.clear();
        slot.text.extend_from_slice(text.as_bytes());
        slot.fresh = true;
        drop(slot);
        wake.notify_one();
    }

    /// Whether a text offered could not be handed over yet: offer the
    /// newest again.
    fn owed(&self) -> bool {
        self.owed
    }

    /// Writes what is still to be written, and ends the thread.
    fn finish(&mut self) {
        let (slot, wake) = &*self.shared;
        slot.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        wake.notify_one();
        if let Some(thread) = self.thread.take() {
            // Standard output (`--sdp-out -`) may not be read.
            lines::let_finish(thread);
        }
    }
}

impl Drop for DescriptionWriter {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Whether `send`'s status lines go to standard error: when standard
/// output carries the description (`--sdp-out -`) and nothing else.
fn status_to_stderr(sdp_out: Option<&std::path::Path>) -> bool {
    sdp_out == Some(std::path::Path::new("-"))
}

/// The second leg `send` is asked for, if any: one of the three flags
/// given makes one, from `--secondary-interface` or else `--interface`.
fn secondary_leg(
    interface: Ipv4Addr,
    secondary_interface: Option<Ipv4Addr>,
    destination: Option<Ipv4Addr>,
    port: Option<u16>,
) -> Option<SecondaryLeg> {
    if secondary_interface.is_none() && destination.is_none() && port.is_none() {
        return None;
    }
    let mut leg = SecondaryLeg::new(secondary_interface.unwrap_or(interface));
    leg.destination = destination;
    leg.port = port;
    Some(leg)
}

/// What a two-leg send says when it starts: each leg's group, port and
/// address, and where PTP runs.
fn legs_line(session: &SendSession, ptp: bool) -> Option<String> {
    let legs = session.duplicates()?;
    let mut line = "Sending on two legs (SMPTE ST 2022-7):".to_string();
    for (mid, stream) in legs.mids().iter().zip(legs.streams()) {
        line.push_str(&format!(
            " {mid} to {}:{} from {};",
            stream.destination,
            stream.port,
            stream.source.unwrap_or(stream.origin)
        ));
    }
    line.push_str(if ptp {
        " PTP on the first leg's interface only."
    } else {
        " free-running."
    });
    Some(line)
}

/// What the status line adds for a stream sent on two legs: each leg's
/// packets sent and failed, and whether it is away; nothing for one leg.
/// Each leg is (sent, failed, away).
fn legs_status(legs: &[(u64, u64, bool)]) -> String {
    if legs.len() < 2 {
        return String::new();
    }
    let names = ["primary", "secondary"];
    let each: Vec<String> = legs
        .iter()
        .zip(names)
        .map(|((sent, failed, away), name)| {
            format!(
                "{name} {sent} sent, {failed} failed{}",
                if *away { " (away)" } else { "" }
            )
        })
        .collect();
    format!(" | legs: {}", each.join(" / "))
}

/// The legs of `session`, as [`legs_status`] takes them.
fn legs_of(session: &SendSession) -> Vec<(u64, u64, bool)> {
    (0..session.leg_count())
        .map(|leg| {
            (
                session.leg_sent(leg),
                session.leg_failed(leg),
                session.leg_away(leg),
            )
        })
        .collect()
}

/// What `send` says of its stream beyond the format: the `a=fmtp`
/// parameters asked for, and whether the grandmaster is always named.
#[derive(Debug, Clone, Default)]
struct Describing {
    /// `--keep-alive`: what is done when a unicast receiver is gone.
    keep_alive: receiver_watch::KeepAliveArg,
    channel_order: Option<ChannelOrder>,
    timestamp_mode: bool,
    name_grandmaster: bool,
    /// `--serve-sdp`.
    serving: Option<ServeSdp>,
}

/// `--serve-sdp`, its port and the prefixes let in.
#[derive(Debug, Clone)]
struct ServeSdp {
    port: u16,
    allow: Vec<Prefix>,
}

/// The stream's description served over HTTP and RTSP and listed the
/// RAVENNA way (`--serve-sdp`). The sending thread only offers new
/// versions; a thread of its own runs the listing and says what the server
/// refused, once a second.
struct ServingSdp {
    described: Described,
    /// Dropped to stop the reporter, which owns the server and the listing.
    stop: Option<std::sync::mpsc::Sender<()>>,
    reporter: Option<std::thread::JoinHandle<()>>,
}

/// What the reporter thread watches.
struct SdpReporter {
    server: DescribeServer,
    catalogue: Catalogue,
    /// `None` if multicast DNS could not be started: served all the same.
    listing: Option<(Mdns, Advertised)>,
    told: ServerStats,
    told_overflows: u64,
}

impl ServingSdp {
    fn start(interface: Ipv4Addr, ask: &ServeSdp, session: &SendSession) -> Result<ServingSdp> {
        let catalogue = Catalogue::new(1);
        let stream = session.stream();
        let described = catalogue.add(stream.session_id, &stream.name, session.description())?;
        let mut config = ServerConfig::new(SocketAddrV4::new(interface, ask.port));
        config.allow = ask.allow.clone();
        // Names in .local: this machine's over multicast DNS, which a host
        // on this link only can claim (RFC 6762).
        config.host_names = vec!["*.local".to_string()];
        let server = DescribeServer::start(catalogue.clone(), config).map_err(|error| {
            format!(
                "--serve-sdp could not listen on {interface}:{}: {error}",
                ask.port
            )
        })?;
        let address = server.local_addr();
        say!(
            "Serving the description at http://{address}{} and rtsp://{address}{} (from \
             loopback, this interface's subnet{})",
            described.id_path(),
            described.name_path(),
            if ask.allow.is_empty() {
                String::new()
            } else {
                let allowed: Vec<String> = ask.allow.iter().map(Prefix::to_string).collect();
                format!(" and {}", allowed.join(", "))
            }
        );
        let mut mdns_config = MdnsConfig::default();
        mdns_config.interfaces = InterfaceChoice::Addresses(vec![interface]);
        mdns_config.include_loopback = interface.is_loopback();
        let listing = match Mdns::start(mdns_config) {
            Ok(mdns) => match describe_server::advertise(&mdns, &described, address.port()) {
                Ok(advertised) => Some((mdns, advertised)),
                Err(error) => {
                    say!("The stream is not listed the RAVENNA way: {error}.");
                    None
                }
            },
            Err(error) => {
                say!(
                    "The stream is not listed the RAVENNA way: multicast DNS could not start \
                     ({error})."
                );
                None
            }
        };
        let mut reporter = SdpReporter {
            server,
            catalogue,
            listing,
            told: ServerStats::default(),
            told_overflows: 0,
        };
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let reporter = std::thread::Builder::new()
            .name("serve-sdp".to_string())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(Duration::from_secs(1))
                {
                    for line in reporter.report() {
                        say!("{line}");
                    }
                }
                // The listing's goodbye goes, and the server stops, here.
            })?;
        Ok(ServingSdp {
            described,
            stop: Some(stop),
            reporter: Some(reporter),
        })
    }

    /// Hands a new version to the server, from the sending thread (no
    /// wait, no allocation).
    fn offer(&mut self, text: &str) {
        self.described.offer(text);
    }

    fn owed(&self) -> bool {
        self.described.owed()
    }
}

impl Drop for ServingSdp {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(reporter) = self.reporter.take() {
            let _ = reporter.join();
        }
    }
}

impl SdpReporter {
    /// What changed to say: a rename of the listing, what was refused,
    /// cut off or could not be served.
    fn report(&mut self) -> Vec<String> {
        let renamed = self
            .listing
            .as_ref()
            .and_then(|(_, advertised)| advertised.poll());
        let now = self.server.stats();
        let overflows = self.catalogue.overflows();
        let said = sdp_report(&self.told, &now, overflows - self.told_overflows, renamed);
        self.told = now;
        self.told_overflows = overflows;
        said
    }
}

/// The lines `--serve-sdp` says from `told` to `now`.
fn sdp_report(
    told: &ServerStats,
    now: &ServerStats,
    new_overflows: u64,
    renamed: Option<(String, String)>,
) -> Vec<String> {
    let mut said = Vec::new();
    if let Some((from, to)) = renamed {
        said.push(format!(
            "Another device lists the name \"{}\" over multicast DNS: this stream is listed as \
             \"{}\" instead (and served under both names).",
            shown(&from),
            shown(&to)
        ));
    }
    let more = |now: u64, then: u64| now.saturating_sub(then);
    let n = more(now.refused_peers, told.refused_peers);
    if n > 0 {
        said.push(format!(
            "--serve-sdp refused {n} connection(s) from outside the allowed addresses (the last \
             from {}); --sdp-allow lets one in.",
            now.last_refused_peer
                .map_or_else(|| "?".to_string(), |peer| peer.to_string())
        ));
    }
    let n = more(now.refused_hosts, told.refused_hosts);
    if n > 0 {
        said.push(format!(
            "--serve-sdp refused {n} HTTP request(s) naming a host other than an IP address, \
             localhost or a .local name (a DNS rebinding attempt, or a name it does not know)."
        ));
    }
    let n = more(now.bad_requests, told.bad_requests);
    if n > 0 {
        said.push(format!(
            "--serve-sdp refused {n} request(s) it could not read."
        ));
    }
    let n = more(now.refused_busy, told.refused_busy);
    if n > 0 {
        said.push(format!(
            "--serve-sdp dropped {n} connection(s): too many open at once, or from one address."
        ));
    }
    let n = more(now.timed_out, told.timed_out);
    if n > 0 {
        said.push(format!(
            "--serve-sdp cut off {n} connection(s) at its time limit (5 s)."
        ));
    }
    if new_overflows > 0 {
        said.push(
            "--serve-sdp: a new version of the description was too long to serve; the one \
             before is served still."
                .to_string(),
        );
    }
    said
}

impl Describing {
    /// The `a=fmtp` parameters: the channel order given; with
    /// `--timestamp-mode`, TSMODE=NEW and TSDELAY in whole µs, rounded up:
    /// the time from a packet's timestamp to its send (ST 2110-10 clause
    /// 7.8). A packet leaves when its last frame is due, so for a tone that
    /// is one packet time; a captured packet's timestamp is its capture
    /// instant, and it is sent the capture delay later, so with `--input`
    /// that delay is added ([`capture::delay_frames`]). The lateness of the
    /// send itself, tens of µs, is not counted. With `--card` the time
    /// from a program's playing to the send is not known here, and
    /// `--timestamp-mode` is refused.
    fn parameters(
        &self,
        format: SendFormat,
        source: &Source,
    ) -> std::result::Result<FormatParameters, &'static str> {
        let mut parameters = FormatParameters::default();
        parameters.channel_order = self.channel_order.clone();
        if self.timestamp_mode {
            let held = match source {
                Source::Tone { .. } => 0,
                Source::Input { delay_ms, .. } => {
                    capture::delay_frames(*delay_ms, format.rate).max(0) as u64
                }
                Source::Card(_) => {
                    return Err(
                        "--timestamp-mode cannot be used with --card: the delay from a \
                         program's playing to the send (TSDELAY) is not known",
                    )
                }
            };
            parameters.timestamp_mode = Some(TimestampMode::New);
            let frames = u64::from(format.frames) + held;
            let us = (frames * 1_000_000).div_ceil(u64::from(format.rate));
            parameters.timestamp_delay_us = Some(u32::try_from(us).unwrap_or(u32::MAX));
        }
        Ok(parameters)
    }
}

/// `--channel-order`: [`ChannelOrder::parse`].
fn parse_channel_order(text: &str) -> std::result::Result<ChannelOrder, String> {
    ChannelOrder::parse(text).map_err(|error| error.to_string())
}

#[allow(clippy::too_many_arguments)]
fn send(
    interface: Ipv4Addr,
    options: PtpOptions,
    name: String,
    dest: Option<Ipv4Addr>,
    port: u16,
    ttl: Option<u8>,
    channels: u16,
    format: SendFormat,
    payload_type: Option<u8>,
    source: Source,
    free_run: bool,
    seconds: Option<u64>,
    secondary: Option<SecondaryLeg>,
    sdp_out: Option<std::path::PathBuf>,
    describing: Describing,
) -> Result<()> {
    send_session::check_format(format.rate, format.encoding, channels, format.frames)?;
    // Refused before waiting for a lock, as the session would refuse them.
    let format_parameters = describing.parameters(format, &source)?;
    if let Some(order) = &describing.channel_order {
        if order.channels() != u32::from(channels) {
            Err(send_session::SendError::ChannelOrder {
                declared: order.channels(),
                channels,
            })?;
        }
    }

    // The clock the stream is timed by.
    let ptp = if free_run {
        None
    } else {
        Some(Arc::new(start_ptp(interface, options)?))
    };
    // `anyway ptp status` shows it: a thread of its own, not this one.
    let _reporter = ptp
        .as_ref()
        .map(|ptp| ptp_status::Reporter::start("send", Purpose::Audio, ptp));
    let model = match &ptp {
        Some(ptp) => wait_for_lock(ptp, 15).ok_or(
            "no PTP leader on this network; AES67 receivers need one. \
             Add --grandmaster to serve the clock from this machine (on a \
             wired link), or \
             --free-run to send without one",
        )?,
        None => ClockModel::fixed(local_now_ns(), net::system_tai_ns()),
    };
    let mut config = SendConfig::new(name, channels);
    config.destination = dest;
    config.port = port;
    config.ttl = ttl;
    config.domain = options.domain;
    config.sample_rate = format.rate;
    config.encoding = format.encoding;
    config.frames_per_packet = format.frames;
    config.secondary = secondary;
    config.payload_type = payload_type;
    config.format_parameters = format_parameters;
    config.name_grandmaster = describing.name_grandmaster;
    config.late_burst = late_burst();
    config.fragments = fragments();
    config.keep_alive = receiver_watch::policy(describing.keep_alive);
    config.reports = RTCP.load(Ordering::Relaxed);
    config.multicast_reports = RTCP_MULTICAST.load(Ordering::Relaxed);
    let packet_ns = i64::from(format.frames) * 1_000_000_000 / i64::from(format.rate);
    let mut session = SendSession::open(interface, config, ptp.clone(), model)?;
    if let Some(warning) = session.dscp_warning() {
        say!("send: {warning}");
    }
    say!("Sending {}", session.stream());
    if let Some(note) = encoding_note(format.encoding) {
        say!("send: {note}.");
    }
    if let Some(line) = legs_line(&session, ptp.is_some()) {
        say!("{line}");
    }
    for warning in session.warnings() {
        say!("send: {warning}");
    }
    // The first description is written here, an error stopping the send;
    // new versions by the writer's thread, off the sending thread.
    let status_to_stderr = status_to_stderr(sdp_out.as_deref());
    let mut description_writer = match sdp_out {
        Some(path) => {
            write_description(&path, session.description())?;
            Some(DescriptionWriter::start(path)?)
        }
        None => None,
    };
    let mut serving = match &describing.serving {
        Some(ask) => Some(ServingSdp::start(interface, ask, &session)?),
        None => None,
    };
    let two_legs = session.leg_count() > 1;
    let mut receivers = receiver_watch::Receivers::of(&session);

    let mut feeding = match source {
        Source::Tone {
            frequency,
            level_db,
        } => Feeding::Tone(Tone::new(
            frequency,
            level_db,
            format.rate,
            channels as usize,
        )),
        Source::Input { device, delay_ms } => {
            // Printed as the device reports them, fatal or passing.
            let input = audio::Input::open_at_rate_within(
                device.as_deref(),
                format.rate,
                delay_ms,
                "--capture-delay-ms",
                |error| say!("{}", input_error_line(error)),
            )?;
            say!("Capturing from {}", input.description);
            say!(
                "{}",
                input_rate_line(
                    input.rate(),
                    format.rate,
                    input.is_hardware(),
                    input.listed_its_rates()
                )
            );
            let source = CaptureSource::for_stream(
                input.reader(),
                input.channels(),
                input.rate(),
                &input_pick(channels, input.channels()),
                delay_ms,
                format.rate,
                format.frames,
            )?;
            Feeding::Input(Box::new(InputSource {
                _input: input,
                source,
            }))
        }
        Source::Card(ask) => {
            let (cycle_packets, cycle) = card::cycle_for(format.rate, format.frames, ask.cycle_ms);
            let (force, said) = ask.plan(format.rate);
            for line in said {
                say!("{line}");
            }
            let card = card::start(
                &ask.name,
                channels as usize,
                format.rate,
                format.frames,
                cycle,
                force,
            )?;
            say!("Programs can play to {}", card.description);
            Feeding::Card(Box::new(CardSource {
                card,
                watch: rate_match::Watch::new(format.rate, force.is_some(), local_now_ns()),
                rate: format.rate,
                cycle,
                told: card::GraphRate::Unknown,
                cycle_packets,
                cycle_due: 0,
                peak: 0.0,
            }))
        }
    };

    let until = until(seconds);
    // Not printed by this thread, which sends (see `lines`).
    let mut lines = lines::Lines::start()?;
    if !anyway_stream::realtime::promote_current_thread(1_000_000, 100_000) {
        lines.say("Real-time scheduling was refused; packet timing will be looser.");
    }
    let mut next_report = local_now_ns() + 1_000_000_000;
    let (mut resyncs, mut worst_late) = (0u64, 0i64);
    let (mut late_sum, mut late_count, mut over_quarter) = (0i64, 0u32, 0u32);
    let mut failed = 0u64;
    let mut holds = Holds::default();
    let mut jitter_hint = JitterHint::default();

    while running(until) && !lines.closed() {
        let source: &mut dyn PacketSource = match &mut feeding {
            Feeding::Tone(tone) => tone,
            Feeding::Input(input) => &mut input.source,
            Feeding::Card(card) => &mut **card,
        };
        let held_before = session.held();
        let away_before = session.interface_away();
        let legs_away_before = [session.leg_away(0), session.leg_away(1)];
        let sent = session.send_next(source);
        // Before anything that may `continue`: a new version is never
        // left unserved.
        if let Some(serving) = &mut serving {
            if sent.grandmaster_changed || serving.owed() {
                serving.offer(session.description());
            }
        }
        if two_legs {
            for (leg, (was, name)) in legs_away_before
                .into_iter()
                .zip(["primary", "secondary"])
                .enumerate()
            {
                match (was, session.leg_away(leg)) {
                    (false, true) => lines.say(format!(
                        "The {name} leg's network interface went away: that leg is held; the \
                         other sends on."
                    )),
                    (true, false) => lines.say(format!(
                        "The {name} leg's network interface is back: sending on it again \
                         ({} packets held on it), and announcing the stream again.",
                        session.leg_away_packets(leg)
                    )),
                    _ => {}
                }
            }
        }
        match (away_before, session.interface_away()) {
            (false, true) if two_legs => lines.say(
                "Both legs' network interfaces are away: sending held (the stream keeps its \
                 time) until one is back.",
            ),
            (false, true) => lines.say(
                "The network interface went away: sending held (the stream keeps its time) \
                 until it is back.",
            ),
            (true, false) if two_legs => {}
            (true, false) => lines.say(format!(
                "The network interface is back: sending again, and announcing the stream \
                 again ({} packets held).",
                session.away_packets()
            )),
            _ => {}
        }
        // A call that held after a sleep is not a resync: counted apart.
        let holding = session.held() > held_before;
        let why_waiting = || ptp.as_ref().and_then(|ptp| still_waiting_why(ptp));
        if let Some(line) = holds.after(holding, session.held(), local_now_ns(), why_waiting) {
            lines.say(line);
        }
        if sent.resynced {
            resyncs += !holding as u64;
            continue;
        }
        failed += sent.failed as u64;
        worst_late = worst_late.max(sent.late_ns);
        late_sum += sent.late_ns;
        late_count += 1;
        over_quarter += (sent.late_ns > packet_ns / 4) as u32;
        if let Some(writer) = &mut description_writer {
            if sent.grandmaster_changed || writer.owed() {
                writer.offer(session.description());
            }
        }
        if sent.grandmaster_changed {
            lines.say(format!(
                "The grandmaster changed. Now sending {}",
                session.stream()
            ));
        }

        let now = local_now_ns();
        if now >= next_report {
            next_report = lines::next_due(next_report, now);
            receivers.changes(|line| lines.say(line));
            if let Some(ptp) = &ptp {
                if let Some(line) = jitter_hint.status(&ptp.status(), ptp.link()) {
                    lines.say(line);
                }
            }
            let clock = match &ptp {
                Some(ptp) => ptp_line(&ptp.status()),
                None => "free-running".to_string(),
            };
            let level = |peak: f32| {
                if peak > 0.0 {
                    format!("{:.1} dBFS", 20.0 * peak.log10())
                } else {
                    "silent".to_string()
                }
            };
            let input = match &mut feeding {
                Feeding::Input(input) => {
                    let input = &mut input.source;
                    let level = level(input.take_peak());
                    let margin = match input.take_margin_ms() {
                        None => "n/a".to_string(),
                        Some(margin_ms) if margin_ms < 0.0 => format!(
                            "{margin_ms:+.1} ms (audio captured too late: raise --capture-delay-ms by {:.0})",
                            (-margin_ms).ceil() + 2.0
                        ),
                        Some(margin_ms) => format!("{margin_ms:+.1} ms"),
                    };
                    // Never with the pick made above; said if it happens.
                    let mismatched = match input.mismatched_packets() {
                        0 => String::new(),
                        n => format!(
                            ", {n} packets silent: the stream's channels are not the input's pick"
                        ),
                    };
                    format!(
                        " | input {:+.1} ppm, margin {margin}, peak {level}{mismatched}",
                        input.correction_ppm()
                    )
                }
                Feeding::Card(source) => {
                    let level = level(source.peak);
                    source.peak = 0.0;
                    let graph = source.card.graph();
                    if graph != source.told {
                        if let Some(words) = graph.words(
                            source.rate,
                            source.cycle,
                            card::Way::Send {
                                packet: source.cycle / source.cycle_packets.max(1),
                            },
                        ) {
                            lines.say(words);
                        }
                        source.told = graph;
                    }
                    let state = rate_match::tick(
                        &mut source.watch,
                        local_now_ns(),
                        source.card.graph_rate(),
                        source.card.not_driving(),
                        graph.short(),
                        || source.card.remake_unforced(),
                        &mut |line| lines.say(line),
                    )?;
                    format!(
                        " | card: {} packets without audio in time, {} passed over, peak {level}, {state}",
                        source.card.feed.missed(),
                        source.card.feed.skipped(),
                    )
                }
                Feeding::Tone(_) => String::new(),
            };
            // On two legs a packet failed only if it left on neither;
            // each leg's own failures are in the legs' part.
            let (away, failed) = if two_legs {
                (0, failed)
            } else {
                (
                    session.away_packets(),
                    refused(failed, session.away_packets()),
                )
            };
            let line = format!(
                "{clock} | {} packets sent | send lateness {:.3} ms typical, {:.2} ms worst, {over_quarter} over {} ms | resyncs {resyncs}{}{}{}{input}{}{}{}{}",
                session.sent(),
                late_sum as f64 / late_count.max(1) as f64 / 1e6,
                worst_late as f64 / 1e6,
                (packet_ns as f64 / 4e3).round() / 1e3,
                stalled_status(session.stalled_packets(), session.stalls(), late_burst()),
                held_status(session.held()),
                away_status(away),
                failed_status(failed),
                legs_status(&legs_of(&session)),
                float_status(session.non_finite(), session.subnormal()),
                receivers.line()
            );
            lines.status(line, status_to_stderr);
            worst_late = 0;
            (late_sum, late_count, over_quarter) = (0, 0, 0);
        }
    }

    session.withdraw();
    // The listing's goodbye, and the server stops.
    drop(serving);
    let nobody_reads = lines.closed();
    lines.settle();
    if let Some(writer) = &mut description_writer {
        if writer.owed() {
            writer.offer(session.description());
        }
        writer.finish();
    }
    lines.say(format!(
        "Stopped after {} packets; announcement withdrawn.",
        session.sent()
    ));
    if session.stalled_packets() > 0 {
        lines.say(format!(
            "{}.",
            stalled_status(session.stalled_packets(), session.stalls(), late_burst())
                .trim_start_matches(" | ")
        ));
    }
    let float = float_status(session.non_finite(), session.subnormal());
    if !float.is_empty() {
        lines.say(format!("{}.", float.trim_start_matches(" | ")));
    }
    if two_legs {
        lines.say(format!(
            "{}.",
            legs_status(&legs_of(&session)).trim_start_matches(" | ")
        ));
    }
    let failed = if two_legs {
        failed
    } else {
        refused(failed, session.away_packets())
    };
    if !two_legs && session.away_packets() > 0 {
        lines.say(format!(
            "{}.",
            away_status(session.away_packets()).trim_start_matches(" | ")
        ));
    }
    if let Some(line) = failed_summary(session.sent(), failed) {
        lines.say(line);
    }
    lines.finish();
    if send_failed_entirely(session.sent(), failed) {
        return Err("no packet could be sent. Check that \
                    the interface is up and has a route to the destination"
            .into());
    }
    if nobody_reads {
        return Err(NOBODY_READS.into());
    }
    Ok(())
}

/// Why `send` and `receive` end by themselves when a pipe they print to is
/// closed, as they always have. (One that is only not read stops nothing.)
const NOBODY_READS: &str = "whoever read this command's output is gone";

/// What a recording that ran into `error` after `seconds` says.
fn recording_failed(seconds: f64, error: &std::io::Error) -> String {
    format!("the recording stopped after {seconds:.1} s: {error}")
}

/// What the status line adds once the sending thread has stalled past the
/// point where the stream rejoins the present: the packets never sent
/// for it, which receivers report as lost.
/// Without the late burst (`aes67.late-burst` off) it is the limit that is
/// kept, how often says whether this machine is up to it.
fn stalled_status(stalled: u64, times: u64, late_burst: bool) -> String {
    match (stalled, late_burst) {
        (0, _) => String::new(),
        (n, true) => {
            format!(" | {n} packets skipped by stalls of this sender (receivers count them lost)")
        }
        (n, false) => format!(
            " | {n} packets skipped, {times} time{} this sender was woken too late, to keep \
             AES67 7.5's limit (receivers count them lost)",
            if times == 1 { "" } else { "s" }
        ),
    }
}

/// What the status line adds once a send has held after a sleep: nothing
/// before, then the packet times held so far.
fn held_status(held: u64) -> String {
    match held {
        0 => String::new(),
        n => format!(" | held {n} after sleeps"),
    }
}

/// Why a send holding after a sleep may wait for good: the clock service
/// has not acted on the sleep (its threads have stopped), or no leader is
/// heard and this machine may not serve. `None` otherwise.
fn still_waiting_why(ptp: &PtpService) -> Option<String> {
    let status = ptp.status();
    if status.resumes < anyway_stream::sleep::monitor().sleeps() {
        return Some(
            "the PTP clock service has not acted on the sleep: its threads may have stopped"
                .to_string(),
        );
    }
    if status.follower.state != LockState::NoLeader {
        return None;
    }
    let why = status.not_serving?;
    Some(format!(
        "no PTP leader heard since the machine slept, and this machine does not serve ({})",
        why_not_serving(why, ptp.link())
    ))
}

/// After this long holding, a send says if it may be waiting for good.
const HOLD_SAY_AFTER_NS: i64 = 10_000_000_000;
/// And says it again at most this often.
const HOLD_SAY_EVERY_NS: i64 = 60_000_000_000;

/// What the `send` command says of holds after a sleep.
#[derive(Default)]
struct Holds {
    /// When the hold under way began, and the count of holds before it.
    since: Option<(i64, u64)>,
    /// When it last said it was still waiting.
    said: Option<i64>,
}

impl Holds {
    /// The line, if any, for a call that held (`holding`) or did not, with
    /// [`SendSession::held`] now `held` at local time `now`. `why_waiting`
    /// is asked only when a long hold may say why it waits on.
    fn after(
        &mut self,
        holding: bool,
        held: u64,
        now: i64,
        why_waiting: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        match (holding, self.since) {
            (true, None) => {
                self.since = Some((now, held.saturating_sub(1)));
                self.said = None;
                Some("Holding after the machine slept: waiting for PTP.".to_string())
            }
            (true, Some((since, _))) => {
                let long = now - since >= HOLD_SAY_AFTER_NS;
                let due = self.said.is_none_or(|said| now - said >= HOLD_SAY_EVERY_NS);
                if !(long && due) {
                    return None;
                }
                let why = why_waiting()?;
                self.said = Some(now);
                Some(format!(
                    "Still holding after {:.0} s: {why}.",
                    (now - since) as f64 / 1e9
                ))
            }
            (false, Some((since, before))) => {
                self.since = None;
                Some(format!(
                    "Sending again: PTP has a time after the sleep (held {} packets, {:.1} s).",
                    held - before,
                    (now - since) as f64 / 1e9
                ))
            }
            (false, None) => None,
        }
    }
}

/// The status line's margin: the tightest of the second (`margin_ms`), or
/// `n/a` in a second in which no packet arrived (`packets`), as transit
/// is: the margin is measured against the newest packet, so while none
/// comes it only grows by the time gone, and says nothing about lateness.
fn margin_text(margin_ms: Option<f64>, packets: u64) -> String {
    match margin_ms.filter(|_| packets > 0) {
        Some(ms) if ms < 0.0 => format!("{ms:+.1} ms (audio arrived late)"),
        Some(ms) => format!("{ms:+.1} ms"),
        None => "n/a".to_string(),
    }
}

/// The line a receive ends with: the packets, the audio they carried
/// (`packet_ns` each), and apart from it the run's length (`run_frames`
/// at `rate`: what was played or written, silence included), how much of
/// it was held, and where it was written.
fn done_text(
    stats: &ReceiverStats,
    packet_ns: i64,
    run_frames: u64,
    held_frames: u64,
    rate: u32,
    written: Option<&Path>,
) -> String {
    let seconds = |frames: u64| frames as f64 / rate.max(1) as f64;
    format!(
        "Done: {} packets, {} lost, {} too late, {} reordered; {:.1} s of audio received, \
         in a run of {:.1} s{}{}.",
        stats.packets,
        stats.lost,
        stats.too_late,
        stats.reordered,
        stats.packets as f64 * packet_ns as f64 / 1e9,
        seconds(run_frames),
        match held_frames {
            0 => String::new(),
            held => format!(
                " ({:.1} s of it silence, waiting for the stream's description)",
                seconds(held)
            ),
        },
        match written {
            Some(path) => format!(", the run written to {}", path.display()),
            None => String::new(),
        },
    )
}

/// What the status line adds once packets were held while the interface
/// was away: nothing before, then the count so far.
fn away_status(away: u64) -> String {
    match away {
        0 => String::new(),
        1 => " | 1 packet held while the interface was away".to_string(),
        n => format!(" | {n} packets held while the interface was away"),
    }
}

/// The packets the socket refused: those that failed, less the ones that
/// (every away packet was first a failed call, so `failed >= away_packets`;
/// a resynced call never fails) failed because the interface was away, which are held, not failed (see
/// [`SendSession::away_packets`]).
fn refused(failed: u64, away_packets: u64) -> u64 {
    failed.saturating_sub(away_packets)
}

/// What the status line adds once packets have failed to send: nothing
/// before, then the count so far.
fn failed_status(failed: u64) -> String {
    match failed {
        0 => String::new(),
        1 => " | 1 packet failed to send".to_string(),
        n => format!(" | {n} packets failed to send"),
    }
}

/// What the exit summary adds when packets failed to send.
fn failed_summary(sent: u64, failed: u64) -> Option<String> {
    match (sent, failed) {
        (_, 0) => None,
        (0, 1) => Some("The 1 packet failed to send.".to_string()),
        (0, n) => Some(format!("All {n} packets failed to send.")),
        (_, 1) => Some("1 packet failed to send.".to_string()),
        (_, n) => Some(format!("{n} packets failed to send.")),
    }
}

/// Every packet that was tried failed. Like the other conditions that stop
/// the command from doing what it was asked (no PTP leader, an interface
/// that cannot be used), that ends it with an error and status 1; some
/// packets failing, as a link comes and goes, does not.
fn send_failed_entirely(sent: u64, failed: u64) -> bool {
    sent == 0 && failed > 0
}

#[cfg(test)]
mod tests {
    #[test]
    fn serve_sdp_is_off_by_default_and_takes_a_port_and_prefixes() {
        let send = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["anyway", "send"], args].concat())?;
            let Command::Send {
                serve_sdp,
                sdp_port,
                sdp_allow,
                ..
            } = cli.command
            else {
                panic!("not send");
            };
            Ok::<_, clap::Error>((serve_sdp, sdp_port, sdp_allow))
        };
        assert_eq!(send(&[]).unwrap(), (false, 8554, vec![]));
        assert_eq!(send(&["--serve-sdp"]).unwrap(), (true, 8554, vec![]));
        let (on, port, allow) = send(&[
            "--serve-sdp",
            "--sdp-port",
            "9000",
            "--sdp-allow",
            "203.0.113.0/24",
            "--sdp-allow",
            "203.0.113.7",
        ])
        .unwrap();
        assert!(on);
        assert_eq!(port, 9000);
        assert_eq!(
            allow,
            vec![
                "203.0.113.0/24".parse::<Prefix>().unwrap(),
                "203.0.113.7/32".parse::<Prefix>().unwrap()
            ]
        );
        // Neither means anything without --serve-sdp.
        assert!(send(&["--sdp-port", "9000"]).is_err());
        assert!(send(&["--sdp-allow", "198.0.0.0/8"]).is_err());
        assert!(send(&["--serve-sdp", "--sdp-allow", "198.0.0.0/40"]).is_err());
    }

    #[test]
    fn serve_sdp_says_what_changed_and_only_that() {
        let none = ServerStats::default();
        assert!(sdp_report(&none, &none, 0, None).is_empty());
        let mut now = none;
        now.refused_peers = 2;
        now.last_refused_peer = Some(Ipv4Addr::new(192, 0, 2, 9));
        now.refused_hosts = 1;
        now.bad_requests = 1;
        now.refused_busy = 1;
        now.timed_out = 3;
        let said = sdp_report(
            &none,
            &now,
            1,
            Some(("Anyway tone".to_string(), "Anyway tone (2)".to_string())),
        );
        assert_eq!(said.len(), 7, "{said:#?}");
        assert!(said[0].contains("\"Anyway tone (2)\""), "{}", said[0]);
        assert!(said[1].contains("refused 2 connection(s)") && said[1].contains("192.0.2.9"));
        assert!(said[5].contains("cut off 3 connection(s)"));
        // Nothing new, nothing said.
        assert!(sdp_report(&now, &now, 0, None).is_empty());
    }

    use super::*;
    use anyway_stream::output_guard::GuardCounts;
    use anyway_stream::ptp_service::Serve;

    #[test]
    fn the_recording_cards_counts_are_said_only_when_there_are_any() {
        assert_eq!(tap_words((0, 0, 0)), "");
        assert_eq!(
            tap_words((240, 0, 0)),
            ", 240 frames dropped and 0 silent (late cycles or rate conversion)"
        );
        assert_eq!(
            tap_words((0, 0, 7)),
            ", 7 frames asked beyond the card's buffer"
        );
    }

    #[test]
    fn a_sound_server_is_named_only_where_it_runs() {
        let line = input_rate_line(48_000, 48_000, false, true);
        assert_eq!(
            line.contains("PipeWire"),
            cfg!(target_os = "linux"),
            "{line}"
        );
    }

    #[test]
    fn the_grandmasters_time_is_said() {
        use anyway_stream::proto::ptp::{Announce, ClockIdentity};
        let announce = Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 128,
            clock_class: 6,
            clock_accuracy: 0x21,
            variance: 0x4e5d,
            priority2: 128,
            grandmaster: ClockIdentity([0xaa; 8]),
            steps_removed: 0,
            time_source: 0x20,
        };
        assert_eq!(
            quality_line(GrandmasterQuality::of(&announce, 0x023c)),
            "  grandmaster time: time and frequency traceable, PTP timescale, UTC offset 37 s, \
             class 6, accuracy 0x21, source 0x20"
        );
        assert!(quality_line(GrandmasterQuality::of(&announce, 0x0008))
            .contains("not traceable, PTP timescale, UTC offset 37 s (not valid)"));
    }

    #[test]
    fn what_ptp_did_not_measure_is_said_when_any() {
        use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
        use anyway_stream::proto::ptp::PortIdentity;
        let own = PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            port: 1,
        };
        let clock = OrdinaryClock::new(
            ClockConfig::follow_only(0, own),
            anyway_stream::clock::ClockModel::fixed(0, 0),
        );
        let mut status = clock.status();
        assert_eq!(ptp_counted_line(&status), None);
        status.duplicate_syncs = 3;
        status.off_link_discarded = 12;
        assert_eq!(
            ptp_counted_line(&status).unwrap(),
            "  counted: 3 duplicate Syncs, 12 messages from another \
             interface or subnet"
        );
    }

    #[test]
    fn another_ptp_program_is_said_when_it_comes_and_goes() {
        assert!(another_program_line(true).contains("runs on this computer"));
        assert!(another_program_line(false).contains("has gone"));
    }

    #[test]
    fn slow_sync_sends_are_said() {
        use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
        use anyway_stream::proto::ptp::PortIdentity;
        let own = PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            port: 1,
        };
        let clock = OrdinaryClock::new(
            ClockConfig::last_resort(0, own, false),
            anyway_stream::clock::ClockModel::fixed(0, 0),
        );
        let mut status = clock.status();
        status.role = Role::Leader;
        assert!(ptp_serve_line(&status, LinkKind::Wired).ends_with("(serving)"));
        status.late_sync_stamps = 3;
        let line = ptp_serve_line(&status, LinkKind::Wired);
        assert!(line.ends_with("(serving; 3 slow Sync sends)"), "{line}");
        let event = PtpEvent::LateSyncStamps {
            count: 2,
            slowest_send_ns: 1_500_000,
        };
        assert_eq!(
            PtpNarration::default().event(&event, LinkKind::Wired),
            Some(
                "PTP: 2 Syncs sent slowly (up to 1.500 ms); their Follow_Ups went, \
                 their times less exact"
                    .to_string()
            )
        );
    }

    #[test]
    fn a_listening_clock_says_what_lesser_clock_it_hears() {
        use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
        use anyway_stream::proto::ptp::{ClockIdentity, PortIdentity};
        let own = PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            port: 1,
        };
        let clock = OrdinaryClock::new(
            ClockConfig::preferred(0, own, 10, 10),
            anyway_stream::clock::ClockModel::fixed(0, 0),
        );
        let mut status = clock.status();
        assert_eq!(ptp_line(&status), "PTP no leader");
        let mut lesser = anyway_stream::proto::ptp::Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 255,
            clock_class: 248,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 255,
            grandmaster: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 9]),
            steps_removed: 0,
            time_source: 0xa0,
        };
        status.lesser_heard = Some(lesser);
        assert_eq!(
            ptp_line(&status),
            "PTP hears 02-00-00-FF-FE-00-00-09 (priority 255/255), a lesser clock: will serve"
        );
        lesser.priority1 = 200;
        status.lesser_heard = Some(lesser);
        assert!(ptp_line(&status).contains("(priority 200/255)"));
    }

    #[test]
    fn discovery_lines_show_names_from_the_network_escaped() {
        use anyway_stream::proto::text::is_hidden;
        let hostile = "Mix\u{1b}[2J\u{9b}31m\u{1b}]52;c;ZXZpbA==\u{7}\r\nfake\u{202e}x";
        let sdp = format!(
            "v=0\no=- 1 1 IN IP4 192.0.2.1\ns={}\nc=IN IP4 239.69.0.1\n\
             m=audio 5004 RTP/AVP 96\na=rtpmap:96 L24/48000/2\n",
            hostile.replace("\r\n", "")
        );
        let stream = Sdp::parse(&sdp).unwrap().streams().remove(0);
        let from = std::net::IpAddr::from(Ipv4Addr::new(192, 0, 2, 1));
        let ravenna = SessionKey::Ravenna {
            session: hostile.into(),
            address: Ipv4Addr::new(192, 0, 2, 1),
        };
        let sap = SessionKey::Sap {
            origin: from,
            session_id: 1,
        };
        let events = [
            StreamEvent::Found {
                stream: stream.clone(),
                from,
                via: Via::Sap,
                key: sap.clone(),
            },
            StreamEvent::Found {
                stream,
                from,
                via: Via::Ravenna {
                    session: hostile.into(),
                },
                key: ravenna.clone(),
            },
            StreamEvent::Lost {
                name: hostile.into(),
                from,
                via: Via::Sap,
                key: sap,
            },
            StreamEvent::Lost {
                name: hostile.into(),
                from,
                via: Via::Ravenna {
                    session: hostile.into(),
                },
                key: ravenna,
            },
        ];
        for event in &events {
            let line = discovery_line(event);
            assert!(!line.chars().any(is_hidden), "{line:?}");
            assert!(line.contains(r"Mix\u{1b}[2J\u{9b}31m\u{1b}]52"), "{line}");
        }
        assert!(discovery_line(&events[3]).contains(r"\u{d}\u{a}fake\u{202e}x"));

        // A protected stream is said, and marked, not dropped.
        let protected = sdp.replace("RTP/AVP", "RTP/SAVP");
        let left_out = Sdp::parse(&protected).unwrap().left_out().remove(0);
        let line = discovery_line(&StreamEvent::LeftOut {
            left_out,
            from,
            via: Via::Sap,
            key: SessionKey::Sap {
                origin: from,
                session_id: 1,
            },
        });
        assert!(line.starts_with("! \"Mix\\u{1b}[2J"), "{line}");
        assert!(
            line.ends_with("left out: protected (SRTP): this build cannot read it  from 192.0.2.1"),
            "{line}"
        );

        // A stream over a limit is said, not dropped.
        let big = sdp.replace("L24/48000/2", "L24/384000/64");
        let left_out = Sdp::parse(&big).unwrap().left_out().remove(0);
        let line = discovery_line(&StreamEvent::LeftOut {
            left_out,
            from,
            via: Via::Sap,
            key: SessionKey::Sap {
                origin: from,
                session_id: 1,
            },
        });
        assert!(!line.chars().any(is_hidden), "{line:?}");
        assert!(line.starts_with("! \"Mix\\u{1b}[2J"), "{line}");
        assert!(
            line.ends_with(
                "left out: over the limit: 384000 Hz and 64 channels need a 128.0 MiB \
                 receive buffer, over 64 MiB  from 192.0.2.1"
            ),
            "{line}"
        );

        // A stream of an encoding this build cannot read is said, with the
        // name escaped, and refused.
        let odd = sdp.replace("L24/48000/2", "L32\u{1b}[2J/48000/2");
        let left_out = Sdp::parse(&odd).unwrap().left_out().remove(0);
        assert_eq!(
            left_out_refusal(&left_out),
            format!("the stream {left_out}; refusing to receive it")
        );
        let line = discovery_line(&StreamEvent::LeftOut {
            left_out,
            from,
            via: Via::Sap,
            key: SessionKey::Sap {
                origin: from,
                session_id: 1,
            },
        });
        assert!(!line.chars().any(is_hidden), "{line:?}");
        assert!(line.starts_with("! \"Mix\\u{1b}[2J"), "{line}");
        assert!(
            line.ends_with(
                "left out: encoding \"L32\\u{1b}[2J\" is one this build cannot read  from 192.0.2.1"
            ),
            "{line}"
        );
    }

    /// During an outage the card keeps playing on and the margin, measured
    /// against the newest packet, grows by a second each second: in a
    /// second with no packets it says nothing, and no lateness is read
    /// into it.
    #[test]
    fn the_margin_is_n_a_in_a_second_with_no_packets() {
        assert_eq!(margin_text(Some(-13_226.1), 0), "n/a");
        assert_eq!(margin_text(Some(2.5), 0), "n/a");
        assert_eq!(margin_text(None, 0), "n/a");
        assert_eq!(margin_text(Some(2.5), 1000), "+2.5 ms");
        assert_eq!(
            margin_text(Some(-1.3), 1000),
            "-1.3 ms (audio arrived late)"
        );
        assert_eq!(margin_text(None, 1000), "n/a");
    }

    /// A sender that stopped 3 s before the end of a 600 s run: the audio
    /// received is what its packets carried, the run is said apart.
    #[test]
    fn the_closing_line_says_the_audio_received_and_the_run_apart() {
        let mut stats = ReceiverStats::default();
        stats.packets = 597_000;
        stats.lost = 2;
        assert_eq!(
            done_text(&stats, 1_000_000, 600 * 48_000, 0, 48_000, None),
            "Done: 597000 packets, 2 lost, 0 too late, 0 reordered; 597.0 s of audio received, \
             in a run of 600.0 s."
        );
        assert_eq!(
            done_text(
                &stats,
                1_000_000,
                600 * 48_000,
                2 * 48_000,
                48_000,
                Some(Path::new("out.wav"))
            ),
            "Done: 597000 packets, 2 lost, 0 too late, 0 reordered; 597.0 s of audio received, \
             in a run of 600.0 s (2.0 s of it silence, waiting for the stream's description), \
             the run written to out.wav."
        );
    }

    fn listed(name: &str, last: u8) -> SessionKey {
        SessionKey::Ravenna {
            session: name.to_string(),
            address: Ipv4Addr::new(192, 0, 2, last),
        }
    }

    #[test]
    fn a_hold_after_a_sleep_is_said_when_it_begins_while_it_lasts_and_when_it_ends() {
        const S: i64 = 1_000_000_000;
        let mut holds = Holds::default();
        let none = || -> Option<String> { panic!("not asked") };
        assert_eq!(holds.after(false, 0, 0, none), None);
        assert_eq!(
            holds.after(true, 1, S, none).as_deref(),
            Some("Holding after the machine slept: waiting for PTP.")
        );
        assert_eq!(holds.after(true, 2, 2 * S, none), None);
        // A leader comes back, or this machine may serve: nothing more.
        assert_eq!(holds.after(true, 3, 12 * S, || None), None);
        let why = || Some("no PTP leader heard".to_string());
        let still = "Still holding after 12 s: no PTP leader heard.";
        assert_eq!(holds.after(true, 4, 13 * S, why).as_deref(), Some(still));
        // At most once a minute.
        for t in 14..73 {
            assert_eq!(holds.after(true, 5, t * S, why), None);
        }
        assert!(holds.after(true, 6, 73 * S, why).is_some());
        assert_eq!(
            holds.after(false, 7_000, 80 * S, none).as_deref(),
            Some("Sending again: PTP has a time after the sleep (held 7000 packets, 79.0 s).")
        );
        assert_eq!(holds.after(false, 7_000, 81 * S, none), None);
        assert_eq!(held_status(0), "");
        assert_eq!(held_status(7_000), " | held 7000 after sleeps");
    }

    #[test]
    fn times_are_said_in_a_unit_that_suits_them() {
        assert_eq!(signed_time(0), "+0 ns");
        assert_eq!(signed_time(-3_540), "-3.5 µs");
        assert_eq!(signed_time(2_751), "+2.8 µs");
        assert_eq!(signed_time(-100_000_000), "-100.000 ms");
        assert_eq!(signed_time(276_000_000_000), "+276.000 s");
        assert_eq!(time_words(35_400_000), "35.400 ms");
        assert_eq!(signed_time(i64::MIN), "-9223372036.855 s");
    }

    #[test]
    fn the_ptp_command_says_each_event_as_it_happens() {
        let gm = ClockIdentity([0x10; 8]);
        let link = LinkKind::Wired;
        let mut said = PtpNarration::default();
        let mut lines = Vec::new();
        let mut say = |said: &mut PtpNarration, event: PtpEvent| {
            lines.extend(said.event(&event, link));
        };
        say(&mut said, PtpEvent::Serving { carried_on: false });
        say(&mut said, PtpEvent::Following { grandmaster: gm });
        say(
            &mut said,
            PtpEvent::Slewing {
                by_ns: -3_540,
                duration_ns: 35_400_000,
            },
        );
        say(&mut said, PtpEvent::Locked { grandmaster: gm });
        say(&mut said, PtpEvent::LeaderLost { grandmaster: gm });
        say(
            &mut said,
            PtpEvent::NoSync {
                grandmaster: gm,
                barred_ns: None,
            },
        );
        say(
            &mut said,
            PtpEvent::NoSync {
                grandmaster: gm,
                barred_ns: Some(20_000_000_000),
            },
        );
        say(&mut said, PtpEvent::Serving { carried_on: true });
        say(
            &mut said,
            PtpEvent::Resumed {
                slept_ns: 276_000_000_000,
            },
        );
        say(
            &mut said,
            PtpEvent::TimeStepped {
                by_ns: 276_000_000_000,
            },
        );
        say(&mut said, PtpEvent::Following { grandmaster: gm });
        say(
            &mut said,
            PtpEvent::StepHeld {
                grandmaster: gm,
                by_ns: 1_000_000_000,
            },
        );
        say(&mut said, PtpEvent::GrandmasterRefused { grandmaster: gm });
        say(
            &mut said,
            PtpEvent::AnnounceIntervalDiffers {
                leader: gm,
                stated_log: 3,
                own_log: 1,
            },
        );
        assert_eq!(
            lines,
            [
                "PTP: took over as grandmaster, serving its own time",
                "PTP: yielded to 10-10-10-10-10-10-10-10",
                "PTP: slewing from offset -3.5 µs over 35.400 ms",
                "PTP: locked to 10-10-10-10-10-10-10-10",
                "PTP: lost grandmaster 10-10-10-10-10-10-10-10",
                "PTP: grandmaster 10-10-10-10-10-10-10-10 announces but sends no Sync; \
                 still followed, no lock, until its Syncs return",
                "PTP: grandmaster 10-10-10-10-10-10-10-10 announces but sends no Sync; \
                 another leader is followed, and it is not for 20 s",
                "PTP: took over as grandmaster, carrying on the time it followed",
                "PTP: resumed after sleeping 276.000 s; stopped serving, listening again",
                "PTP: time stepped by +276.000 s",
                "PTP: following 10-10-10-10-10-10-10-10",
                "PTP: grandmaster 10-10-10-10-10-10-10-10's time jumped by +1.000 s, beyond \
                 --ptp-max-step; held, not followed (restart to follow it)",
                "PTP: grandmaster 10-10-10-10-10-10-10-10 is not on the allow-list; not followed",
                "PTP: warning: 10-10-10-10-10-10-10-10 announces every 8 s and this machine \
                 expects every 2 s, which strict counts its time-outs in: give both the same \
                 interval (--ptp-announce-interval 3), or they may take the lead from each \
                 other again and again",
            ]
        );
    }

    #[test]
    fn a_lost_lock_is_said_and_so_is_its_return() {
        let mut said = PtpNarration::default();
        // Not locked at first is no loss.
        assert_eq!(said.lock(false), None);
        assert_eq!(said.lock(true), None);
        assert_eq!(said.lock(true), None);
        assert_eq!(said.lock(false).as_deref(), Some("PTP: lock lost"));
        assert_eq!(said.lock(false), None);
        assert_eq!(said.lock(true).as_deref(), Some("PTP: lock regained"));
    }

    #[test]
    fn seconds_count_real_time() {
        let end = until(Some(2));
        let left = end - through_sleep_ns();
        assert!(left > 1_900_000_000 && left <= 2_000_000_000, "{left}");
        assert_eq!(until(None), i64::MAX);
    }

    #[test]
    fn the_flags_choose_how_this_machine_serves() {
        let mut options = PtpOptions::follow(3);
        options.identity = Some(ClockIdentity([7; 8]));
        let by_default = ptp_config(options, false, 0);
        assert_eq!(by_default.serve, Serve::ByQuality);
        assert_eq!(by_default.domain, 3);
        assert_eq!(by_default.identity, Some(ClockIdentity([7; 8])));
        assert_eq!(ptp_config(options, true, 0).serve, Serve::Never);
        options.grandmaster = true;
        options.priority1 = 100;
        assert_eq!(
            ptp_config(options, false, 0).serve,
            Serve::Prefer { priority1: 100 }
        );
    }

    #[test]
    fn grandmaster_is_at_the_computer_priority_unless_asked_and_every_command_takes_no_serve() {
        let parsed = |args: &[&str]| Cli::try_parse_from([&["anyway"], args].concat());
        let cli = parsed(&["--grandmaster", "ptp"]).unwrap();
        assert_eq!(priority1(&cli, cli_profile(&cli)), 250);
        let mut options = PtpOptions::follow(0);
        options.grandmaster = cli.grandmaster;
        options.priority1 = priority1(&cli, cli_profile(&cli));
        assert_eq!(
            ptp_config(options, false, 1).serve,
            Serve::Prefer { priority1: 250 }
        );
        assert_eq!(
            parsed(&["--grandmaster", "--priority1", "100", "ptp"])
                .unwrap()
                .priority1,
            Some(100)
        );
        // `card` takes --no-serve as the others do.
        for command in [&["card"][..], &["ptp"], &["receive", "x"], &["send"]] {
            let cli = parsed(&[&["--no-serve"], command].concat()).unwrap();
            assert!(cli.no_serve, "{command:?}");
        }
        assert!(parsed(&["--no-serve", "--grandmaster", "card"]).is_err());
    }

    #[test]
    fn a_departure_nothing_stamped_is_said_with_its_uncertainty() {
        let mut said = None;
        assert_eq!(departures_line(&mut said, None), None);
        let first = departures_line(&mut said, Some(3_200)).unwrap();
        assert!(first.contains("up to 3.2 µs"), "{first}");
        // Not again for a little more; again at twice as much; and its end.
        assert_eq!(departures_line(&mut said, Some(5_000)), None);
        assert!(departures_line(&mut said, Some(6_400))
            .unwrap()
            .contains("6.4 µs"));
        assert!(departures_line(&mut said, None).unwrap().contains("again"));
        assert_eq!(departures_line(&mut said, None), None);
    }

    #[test]
    fn the_stamping_line_says_which_messages_get_which_stamps() {
        let hardware = stamping_words(Timestamping::Hardware, true);
        assert!(hardware
            .starts_with("event messages (Sync, Delay_Req) stamped both ways by the network card"));
        assert!(hardware.contains("general messages"));
        assert!(!stamping_words(Timestamping::Kernel, true).contains("network card"));
        assert!(stamping_words(Timestamping::Software, false).contains("this program"));
    }

    #[test]
    fn hardware_timestamps_are_auto_unless_asked_and_steering_is_opt_in() {
        let parsed = |args: &[&str]| {
            Cli::try_parse_from([&["anyway"], args].concat())
                .map(|cli| (cli.ptp_hardware_timestamps, cli.ptp_steer_card_clock))
        };
        assert_eq!(parsed(&["ptp"]).unwrap(), (HardwareArg::Auto, false));
        assert_eq!(
            parsed(&["ptp", "--ptp-hardware-timestamps", "required"]).unwrap(),
            (HardwareArg::Required, false)
        );
        assert_eq!(
            parsed(&["--ptp-hardware-timestamps", "off", "receive", "x"]).unwrap(),
            (HardwareArg::Off, false)
        );
        assert_eq!(
            parsed(&["ptp", "--ptp-steer-card-clock", "--measure"]).unwrap(),
            (HardwareArg::Auto, true)
        );
        assert!(parsed(&["ptp", "--ptp-hardware-timestamps", "on"]).is_err());
        let config = PtpConfig::follow(0);
        assert_eq!(config.hardware_timestamps, HardwareTimestamps::Auto);
        assert!(!config.steer_card_clock);
    }

    #[test]
    fn the_delay_mechanism_is_the_profiles_unless_asked() {
        let parsed = |args: &[&str]| {
            Cli::try_parse_from([&["anyway"], args].concat()).map(|cli| {
                (
                    cli.ptp_delay_mechanism,
                    cli.ptp_pdelay_interval,
                    cli_profile(&cli),
                )
            })
        };
        assert_eq!(
            parsed(&["ptp"]).unwrap(),
            (None, None, PtpProfile::Aes67Media)
        );
        assert_eq!(
            parsed(&[
                "ptp",
                "--ptp-delay-mechanism",
                "p2p",
                "--ptp-pdelay-interval",
                "3"
            ])
            .unwrap(),
            (Some(DelayArg::P2p), Some(3), PtpProfile::Aes67Media)
        );
        assert_eq!(
            parsed(&["--ptp-profile", "1588-p2p", "ptp"]).unwrap(),
            (None, None, PtpProfile::Ieee1588P2P)
        );
        assert_eq!(
            parsed(&["--ptp-profile", "1588-e2e", "receive", "x"])
                .unwrap()
                .2,
            PtpProfile::Ieee1588E2E
        );
        assert!(parsed(&["ptp", "--ptp-pdelay-interval", "6"]).is_err());
        assert!(parsed(&["ptp", "--ptp-delay-mechanism", "e2e2"]).is_err());
        // Not given: the profile decides (P2P under J.4 only).
        let config = PtpConfig::follow(0);
        assert_eq!(config.delay_mechanism, None);
        assert_eq!(config.log_min_pdelay_req_interval, None);
        assert_eq!(
            PtpProfile::Ieee1588P2P.default_delay_mechanism(),
            DelayMechanism::P2P
        );
        assert_eq!(
            PtpProfile::Aes67Media.default_delay_mechanism(),
            DelayMechanism::E2E
        );
        // `card` does not take them.
        let cli = Cli::try_parse_from(["anyway", "--ptp-delay-mechanism", "p2p", "card"]);
        if let Ok(cli) = cli {
            let profile = cli_profile(&cli);
            assert!(profile_flags_refused(&cli, profile, 0).is_some());
        }
    }

    #[test]
    fn port_interval_flags_are_taken_under_the_1588_profiles_within_their_ranges() {
        let refused = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["anyway"], args].concat()).expect("parses");
            let profile = cli_profile(&cli);
            profile_flags_refused(&cli, profile, 0)
        };
        let edges = [
            (["--ptp-announce-interval", "0"], true),
            (["--ptp-announce-interval", "4"], true),
            (["--ptp-announce-interval", "5"], false),
            (["--ptp-sync-interval", "-1"], true),
            (["--ptp-sync-interval", "1"], true),
            (["--ptp-sync-interval", "-2"], false),
            (["--ptp-delay-req-interval", "5"], true),
            (["--ptp-delay-req-interval", "-1"], false),
            (["--ptp-announce-timeout", "2"], true),
            (["--ptp-announce-timeout", "10"], true),
            (["--ptp-announce-timeout", "1"], false),
            (["--ptp-announce-timeout", "11"], false),
        ];
        for profile in ["1588-e2e", "1588-p2p"] {
            for (flag, taken) in edges {
                let why = refused(&["--ptp-profile", profile, "ptp", flag[0], flag[1]]);
                assert_eq!(why.is_none(), taken, "{profile} {flag:?}: {why:?}");
                if let Some(why) = why {
                    assert!(why.contains("is outside") && why.contains(flag[0]), "{why}");
                }
            }
        }
        // Under aes67 too since phase 2, within AES67-2018 A.2.2's ranges.
        assert!(refused(&["ptp", "--ptp-sync-interval", "-4"]).is_none());
        let why = refused(&["ptp", "--ptp-sync-interval", "2"]).expect("outside A.2.2");
        assert!(
            why.contains("--ptp-sync-interval") && why.contains("is outside"),
            "{why}"
        );
        let why = refused(&[
            "--ptp-profile",
            "st2059-2",
            "ptp",
            "--ptp-sync-interval",
            "0",
        ])
        .expect("refused under st2059-2");
        assert!(why.contains("outside -7 to -1"), "{why}");
        // ST 2059-2:2021 6.5.2: each over its range, Pdelay_Req from the
        // Sync interval to 5 more.
        let st = ["--ptp-profile", "st2059-2", "ptp", "--ptp-sync-interval"];
        for (sync, pdelay, taken) in [
            ("-7", "-7", true),
            ("-7", "-2", true),
            ("-7", "-1", false),
            ("-3", "2", true),
            ("-3", "-4", false),
        ] {
            let why = refused(&[&st[..], &[sync, "--ptp-pdelay-interval", pdelay]].concat());
            assert_eq!(why.is_none(), taken, "{sync} {pdelay}: {why:?}");
            if let Some(why) = why {
                assert!(why.contains("--ptp-pdelay-interval"), "{why}");
            }
        }
        let cli = Cli::try_parse_from([
            "anyway",
            "--ptp-profile",
            "1588-e2e",
            "ptp",
            "--ptp-sync-interval",
            "-1",
            "--ptp-announce-timeout",
            "10",
        ])
        .unwrap();
        let intervals = cli_intervals(&cli);
        assert_eq!(intervals.log_sync_interval, Some(-1));
        assert_eq!(intervals.announce_receipt_timeout, Some(10));
        assert_eq!(intervals.log_announce_interval, None);
    }

    #[test]
    fn the_peer_delay_line_says_the_link_on_a_p2p_port_only() {
        use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
        use anyway_stream::proto::ptp::PortIdentity;
        let own = PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            port: 1,
        };
        let mut config = ClockConfig::follow_only(0, own);
        let e2e = OrdinaryClock::new(config, anyway_stream::clock::ClockModel::fixed(0, 0));
        assert_eq!(peer_delay_line(&e2e.status().peer_delay), None);
        config.delay_mechanism = Some(DelayMechanism::P2P);
        config.log_min_pdelay_req_interval = Some(2);
        let p2p = OrdinaryClock::new(config, anyway_stream::clock::ClockModel::fixed(0, 0));
        let mut peer = p2p.status().peer_delay;
        assert_eq!(
            peer_delay_line(&peer).unwrap(),
            "  peer delay (P2P): link not measured yet, a Pdelay_Req every 4 s"
        );
        peer.mean_link_delay_ns = Some(80_049);
        peer.peer = Some(own);
        assert_eq!(
            peer_delay_line(&peer).unwrap(),
            "  peer delay (P2P): link 80.0 µs to 02-00-00-FF-FE-00-00-01, a Pdelay_Req every 4 s"
        );
        peer.mean_link_delay_ns = None;
        peer.clean_rounds_needed = 9;
        assert_eq!(
            peer_delay_line(&peer).unwrap(),
            "  peer delay (P2P): link not measured yet to 02-00-00-FF-FE-00-00-01, \
             a Pdelay_Req every 4 s; more than one port answers: held until 9 more \
             requests are answered by one"
        );
    }

    #[test]
    fn clock_addresses_are_off_unless_given_and_do_not_go_with_serving() {
        let cli = |args: &[&str]| Cli::try_parse_from([&["anyway"], args].concat());
        let why = |args: &[&str]| unicast_flags_refused(&cli(args).unwrap());
        assert!(cli(&["ptp"]).unwrap().ptp_unicast_leader.is_empty());
        assert!(cli(&["ptp", "--ptp-unicast-leader", "clock.example"]).is_err());
        let given = [
            "ptp",
            "--ptp-unicast-leader",
            "192.0.2.1",
            "--ptp-unicast-leader",
            "192.0.2.2",
        ];
        assert_eq!(cli(&given).unwrap().ptp_unicast_leader.len(), 2);
        // The old name is taken, beside the new one too, and not shown.
        let mut old = given;
        old[1] = "--ptp-unicast-master";
        assert_eq!(
            cli(&old).unwrap().ptp_unicast_leader,
            cli(&given).unwrap().ptp_unicast_leader
        );
        let help = <Cli as clap::CommandFactory>::command()
            .render_long_help()
            .to_string();
        assert!(help.contains("--ptp-unicast-leader"));
        assert!(!help.contains("unicast-master"));
        assert_eq!(why(&given), None);
        let with = |more: &[&str]| why(&[&given, more].concat()).unwrap();
        assert!(with(&["--grandmaster"]).contains("gives no time to others"));
        assert!(with(&["--ptp-on-link-only"]).contains("only the addresses given"));
        assert_eq!(why(&["ptp", "--grandmaster", "--ptp-on-link-only"]), None);
    }

    #[test]
    fn what_a_clock_address_does_is_said_when_it_changes() {
        use anyway_stream::clock::ClockModel;
        use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
        use anyway_stream::proto::ptp::PortIdentity;
        let identity = PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            port: 1,
        };
        let mut config = ClockConfig::follow_only(110, identity);
        config.unicast_leaders = UnicastTable::new(&["192.0.2.1".parse().unwrap()]).unwrap();
        let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
        let mut said = UnicastNarration::default();
        let mut lines = Vec::new();
        for ms in 0..20_000i64 {
            let now = ms * 1_000_000;
            clock.poll(now);
            lines.extend(said.lines(clock.unicast_status(now)));
        }
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("  clock 192.0.2.1: asked, no answer for "));
        assert!(said.lines(None).is_empty());
    }

    #[test]
    fn serving_by_address_needs_a_clock_that_may_serve() {
        let cli = |args: &[&str]| Cli::try_parse_from([&["anyway"], args].concat());
        let why = |args: &[&str]| unicast_flags_refused(&cli(args).unwrap());
        assert!(!cli(&["ptp"]).unwrap().ptp_unicast_serve);
        assert!(cli(&["ptp", "--ptp-unicast-client", "192.0.2.9"]).is_err());
        let serve = [
            "ptp",
            "--ptp-unicast-serve",
            "--ptp-unicast-client",
            "192.0.2.9",
        ];
        assert_eq!(why(&serve), None);
        let with = |more: &[&str]| why(&[&serve, more].concat()).unwrap();
        assert!(with(&["--no-serve"]).contains("may serve"));
        assert!(with(&["--ptp-profile", "st2059-2"]).contains("may serve"));
        assert!(with(&["--ptp-unicast-leader", "192.0.2.1"]).contains("do not go together"));
    }

    #[test]
    fn ptp_on_link_only_is_off_unless_asked() {
        let parsed = |args: &[&str]| {
            Cli::try_parse_from([&["anyway"], args].concat()).map(|cli| cli.ptp_on_link_only)
        };
        assert!(!parsed(&["ptp"]).unwrap());
        assert!(parsed(&["ptp", "--ptp-on-link-only"]).unwrap());
        assert!(parsed(&["--ptp-on-link-only", "receive", "x"]).unwrap());
        assert!(!PtpConfig::follow(0).on_link_only);
    }

    #[test]
    fn the_ptp_step_guard_is_off_unless_asked() {
        let parsed = |args: &[&str]| {
            Cli::try_parse_from([&["anyway"], args].concat()).map(|cli| cli.ptp_max_step)
        };
        assert_eq!(parsed(&["ptp"]).unwrap(), None);
        assert_eq!(parsed(&["ptp", "--ptp-max-step", "5"]).unwrap(), Some(5));
        assert_eq!(
            parsed(&["--ptp-max-step", "100", "receive", "x"]).unwrap(),
            Some(100)
        );
        assert!(parsed(&["ptp", "--ptp-max-step", "0"]).is_err());
        assert!(parsed(&["ptp", "--ptp-max-step", "-1"]).is_err());
        assert_eq!(max_step_ns(0), None);
        assert_eq!(max_step_ns(5), Some(5_000_000));
        assert!(PtpConfig::follow(0).max_step_ns.is_none());
    }

    #[test]
    fn the_ptp_minor_version_is_1_unless_asked() {
        let parsed = |args: &[&str]| {
            Cli::try_parse_from([&["anyway"], args].concat())
                .map(|cli| cli.ptp_minor_version.unwrap_or(DEFAULT_PTP_MINOR_VERSION))
        };
        assert_eq!(parsed(&["ptp"]).unwrap(), 1);
        assert_eq!(parsed(&["ptp", "--ptp-minor-version", "0"]).unwrap(), 0);
        assert_eq!(
            parsed(&["--ptp-minor-version", "0", "receive", "x"]).unwrap(),
            0
        );
        assert!(parsed(&["ptp", "--ptp-minor-version", "2"]).is_err());
        // `card` takes it as the others do (it wrote 2.0 and refused 1 up
        // to 0.1.0-beta.4).
        assert_eq!(parsed(&["card"]).unwrap(), 1);
        assert_eq!(parsed(&["card", "--ptp-minor-version", "1"]).unwrap(), 1);
        assert_eq!(parsed(&["card", "--ptp-minor-version", "0"]).unwrap(), 0);
        let options = PtpOptions::follow(0);
        assert_eq!(ptp_config(options, false, 1).ptp_minor_version, 1);
        assert_eq!(ptp_config(options, true, 0).ptp_minor_version, 0);
    }

    #[test]
    fn receive_and_send_take_the_rate_flags_with_a_card_only() {
        let refused = |args: &[&str]| {
            card_rate_flags_refused(&Cli::try_parse_from([&["anyway"], args].concat()).unwrap())
        };
        let resamples = Some(
            "this command resamples (its card runs on its own clock); --rate-mismatch is for \
             the card commands."
                .to_owned(),
        );
        assert_eq!(
            refused(&["receive", "x", "--play", "--rate-mismatch", "match"]),
            resamples
        );
        assert_eq!(
            refused(&["receive", "x", "--device", "d", "--force-shared-rate"]),
            resamples
        );
        assert_eq!(
            refused(&["send", "--input", "--rate-mismatch", "keep"]),
            resamples
        );
        assert_eq!(
            refused(&["send", "--input-device", "d", "--force-shared-rate"]),
            resamples
        );
        assert_eq!(
            refused(&["send", "--rate-mismatch", "match"]).as_deref(),
            Some("--rate-mismatch and --force-shared-rate are for --card.")
        );
        assert_eq!(
            refused(&["receive", "x", "--card", "--force-shared-rate"]).as_deref(),
            Some("--force-shared-rate is for --rate-mismatch match.")
        );
        for args in [
            &[
                "receive",
                "x",
                "--card",
                "--rate-mismatch",
                "match",
                "--force-shared-rate",
            ][..],
            &["send", "--card", "C", "--rate-mismatch", "match"],
            &["send", "--card", "C", "--rate-mismatch", "keep"],
            &["receive", "x", "--play"],
            &["send", "--input"],
        ] {
            assert_eq!(refused(args), None, "{args:?}");
        }
    }

    #[test]
    fn card_takes_a_rate_mismatch_and_refuses_to_force_a_shared_graph() {
        let card = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["anyway", "card"], args].concat())?;
            match cli.command {
                Command::Card {
                    rate_mismatch,
                    force_shared_rate,
                    ..
                } => {
                    Ok::<_, clap::Error>((rate_mismatch.map(RateMismatch::from), force_shared_rate))
                }
                _ => unreachable!(),
            }
        };
        assert_eq!(card(&[]).unwrap(), (None, false));
        assert_eq!(
            card(&["--rate-mismatch", "match"]).unwrap(),
            (Some(RateMismatch::Match), false)
        );
        assert_eq!(
            card(&["--rate-mismatch", "keep"]).unwrap(),
            (Some(RateMismatch::Keep), false)
        );
        assert!(card(&["--rate-mismatch", "resample"]).is_err());
        let cli = Cli::try_parse_from(["anyway", "card", "--force-shared-rate"]).unwrap();
        assert_eq!(
            card_force_shared_rate_refused(&cli),
            Some("--force-shared-rate: there is no shared graph on this card")
        );
        let cli = Cli::try_parse_from(["anyway", "card"]).unwrap();
        assert_eq!(card_force_shared_rate_refused(&cli), None);
        // The help gives the PM's words for keep.
        let help = <Cli as clap::CommandFactory>::command()
            .find_subcommand_mut("card")
            .unwrap()
            .render_long_help()
            .to_string();
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains(
                "keep: the card keeps its rate. On the bridge a stream at another rate is \
                 silent, with both rates. On the PipeWire cards PipeWire converts as today"
            ),
            "{help}"
        );
    }

    #[test]
    fn the_ptp_profile_is_aes67_unless_asked_and_st2059_2_follows_in_domain_127() {
        let parsed = |args: &[&str]| Cli::try_parse_from([&["anyway"], args].concat());
        let resolve = |args: &[&str]| {
            let cli = parsed(args).unwrap();
            let profile = cli_profile(&cli);
            let domain = cli.domain.unwrap_or(profile.default_domain());
            (
                profile,
                domain,
                profile_flags_refused(&cli, profile, domain),
            )
        };
        assert_eq!(resolve(&["ptp"]), (PtpProfile::Aes67Media, 0, None));
        assert_eq!(
            resolve(&["ptp", "--domain", "127"]),
            (PtpProfile::Aes67Media, 127, None)
        );
        // Domains 128 to 255 are reserved (IEEE 1588-2019 7.1.4, Table 2):
        // refused under the AES67 profile too.
        for domain in ["128", "200", "255"] {
            let (_, _, why) = resolve(&["ptp", "--domain", domain]);
            let why = why.expect(domain);
            assert!(
                why.contains("0 to 127") && why.contains("reserved"),
                "{why}"
            );
        }
        assert_eq!(
            resolve(&["ptp", "--ptp-profile", "st2059-2"]),
            (PtpProfile::St2059_2, 127, None)
        );
        assert_eq!(
            resolve(&["--ptp-profile", "st2059-2", "--domain", "5", "receive", "x"]),
            (PtpProfile::St2059_2, 5, None)
        );
        assert!(parsed(&["ptp", "--ptp-profile", "st2059"]).is_err());
        // Refused, each with its reason: serving, a domain over 127, `card`.
        let (_, _, why) = resolve(&["ptp", "--ptp-profile", "st2059-2", "--grandmaster"]);
        assert!(why.unwrap().contains("follows only"));
        let (_, _, why) = resolve(&["ptp", "--ptp-profile", "st2059-2", "--domain", "128"]);
        assert!(why.unwrap().contains("0 to 127"));
        let (_, _, why) = resolve(&["--ptp-profile", "st2059-2", "card"]);
        assert!(why.unwrap().contains("`card` does not take"));
        // Follow only, whether or not --no-serve was given.
        let options = PtpOptions::follow(127);
        for no_serve in [false, true] {
            let config = ptp_config_with_profile(options, no_serve, 0, PtpProfile::St2059_2);
            assert_eq!(config.serve, Serve::Never);
            assert_eq!((config.profile, config.domain), (PtpProfile::St2059_2, 127));
        }
        // AES67 as before.
        let config = ptp_config_with_profile(options, false, 0, PtpProfile::Aes67Media);
        assert_eq!(config.serve, Serve::ByQuality);
        assert_eq!(config.profile, PtpProfile::Aes67Media);
        assert_eq!(follow_only_words(false), "--no-serve given");
        assert!(follow_only_words(true).contains("st2059-2"));
    }

    /// AES67-2018 A.2.2 through `--aes67-defaults`: the profile with
    /// Annex A's values, priority1 128 unless asked, domain 0; refused
    /// with st2059-2 and for `card`; the default keeps 250.
    #[test]
    fn aes67_defaults_asks_for_annex_a_values() {
        let parsed = |args: &[&str]| Cli::try_parse_from([&["anyway"], args].concat()).unwrap();
        let cli = parsed(&["--aes67-defaults", "--grandmaster", "ptp"]);
        let profile = cli_profile(&cli);
        assert_eq!(profile, PtpProfile::Aes67Defaults);
        assert_eq!(cli.domain.unwrap_or(profile.default_domain()), 0);
        assert_eq!(profile_flags_refused(&cli, profile, 0), None);
        assert_eq!(priority1(&cli, profile), 128);
        let cli = parsed(&["--aes67-defaults", "--priority1", "100", "send"]);
        assert_eq!(priority1(&cli, cli_profile(&cli)), 100);
        let cli = parsed(&["ptp"]);
        assert_eq!(cli_profile(&cli), PtpProfile::Aes67Media);
        assert_eq!(priority1(&cli, cli_profile(&cli)), 250);
        // Serving by quality, as without --grandmaster: the library puts
        // it at 128 under this profile (see ptp_service's tests).
        let config =
            ptp_config_with_profile(PtpOptions::follow(0), false, 1, PtpProfile::Aes67Defaults);
        assert_eq!(config.serve, Serve::ByQuality);
        assert_eq!(config.profile, PtpProfile::Aes67Defaults);
        // Refused with another profile, and for `card`.
        let cli = parsed(&["--aes67-defaults", "--ptp-profile", "st2059-2", "ptp"]);
        let why = profile_flags_refused(&cli, cli_profile(&cli), 127).unwrap();
        assert!(why.contains("does not go with"), "{why}");
        let cli = parsed(&["--aes67-defaults", "card"]);
        let why = profile_flags_refused(&cli, cli_profile(&cli), 0).unwrap();
        assert!(why.contains("`card` does not take"), "{why}");
    }

    /// IEEE 1588-2019 I.3.2 and I.4.2: priority1 is 128 by default, also
    /// with --grandmaster: read off the Announce of the clock the command
    /// line asks for. AES67 keeps a computer's 250.
    #[test]
    fn a_grandmaster_announces_its_profiles_default_priority1() {
        use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
        use anyway_stream::proto::ptp::{self, Message, PortIdentity};
        let announced = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["anyway", "--grandmaster"], args, &["ptp"]].concat())
                .unwrap();
            let profile = cli_profile(&cli);
            let mut options = PtpOptions::follow(0);
            options.grandmaster = cli.grandmaster;
            options.priority1 = priority1(&cli, profile);
            let asked = ptp_config_with_profile(options, false, 1, profile);
            let Serve::Prefer { priority1 } = asked.serve else {
                panic!("{:?}", asked.serve)
            };
            let own = PortIdentity {
                clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
                port: 1,
            };
            let mut config = ClockConfig::preferred(asked.domain, own, priority1, 128);
            config.profile = asked.profile;
            let mut clock =
                OrdinaryClock::new(config, anyway_stream::clock::ClockModel::fixed(0, 0));
            (0..10_000i64)
                .flat_map(|step| clock.poll(step * 10_000_000))
                .find_map(|sent| match ptp::parse(&sent.bytes) {
                    Ok((_, Message::Announce(announce))) => Some(announce.priority1),
                    _ => None,
                })
                .expect("it serves")
        };
        for profile in ["1588-e2e", "1588-p2p"] {
            assert_eq!(announced(&["--ptp-profile", profile]), 128, "{profile}");
            let given = announced(&["--ptp-profile", profile, "--priority1", "250"]);
            assert_eq!(given, 250, "{profile}");
        }
        assert_eq!(announced(&["--aes67-defaults"]), 128);
        assert_eq!(announced(&[]), 250);
    }

    /// SMPTE ER 1009:2023 section 7 (backlog F62): management answering
    /// can be turned off, for `ptp`, `receive` and `send`.
    #[test]
    fn ptp_management_is_on_unless_turned_off() {
        let parsed = |args: &[&str]| Cli::try_parse_from([&["anyway"], args].concat());
        assert_eq!(parsed(&["ptp"]).unwrap().ptp_management, OnOff::On);
        let cli = parsed(&["--ptp-management", "off", "ptp"]).unwrap();
        assert_eq!(cli.ptp_management, OnOff::Off);
        assert_eq!(profile_flags_refused(&cli, cli_profile(&cli), 0), None);
        let cli = parsed(&["--ptp-management", "off", "card"]).unwrap();
        let why = profile_flags_refused(&cli, cli_profile(&cli), 0).unwrap();
        assert!(why.contains("`card` does not take"), "{why}");
        assert!(parsed(&["--ptp-management", "maybe", "ptp"]).is_err());
        assert!(PtpConfig::follow(0).answers_management);
    }

    #[test]
    fn a_followed_leaders_ptp_version_is_shown_once() {
        use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
        use anyway_stream::proto::ptp::PortIdentity;
        let own = PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            port: 1,
        };
        let clock = OrdinaryClock::new(
            ClockConfig::follow_only(0, own),
            anyway_stream::clock::ClockModel::fixed(0, 0),
        );
        let mut status = clock.status();
        status.role = Role::Follower;
        status.follower.state = LockState::Locking;
        status.follower.grandmaster = Some(ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 9]));
        status.leader_minor_version = Some(1);
        assert_eq!(
            ptp_line(&status),
            "PTP locking to 02-00-00-FF-FE-00-00-09 (v2.1, 0 syncs)"
        );
        status.follower.state = LockState::Locked;
        status.leader_minor_version = Some(0);
        let line = ptp_line(&status);
        assert!(
            line.starts_with("PTP locked 02-00-00-FF-FE-00-00-09 (v2.0)  delay"),
            "{line}"
        );
        assert_eq!(line.matches("v2.").count(), 1, "{line}");
        // Its Syncs say that the time is off.
        status.follower.state = LockState::Unsure;
        status.follower.time_error_ns = Some(312_400);
        let line = ptp_line(&status);
        let said = "PTP unsure (its time may be 312 µs off, and by half of what one direction always takes longer) 02-00-00-FF-FE-00-00-09 (v2.0)  delay";
        assert!(line.starts_with(said), "{line}");
        status.follower.state = LockState::Locked;
        // Not known (no Announce read yet): nothing said.
        status.leader_minor_version = None;
        assert!(!ptp_line(&status).contains("v2."));
    }

    #[test]
    fn the_ptp_version_this_machine_sends_is_said() {
        use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
        use anyway_stream::proto::ptp::PortIdentity;
        let own = PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            port: 1,
        };
        // As it starts.
        let sends = ptp_sends_line(1);
        assert!(
            sends.contains("sends version 2.1 (IEEE 1588-2019)"),
            "{sends}"
        );
        assert!(sends.contains("--ptp-minor-version 0"), "{sends}");
        let sends = ptp_sends_line(0);
        assert!(
            sends.contains("sends version 2.0 (IEEE 1588-2008)"),
            "{sends}"
        );
        // While serving: its own version, as a follower shows its leader's.
        for minor in [0, 1] {
            let mut config = ClockConfig::by_quality(0, own, false);
            config.ptp_minor_version = minor;
            let clock = OrdinaryClock::new(config, anyway_stream::clock::ClockModel::fixed(0, 0));
            let mut status = clock.status();
            status.role = Role::Leader;
            let line = ptp_line(&status);
            assert!(
                line.starts_with("PTP grandmaster (this machine) "),
                "{line}"
            );
            assert!(line.ends_with(&format!(" (v2.{minor})")), "{line}");
        }
    }

    #[test]
    fn each_reason_not_to_serve_is_said() {
        let said = |why| why_not_serving(why, LinkKind::Wired);
        assert_eq!(said(NotServing::FollowOnly), "--no-serve given");
        assert!(said(NotServing::Wireless).contains("Wi-Fi"));
        assert!(said(NotServing::IdentityClash).contains("--clock-id"));
        assert!(said(NotServing::HeardBetterClock).contains("better clock"));
        // Which kind was found, and why it does not count as wired.
        let unknown = why_not_serving(NotServing::UnknownLink, LinkKind::Unknown);
        assert!(unknown.contains("not known to be wired"), "{unknown}");
        assert!(unknown.contains("tunnel"), "{unknown}");
        let absent = why_not_serving(NotServing::UnknownLink, LinkKind::Absent);
        assert!(absent.contains("no interface holds"), "{absent}");
    }

    #[test]
    fn ravenna_sessions_are_counted_by_name_and_device() {
        let mut held = Vec::new();
        // Two streams of one session count once; a new version of it too.
        count_ravenna(&mut held, listed("Mix", 1), true);
        count_ravenna(&mut held, listed("Mix", 1), true);
        assert_eq!(held.len(), 1);
        // The same name from another device is another session.
        count_ravenna(&mut held, listed("Mix", 2), true);
        assert_eq!(held.len(), 2);
        // One withdrawing leaves the other.
        count_ravenna(&mut held, listed("Mix", 1), false);
        assert_eq!(held, [listed("Mix", 2)]);
        // A withdrawal of one never counted changes nothing.
        count_ravenna(&mut held, listed("Other", 2), false);
        assert_eq!(held.len(), 1);
        count_ravenna(&mut held, listed("Mix", 2), false);
        assert!(held.is_empty());
    }

    #[test]
    fn sap_sessions_are_not_counted_as_ravenna() {
        let mut held = Vec::new();
        let sap = SessionKey::Sap {
            origin: "192.0.2.1".parse().unwrap(),
            session_id: 7,
        };
        count_ravenna(&mut held, sap, true);
        assert!(held.is_empty());
    }

    #[test]
    fn a_send_that_is_failing_says_so_and_one_that_is_not_is_as_before() {
        // Packets held while the interface was away are not failures.
        assert_eq!(refused(5, 5), 0);
        assert_eq!(refused(7, 5), 2);
        assert_eq!(refused(0, 5), 0);
        // Held calls (resynced) never count as failed, so a real failure
        // stays: 2 refused beside 3 held while away.
        assert_eq!(refused(2 + 3, 3), 2);
        assert_eq!(away_status(0), "");
        assert_eq!(
            away_status(3),
            " | 3 packets held while the interface was away"
        );
        assert_eq!(failed_status(refused(5, 5)), "");
        assert_eq!(failed_status(0), "");
        assert_eq!(failed_status(3), " | 3 packets failed to send");
        assert_eq!(failed_status(1), " | 1 packet failed to send");
        assert_eq!(failed_summary(100, 0), None);
        assert_eq!(
            failed_summary(100, 1).as_deref(),
            Some("1 packet failed to send.")
        );
        assert_eq!(
            failed_summary(0, 1).as_deref(),
            Some("The 1 packet failed to send.")
        );
        assert_eq!(
            failed_summary(100, 4).as_deref(),
            Some("4 packets failed to send.")
        );
        assert_eq!(
            failed_summary(0, 4).as_deref(),
            Some("All 4 packets failed to send.")
        );
    }

    #[test]
    fn a_send_fails_as_a_command_only_when_every_packet_failed() {
        assert!(send_failed_entirely(0, 1));
        assert!(!send_failed_entirely(0, 0));
        assert!(!send_failed_entirely(5, 1));
        assert!(!send_failed_entirely(5, 0));
    }

    #[test]
    fn a_change_of_health_is_said_once() {
        let failing = |error: &str| Health::Failing {
            error: error.to_string(),
        };
        let mut told = Health::Running;
        assert_eq!(health_change(&mut told, Health::Running), None);
        let line = health_change(&mut told, failing("network is down")).unwrap();
        assert!(line.contains("failing: network is down"), "{line}");
        let mut dotted = Health::Running;
        let line = health_change(&mut dotted, failing("the link is down.")).unwrap();
        assert_eq!(
            line,
            "Reading from the network is failing: the link is down."
        );
        // Not again while it stays failing, even as the error changes.
        assert_eq!(health_change(&mut told, failing("network is down")), None);
        assert_eq!(health_change(&mut told, failing("no route")), None);
        let line = health_change(&mut told, Health::Running).unwrap();
        assert!(line.contains("works again"), "{line}");
        assert_eq!(health_change(&mut told, Health::Running), None);
        // And it can fail again.
        assert!(health_change(&mut told, failing("x")).is_some());
    }

    #[test]
    fn a_stream_retimed_mid_session_is_read_as_if_it_had_started_so() {
        let frames = |ms: f64| (ms * 48.0).round() as u32;
        // To arrival: the stream allowance for a card, the recording one
        // otherwise; back to PTP: the network allowance; a given offset
        // stays.
        assert_eq!(
            retimed_offset(true, true, None, frames),
            frames(STREAM_ALLOWANCE_MS)
        );
        assert_eq!(
            retimed_offset(true, false, None, frames),
            frames(STREAM_RECORD_BEHIND_MS)
        );
        assert_eq!(
            retimed_offset(false, true, None, frames),
            frames(NETWORK_ALLOWANCE_MS)
        );
        assert_eq!(
            retimed_offset(false, false, None, frames),
            frames(NETWORK_ALLOWANCE_MS)
        );
        assert_eq!(retimed_offset(true, true, Some(77), frames), 77);
    }

    #[test]
    fn a_receiving_thread_that_ended_is_said_once_and_stays_ended() {
        let mut told = Health::Running;
        let line = health_change(&mut told, Health::Stopped).unwrap();
        assert!(line.contains("stopped"), "{line}");
        assert_eq!(health_change(&mut told, Health::Stopped), None);
        assert_eq!(health_change(&mut told, Health::Running), None);
        assert_eq!(told, Health::Stopped);
        // A failing session that then ends says that too.
        let mut told = Health::Failing {
            error: "x".to_string(),
        };
        assert!(health_change(&mut told, Health::Stopped).is_some());
    }

    #[test]
    fn an_input_device_error_is_printed_as_it_always_was() {
        assert_eq!(
            input_error_line(&"the device was unplugged"),
            "audio device: the device was unplugged"
        );
    }

    #[test]
    fn an_input_sends_its_channels_in_order_and_a_mono_one_on_every_channel() {
        assert_eq!(input_pick(2, 2), [0, 1]);
        assert_eq!(input_pick(2, 8), [0, 1]);
        assert_eq!(input_pick(4, 1), [0, 0, 0, 0]);
        // Channels the device lacks take its first, as they always have.
        assert_eq!(input_pick(4, 2), [0, 1, 0, 0]);
    }

    #[test]
    fn the_tool_keeps_its_words_for_why_the_stream_clock_is_used() {
        assert_eq!(why_words(&Why::Asked), "--stream-clock");
        assert_eq!(why_words(&Why::NoPtpNamed), "the stream names no PTP clock");
        assert_eq!(why_words(&Why::NoLock), "no PTP lock in 15 s");
        assert_eq!(
            why_words(&Why::NoisyLock {
                jitter_ns: 1_500_000.0
            }),
            "the PTP lock is too noisy (jitter 1.5 ms)"
        );
    }

    #[test]
    fn a_recording_cards_delay_grows_to_cover_late_packets_and_never_shrinks() {
        let (spare, ceiling) = (240, 24_000);
        // Covered: nothing to do, however close.
        assert_eq!(raised_delay(2_880, 0, spare, ceiling), None);
        assert_eq!(raised_delay(2_880, 2_880, spare, ceiling), None);
        // Outrun: move to what was seen, with room.
        assert_eq!(raised_delay(2_880, 4_900, spare, ceiling), Some(5_140));
        // Lateness that falls again does not bring the delay back down.
        assert_eq!(raised_delay(5_140, 300, spare, ceiling), None);
        // And there is a limit.
        assert_eq!(raised_delay(5_140, 90_000, spare, ceiling), Some(24_000));
        assert_eq!(raised_delay(24_000, 90_000, spare, ceiling), None);
    }

    /// Feeds a second-by-second packet count and collects what is said.
    fn said(quiet: &mut Quiet, seconds: &[u64]) -> Vec<String> {
        seconds
            .iter()
            .filter_map(|&n| quiet.second(n, false))
            .collect()
    }

    #[test]
    fn a_stream_that_stops_is_reported_once_with_how_long_it_ran() {
        let mut quiet = Quiet::default();
        let mut seconds = vec![1000; 70];
        seconds.extend([0; 4]);
        assert!(said(&mut quiet, &seconds).is_empty());
        // The fifth quiet second in a row.
        let lines = said(&mut quiet, &[0]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("No packets for 5 s"), "{}", lines[0]);
        assert!(lines[0].contains("after 70 s"), "{}", lines[0]);
        // A stream that dies about a minute in is the mark of a firewall
        // that drops IGMP: say so, and what to do.
        assert!(lines[0].contains("IGMP"), "{}", lines[0]);
        assert!(lines[0].contains("--add-protocol=igmp"), "{}", lines[0]);
        // And not again while it stays quiet.
        assert!(said(&mut quiet, &[0; 600]).is_empty());
    }

    #[test]
    fn a_stream_that_ran_well_for_long_or_has_its_interface_away_is_not_blamed_on_igmp() {
        // 76 s of good reception, then the sender went off.
        let mut quiet = Quiet::default();
        let mut seconds = vec![1000; 76];
        seconds.extend([0; 5]);
        let lines = said(&mut quiet, &seconds);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("after 76 s"), "{}", lines[0]);
        assert!(lines[0].contains("sender stopped"), "{}", lines[0]);
        assert!(!lines[0].contains("IGMP"), "{}", lines[0]);
        // A minute in, but the interface is away.
        let mut quiet = Quiet::default();
        for _ in 0..66 {
            quiet.second(1000, false);
        }
        let mut line = None;
        for _ in 0..5 {
            line = quiet.second(0, true).or(line);
        }
        let line = line.unwrap();
        assert!(
            line.contains("interface is away") && !line.contains("IGMP"),
            "{line}"
        );
    }

    #[test]
    fn the_link_offset_is_advised_only_when_settled_and_held_for_a_few_seconds() {
        let mut advice = OffsetAdvice::default();
        // A stream running well, with one outlier second: no advice.
        for _ in 0..10 {
            assert!(!advice.second(1000, 0, true, false));
        }
        assert!(!advice.second(1000, 0, true, true));
        assert!(!advice.second(1000, 0, true, false));
        // A need that holds in 3 of the last 5 seconds (not in a row):
        // advice. The one outlier above is one of them.
        assert!(!advice.second(1000, 0, true, true));
        assert!(advice.second(1000, 0, true, true));
        // The stream stops and returns (and the sender restarts): the
        // readings of the first seconds are not advised on, however high.
        assert!(!advice.second(0, 0, true, true));
        for _ in 0..=OffsetAdvice::SETTLE_S {
            assert!(!advice.second(1000, 1, true, true));
        }
        assert!(!advice.second(1000, 1, true, true));
        assert!(!advice.second(1000, 1, true, false));
        assert!(!advice.second(1000, 1, true, true));
        assert!(advice.second(1000, 1, true, true));
        // A stream clock that has not settled holds it back too.
        assert!(!advice.second(1000, 1, false, true));
        assert!(!advice.second(1000, 1, true, true));
    }

    #[test]
    fn high_jitter_on_a_wired_link_is_said_once_after_it_has_held() {
        let mut hint = JitterHint::default();
        let high = Some(15_000.0);
        for _ in 0..JITTER_HINT_AFTER_S - 1 {
            assert!(hint.second(high, LinkKind::Wired, true).is_none());
        }
        let line = hint.second(high, LinkKind::Wired, true).unwrap();
        assert!(
            line.contains("switch") && line.contains("AES67") && line.contains("adapter"),
            "{line}"
        );
        assert!(line.contains("docs/TROUBLESHOOTING.md"), "{line}");
        // Once per run.
        assert!(hint.second(high, LinkKind::Wired, true).is_none());
        // A dip below the threshold restarts the count; Wi-Fi and an
        // unlocked clock never count.
        let mut hint = JitterHint::default();
        for _ in 0..JITTER_HINT_AFTER_S - 1 {
            hint.second(high, LinkKind::Wired, true);
        }
        assert!(hint.second(Some(3_000.0), LinkKind::Wired, true).is_none());
        assert!(hint.second(high, LinkKind::Wired, true).is_none());
        // Never off Linux.
        let mut hint = JitterHint::default();
        for _ in 0..JITTER_HINT_AFTER_S * 2 {
            assert!(hint.second(high, LinkKind::Wired, false).is_none());
        }
        let mut hint = JitterHint::default();
        for _ in 0..JITTER_HINT_AFTER_S * 2 {
            assert!(hint.second(high, LinkKind::Wireless, true).is_none());
            assert!(hint.second(None, LinkKind::Wired, true).is_none());
        }
    }

    #[test]
    fn a_stream_never_received_is_not_said_to_have_stopped_and_a_return_counts_its_second() {
        let mut quiet = Quiet::default();
        let line = (0..5).filter_map(|_| quiet.second(0, true)).next().unwrap();
        assert!(line.contains("No packets have arrived"), "{line}");
        assert!(!line.contains("after 0 s"), "{line}");
        let mut quiet = Quiet::default();
        let mut seconds = vec![1000; 10];
        seconds.extend([0; 5]);
        said(&mut quiet, &seconds);
        said(&mut quiet, &[1000; 5]);
        let line = said(&mut quiet, &[0; 5]).remove(0);
        assert!(line.contains("after 5 s"), "{line}");
    }

    #[test]
    fn a_stream_that_comes_back_is_reported_and_can_stop_again() {
        let mut quiet = Quiet::default();
        let mut seconds = vec![1000; 10];
        seconds.extend([0; 8]);
        assert_eq!(said(&mut quiet, &seconds).len(), 1);
        let lines = said(&mut quiet, &[998]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("arriving again"), "{}", lines[0]);
        assert!(said(&mut quiet, &[1000; 30]).is_empty());
        assert_eq!(said(&mut quiet, &[0; 5]).len(), 1);
    }

    #[test]
    fn a_short_pause_or_a_thin_second_is_not_reported() {
        let mut quiet = Quiet::default();
        let seconds = [1000, 0, 0, 0, 0, 1000, 3, 0, 0, 1000];
        assert!(said(&mut quiet, &seconds).is_empty());
    }

    #[test]
    fn a_stream_that_never_arrives_is_reported_differently() {
        let mut quiet = Quiet::default();
        let lines = said(&mut quiet, &[0; 5]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("No packets have arrived"), "{}", lines[0]);
        assert!(!lines[0].contains("after"), "{}", lines[0]);
    }

    #[test]
    fn a_resync_says_which_rule_made_it() {
        use anyway_stream::playout::ResyncRule;
        assert_eq!(resync_line(1, None, None), None);
        let line = resync_line(1, Some((ResyncRule::Step, 2.5)), None).unwrap();
        assert_eq!(
            line,
            "Playback resynced: the last because the read position was +2.500 ms from where \
             the clock says, beyond 2 ms for 3 blocks in a row."
        );
        let line = resync_line(3, Some((ResyncRule::Jump, -80.0)), None).unwrap();
        assert!(line.starts_with("Playback resynced 3 times since the last line"));
        assert!(line.contains("-80.000 ms") && line.contains("beyond 50 ms at once"));
        let line = resync_line(1, Some((ResyncRule::Asked, 0.0)), None).unwrap();
        assert!(line.contains("re-anchored"));
        // With what the callback and the clock did.
        let line = resync_line(
            1,
            Some((ResyncRule::Jump, 80.0)),
            Some("ahead 10.667 ms; callback +0.000 ms against its frames; clock model unchanged"),
        )
        .unwrap();
        assert!(
            line.ends_with(
                "beyond 50 ms at once (ahead 10.667 ms; callback +0.000 ms against its frames; \
                 clock model unchanged)."
            ),
            "{line}"
        );
    }

    #[test]
    fn an_interface_line_names_its_link_in_one_word() {
        let address = Ipv4Addr::new(192, 0, 2, 10);
        let line = |kind| interface_line("eth0", address, kind);
        assert_eq!(line(net::LinkKind::Wired), "eth0  192.0.2.10  wired");
        assert_eq!(line(net::LinkKind::Wireless), "eth0  192.0.2.10  wifi");
        assert_eq!(line(net::LinkKind::Unknown), "eth0  192.0.2.10  unknown");
        assert_eq!(line(net::LinkKind::Absent), "eth0  192.0.2.10  unknown");
    }

    #[test]
    fn the_interface_flag_is_taken_before_or_after_the_subcommand() {
        let want = Some(InterfaceArg::Address(Ipv4Addr::new(192, 0, 2, 10)));
        let before = Cli::try_parse_from(["anyway", "--interface", "192.0.2.10", "discover"]);
        let after = Cli::try_parse_from(["anyway", "discover", "--interface", "192.0.2.10"]);
        assert_eq!(before.expect("before the subcommand").interface, want);
        assert_eq!(after.expect("after the subcommand").interface, want);
    }

    #[test]
    fn an_interface_is_given_by_address_or_by_name() {
        let of = |text: &str| text.parse::<InterfaceArg>();
        for name in ["eth0", "enp1s0", "end0", "br-lan", "eth0.10"] {
            assert_eq!(of(name), Ok(InterfaceArg::Name(name.into())));
        }
        for bad in ["192.0.2", "192.0.2.300", "", "2001:db8::1", "a/b"] {
            assert!(of(bad).is_err(), "{bad}");
        }
        let nowhere = InterfaceArg::Name("nowhere0".into()).address();
        assert!(nowhere.unwrap_err().to_string().contains("nowhere0"));
    }

    #[test]
    fn ptp_audio_settles_the_clocks_options_itself() {
        let refused = |given: &[&str]| {
            let all = ["anyway", "ptp", "audio"].iter().chain(given);
            let cli = Cli::try_parse_from(all).expect("known options");
            ptp_audio_flags_refused(&cli)
        };
        assert_eq!(
            refused(&["on", "--yes", "--interface", "eth0", "--domain", "3"]),
            None
        );
        assert_eq!(refused(&["run", "--interface", "eth0"]), None);
        for (given, word) in [
            (&["--grandmaster"][..], "only follows"),
            (&["--ptp-unicast-leader", "192.0.2.1"], "by its address"),
            (&["--ptp-hardware-timestamps", "off"], "no other"),
            (&["on", "--ptp-sync-interval", "0"], "no other"),
        ] {
            let why = refused(given).unwrap_or_else(|| panic!("{given:?}"));
            assert!(why.contains(word), "{why}");
        }
    }

    #[test]
    fn send_takes_the_rates_encodings_and_packet_times_it_sends() {
        let format = send_format;
        // The default, as before.
        assert_eq!(
            format(48_000, "L24", 1000, 2),
            Ok(SendFormat {
                rate: 48_000,
                encoding: Encoding::L24,
                frames: 48
            })
        );
        assert_eq!(format(44_100, "l16", 1000, 2).unwrap().frames, 48);
        assert_eq!(format(96_000, "L24", 125, 8).unwrap().frames, 12);
        assert_eq!(format(48_000, "L24", 125, 64).unwrap().frames, 6);
        assert_eq!(format(192_000, "L16", 333, 2).unwrap().frames, 64);
        // Refused, saying why.
        assert!(format(32_000, "L24", 1000, 2)
            .unwrap_err()
            .contains("--rate 32000"));
        assert!(format(48_000, "L24", 500, 2)
            .unwrap_err()
            .contains("--packet-time 500"));
        assert!(format(48_000, "L32", 1000, 2).unwrap_err().contains("L32"));
        assert!(format(96_000, "L24", 1000, 8)
            .unwrap_err()
            .contains("2304 bytes"));
        assert!(format(48_000, "L24", 1000, 9)
            .unwrap_err()
            .contains("1 to 8"));
        assert!(format(48_000, "L24", 125, 81)
            .unwrap_err()
            .contains("1458 bytes"));
        // The flags parse, and their defaults are the old stream's.
        let cli = Cli::try_parse_from([
            "anyway",
            "send",
            "--rate",
            "96000",
            "--encoding",
            "L16",
            "--packet-time",
            "250",
        ])
        .unwrap();
        let Command::Send {
            rate,
            encoding,
            packet_time,
            ..
        } = cli.command
        else {
            panic!("not send");
        };
        assert_eq!((rate, encoding.as_str(), packet_time), (96_000, "L16", 250));
        let Command::Send {
            rate,
            encoding,
            packet_time,
            ..
        } = Cli::try_parse_from(["anyway", "send"]).unwrap().command
        else {
            panic!("not send");
        };
        assert_eq!(
            (rate, encoding.as_str(), packet_time),
            (48_000, "L24", 1000)
        );
        // L20 and F32 (Anyway Stream's float) are taken, in either case and by
        // F32's SDP name; others are not.
        for (name, encoding) in [
            ("L20", Encoding::L20),
            ("l20", Encoding::L20),
            ("F32", Encoding::F32),
            ("f32", Encoding::F32),
            ("x.anyway-F32", Encoding::F32),
        ] {
            assert_eq!(cli_encoding(name), Some(encoding), "{name}");
        }
        assert_eq!(cli_encoding("AM824"), Some(Encoding::Am824));
        assert_eq!(cli_encoding("am824"), Some(Encoding::Am824));
        // AM824: whole AES3 signals, up to 6 subframes at 48 kHz in 1 ms
        // (the card paths' rule), 1 ms or 125 µs only.
        assert_eq!(
            send_format(48_000, "AM824", 1000, 6).unwrap().encoding,
            Encoding::Am824
        );
        assert!(send_format(48_000, "AM824", 1000, 8)
            .unwrap_err()
            .contains("1536 bytes"));
        assert!(send_format(48_000, "AM824", 1000, 3)
            .unwrap_err()
            .contains("odd"));
        assert!(send_format(48_000, "AM824", 250, 2)
            .unwrap_err()
            .contains("125 µs"));
        assert!(send_format(192_000, "AM824", 1000, 2)
            .unwrap_err()
            .contains("192000 Hz"));
        assert_eq!(
            format(48_000, "F32", 1000, 7).unwrap().encoding,
            Encoding::F32
        );
        assert_eq!(
            format(48_000, "L20", 1000, 8).unwrap().encoding,
            Encoding::L20
        );
        // Eight float channels in 1 ms packets are 1,536 bytes: refused.
        let refused = format(48_000, "F32", 1000, 8).unwrap_err();
        assert!(refused.contains("1536 bytes"), "{refused}");
        // A card or an input: float up to 7 channels at 48 kHz in 1 ms.
        assert!(send_format(48_000, "F32", 1000, 7).is_ok());
        for name in [
            "L20",
            "F32",
            "l20",
            "f32",
            "x.anyway-F32",
            "x.paradiso-F32",
            "AM824",
            "am824",
        ] {
            let cli = Cli::try_parse_from(["anyway", "send", "--encoding", name]).unwrap();
            let Command::Send { encoding, .. } = cli.command else {
                panic!("not send");
            };
            assert_eq!(encoding, name);
        }
        assert!(Cli::try_parse_from(["anyway", "send", "--encoding", "L32"]).is_err());
        // The payload type: 96 to 127, or none (the encoding's own).
        let pt = |args: &[&str]| {
            let mut all = vec!["anyway", "send"];
            all.extend_from_slice(args);
            Cli::try_parse_from(all).map(|cli| match cli.command {
                Command::Send { payload_type, .. } => payload_type,
                _ => panic!("not send"),
            })
        };
        assert_eq!(pt(&[]).unwrap(), None);
        assert_eq!(pt(&["--payload-type", "96"]).unwrap(), Some(96));
        assert_eq!(pt(&["--payload-type", "127"]).unwrap(), Some(127));
        for bad in ["95", "128", "0", "300"] {
            assert!(pt(&["--payload-type", bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_recording_follows_the_stream_unless_told() {
        use wav::WavFormat::{Pcm24, F32};
        assert_eq!(record_format(None, Encoding::F32), F32);
        assert_eq!(record_format(None, Encoding::L24), Pcm24);
        assert_eq!(record_format(None, Encoding::L20), Pcm24);
        assert_eq!(record_format(Some("pcm24"), Encoding::F32), Pcm24);
        assert_eq!(record_format(Some("f32"), Encoding::L16), F32);
        let parsed = |args: &[&str]| {
            let mut all = vec!["anyway", "receive", "x"];
            all.extend_from_slice(args);
            Cli::try_parse_from(all).map(|cli| match cli.command {
                Command::Receive { record_format, .. } => record_format,
                _ => panic!("not receive"),
            })
        };
        assert_eq!(parsed(&["--wav", "a.wav"]).unwrap(), None);
        assert_eq!(
            parsed(&["--wav", "a.wav", "--record-format", "f32"]).unwrap(),
            Some("f32".to_string())
        );
        assert!(parsed(&["--record-format", "f32"]).is_err(), "needs --wav");
        assert!(parsed(&["--wav", "a.wav", "--record-format", "f64"]).is_err());
    }

    #[test]
    fn encodings_outside_aes67_are_said_and_labelled() {
        assert_eq!(encoding_note(Encoding::L24), None);
        assert_eq!(encoding_note(Encoding::L16), None);
        let f32 = encoding_note(Encoding::F32).unwrap();
        assert!(
            f32.contains("x.anyway-F32")
                && f32.contains("Anyway Stream to Anyway Stream only")
                && f32.contains("not AES67"),
            "{f32}"
        );
        assert!(encoding_note(Encoding::L20).unwrap().contains("not AES67"));
        let labelled = |encoding, channels| {
            let sdp = format!(
                "v=0\no=- 1 1 IN IP4 192.0.2.1\ns=S\nc=IN IP4 239.69.0.1\n\
                 m=audio 5004 RTP/AVP 96\na=rtpmap:96 {}/48000/{channels}\n",
                Encoding::name(encoding)
            );
            encoding_label(&Sdp::parse(&sdp).unwrap().streams().remove(0))
        };
        assert_eq!(labelled(Encoding::L24, 2), "");
        assert_eq!(labelled(Encoding::F32, 2), "  [F32 (Anyway Stream only)]");
        assert_eq!(labelled(Encoding::L20, 2), "  [L20 (not AES67)]");
        assert_eq!(labelled(Encoding::Am824, 6), "  [AM824 3×AES3]");
        assert_eq!(
            labelled(Encoding::Am824, 3),
            "  [AM824 1×AES3 + 1 unpaired subframe]"
        );
        let am824 = encoding_note(Encoding::Am824).unwrap();
        assert!(
            am824.contains("ST 2110-31 (AES3)") && am824.contains("not AES67"),
            "{am824}"
        );
        assert_eq!(float_status(0, 0), "");
        assert_eq!(
            float_status(3, 1),
            " | float: 3 NaN or infinite samples made +0.0, 1 subnormal made 0.0 of their sign"
        );
        // Discovery: a float stream is labelled after where it is from.
        let sdp = "v=0\no=- 1 1 IN IP4 192.0.2.1\ns=Float\nc=IN IP4 239.69.0.1\n\
                   m=audio 5004 RTP/AVP 122\na=rtpmap:122 x.anyway-F32/48000/2\n";
        let stream = Sdp::parse(sdp).unwrap().streams().remove(0);
        let from = std::net::IpAddr::from(Ipv4Addr::new(192, 0, 2, 1));
        let line = discovery_line(&StreamEvent::Found {
            stream,
            from,
            via: Via::Sap,
            key: SessionKey::Sap {
                origin: from,
                session_id: 1,
            },
        });
        assert!(
            line.starts_with("+ \"Float\"")
                && line.ends_with("from 192.0.2.1  [F32 (Anyway Stream only)]"),
            "{line}"
        );
    }

    /// `receive` for AM824: each AES3 signal's line when it changes (its
    /// state, and each subframe's channel status), a fallback said as a
    /// warning, and the counts on the status line.
    #[test]
    fn am824_signals_are_shown_as_they_change() {
        use anyway_stream::receiver::{Receiver, ReceiverConfig};
        use anyway_stream::sender::Packetizer;
        assert_eq!(am824_status(None), "");
        let receiver = Receiver::new(ReceiverConfig::new(121, Encoding::Am824, 3, 48_000, 4096));
        let mut display = Am824Display::new(receiver.status_reader().unwrap());
        let lines = display.changes();
        assert_eq!(
            lines,
            [
                "AES3 1 (channels 1-2): muted: waiting for channel status | subframe 1: no \
                 block yet; subframe 2: no block yet",
                "AES3 2 (channel 3, unpaired): muted: waiting for channel status | no block yet",
            ]
        );
        assert!(display.changes().is_empty(), "said once");
        // With every block start (B) cleared, no block is read: after 576
        // frames the signal plays by fallback, said as a warning.
        let mut receiver =
            Receiver::new(ReceiverConfig::new(121, Encoding::Am824, 2, 48_000, 4096));
        let mut display = Am824Display::new(receiver.status_reader().unwrap());
        display.changes();
        let mut packetizer = Packetizer::new(121, Encoding::Am824, 2, 1, 0);
        let mut packet = Vec::new();
        for n in 0..20u32 {
            let _ = packetizer.packet_at(i64::from(n) * 48, n * 48, &[0.0; 96], &mut packet);
            for word in packet[12..].chunks_mut(4) {
                word[0] &= !0x20;
            }
            receiver
                .push(&packet, i64::from(n) * 1_000_000, None)
                .unwrap();
        }
        assert_eq!(
            display.changes(),
            [
                "warning: AES3 1 (channels 1-2): playing without channel status: no block start \
              seen | subframe 1: no block yet; subframe 2: no block yet"
            ]
        );
        // From the packetizer as it is: both subframes' blocks, audio.
        let mut receiver =
            Receiver::new(ReceiverConfig::new(121, Encoding::Am824, 2, 96_000, 4096));
        let mut display = Am824Display::new(receiver.status_reader().unwrap());
        let status = anyway_stream::am824::ChannelStatus::professional_pcm(96_000).unwrap();
        let mut packetizer =
            Packetizer::new(121, Encoding::Am824, 2, 1, 0).with_channel_status(status);
        for n in 0..20u32 {
            let _ = packetizer.packet_at(i64::from(n) * 48, n * 48, &[0.0; 96], &mut packet);
            receiver
                .push(&packet, i64::from(n) * 1_000_000, None)
                .unwrap();
        }
        display.changes();
        assert!(display.changes().is_empty());
        let counts = receiver.counts();
        let line = am824_status(counts.am824.as_ref());
        assert_eq!(
            line,
            " | AES3: 0 muted, V 0, P 0, misaligned 0 blocks 0 packets, CRC errors 0"
        );
        let reader = receiver.status_reader().unwrap();
        assert_eq!(
            pair_line(
                0,
                2,
                &reader.pair(0),
                reader.read(0).as_ref(),
                reader.read(1).as_ref()
            ),
            "AES3 1 (channels 1-2): playing | subframe 1: professional, audio, 96 kHz, CRC ok; \
             subframe 2: professional, audio, 96 kHz, CRC ok"
        );
    }

    #[test]
    fn a_card_or_an_input_is_sent_at_every_rate_and_packet_time_a_tone_is() {
        // One check for all three: what a tone takes, `--input` and
        // `--card` take, and refuse what it refuses.
        for rate in send_session::SEND_RATES {
            for us in [125, 250, 333, 1000] {
                let format = send_format(rate, "L24", us, 2).unwrap();
                assert_eq!(format.rate, rate);
                assert_eq!(
                    Some(format.frames),
                    send_session::frames_for_packet_time(rate, us)
                );
            }
        }
        // Parsed with --card and --input as with a tone.
        for source in [&["--card"][..], &["--input"], &["--card", "Mine"]] {
            let mut args = vec!["anyway", "send", "--rate", "192000", "--packet-time", "125"];
            args.extend_from_slice(source);
            let Command::Send {
                rate, packet_time, ..
            } = Cli::try_parse_from(args).unwrap().command
            else {
                panic!("not send");
            };
            assert_eq!((rate, packet_time), (192_000, 125));
        }
    }

    #[test]
    fn an_input_says_whether_it_runs_at_the_streams_rate() {
        let native = input_rate_line(96_000, 96_000, true, true);
        assert!(native.contains("runs at the stream's 96000 Hz"), "{native}");
        assert!(native.contains("nothing is converted"), "{native}");
        assert!(native.contains("drift is steered out"), "{native}");
        // A device not known to be hardware is never said to convert
        // nothing: a sound server may.
        let plug_in = input_rate_line(96_000, 96_000, false, true);
        assert!(!plug_in.contains("nothing is converted"), "{plug_in}");
        assert!(plug_in.contains("may convert"), "{plug_in}");
        assert!(plug_in.contains("drift is steered out"), "{plug_in}");
        let converted = input_rate_line(48_000, 96_000, true, true);
        assert!(converted.contains("does not offer 96000 Hz"), "{converted}");
        assert!(converted.contains("resampled"), "{converted}");
        let unlisted = input_rate_line(48_000, 96_000, false, false);
        assert!(unlisted.contains("would not list"), "{unlisted}");
        assert!(unlisted.contains("resampled"), "{unlisted}");
    }

    #[test]
    fn the_second_leg_flags_make_a_second_leg_and_none_makes_none() {
        let here = Ipv4Addr::new(192, 0, 2, 10);
        let there = Ipv4Addr::new(198, 51, 100, 10);
        let group = Ipv4Addr::new(239, 69, 1, 2);
        assert_eq!(secondary_leg(here, None, None, None), None);
        let leg = secondary_leg(here, Some(there), None, None).unwrap();
        assert_eq!(
            (leg.interface, leg.destination, leg.port),
            (there, None, None)
        );
        // A group alone: the second leg from the first's interface.
        let leg = secondary_leg(here, None, Some(group), Some(5006)).unwrap();
        assert_eq!(
            (leg.interface, leg.destination, leg.port),
            (here, Some(group), Some(5006))
        );
        let cli = Cli::try_parse_from([
            "anyway",
            "send",
            "--secondary-interface",
            "198.51.100.10",
            "--secondary-dest",
            "239.69.1.2",
            "--secondary-port",
            "5006",
        ])
        .unwrap();
        let Command::Send {
            secondary_interface,
            secondary_dest,
            secondary_port,
            ..
        } = cli.command
        else {
            panic!("not send");
        };
        assert_eq!(
            (secondary_interface, secondary_dest, secondary_port),
            (Some(there), Some(group), Some(5006))
        );
        // Receive takes the second leg's interface too, and the other
        // flags of a stream sent twice; not its destination.
        let cli = Cli::try_parse_from([
            "anyway",
            "receive",
            "x",
            "--secondary-interface",
            "198.51.100.10",
            "--redundancy-class",
            "b",
        ])
        .unwrap();
        let Command::Receive {
            secondary_interface,
            primary_only,
            redundancy_class,
            ..
        } = cli.command
        else {
            panic!("not receive");
        };
        assert_eq!(
            (secondary_interface, primary_only, redundancy_class.as_str()),
            (Some(there), false, "b")
        );
        let cli = Cli::try_parse_from(["anyway", "receive", "x", "--primary-only"]).unwrap();
        let Command::Receive {
            primary_only,
            redundancy_class,
            ..
        } = cli.command
        else {
            panic!("not receive");
        };
        assert!(primary_only);
        assert_eq!(redundancy_class, "a", "Class A by default");
        for refused in [
            &["--secondary-dest", "239.69.1.2"][..],
            &["--redundancy-class", "c"],
            &["--primary-only", "--secondary-interface", "198.51.100.10"],
        ] {
            assert!(
                Cli::try_parse_from([&["anyway", "receive", "x"][..], refused].concat()).is_err(),
                "{refused:?}"
            );
        }
    }

    /// SMPTE ST 2110-30 clause 6.2.2 and ST 2110-10 clauses 8.2 and 8.7:
    /// `--channel-order`, `--timestamp-mode` and `--name-grandmaster`, and
    /// what they put in the description's parameters.
    #[test]
    fn send_declares_a_channel_order_and_the_timestamp_mode_when_asked() {
        let parsed = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["anyway", "send"], args].concat()).unwrap();
            let Command::Send {
                channel_order,
                timestamp_mode,
                name_grandmaster,
                ..
            } = cli.command
            else {
                panic!("not send");
            };
            Describing {
                keep_alive: receiver_watch::KeepAliveArg::Stop,
                channel_order,
                timestamp_mode,
                name_grandmaster,
                serving: None,
            }
        };
        let format = |rate, frames| SendFormat {
            rate,
            encoding: Encoding::L24,
            frames,
        };
        // By default: nothing written, the grandmaster's form chosen by
        // traceability.
        let tone = Source::Tone {
            frequency: 1000.0,
            level_db: -20.0,
        };
        let plain = parsed(&[]);
        assert!(plain
            .parameters(format(48_000, 48), &tone)
            .unwrap()
            .is_empty());
        assert!(!plain.name_grandmaster);

        let asked = parsed(&[
            "--channel-order",
            "51,ST",
            "--timestamp-mode",
            "--name-grandmaster",
        ]);
        assert!(asked.name_grandmaster);
        let parameters = asked.parameters(format(48_000, 48), &tone).unwrap();
        assert_eq!(
            parameters.to_string(),
            "channel-order=SMPTE2110.(51,ST); TSMODE=NEW; TSDELAY=1000"
        );
        // For a tone TSDELAY is the packet time, rounded up to whole µs.
        let delay =
            |format, source: &Source| asked.parameters(format, source).unwrap().timestamp_delay_us;
        assert_eq!(delay(format(48_000, 6), &tone), Some(125));
        assert_eq!(delay(format(44_100, 48), &tone), Some(1089));
        // Captured: the capture delay too (ST 2110-10 clause 7.8), as the
        // capture source holds it back, in frames of the stream.
        let input = |delay_ms| Source::Input {
            device: None,
            delay_ms,
        };
        assert_eq!(
            delay(format(48_000, 48), &input(DEFAULT_CAPTURE_DELAY_MS)),
            Some(1000 + (DEFAULT_CAPTURE_DELAY_MS * 1000.0).round() as u32)
        );
        assert_eq!(delay(format(48_000, 6), &input(25.0)), Some(25_125));
        // 2.5 ms at 44.1 kHz: 110 frames (110.25 rounded), with 44 of the
        // packet, 154 frames: 3,492.06 µs, rounded up.
        assert_eq!(delay(format(44_100, 44), &input(2.5)), Some(3493));
        // From a card the delay is not known: refused, as the CLI says.
        let card = Source::Card(CardAsk {
            name: "Anyway".into(),
            cycle_ms: 5,
            mismatch: RateMismatch::Keep,
            force_shared: false,
        });
        let error = asked.parameters(format(48_000, 48), &card).unwrap_err();
        assert!(error.contains("--card"), "{error}");
        // Without --timestamp-mode a card is fine.
        assert!(parsed(&["--channel-order", "51,ST"])
            .parameters(format(48_000, 48), &card)
            .is_ok());
        // The convention may be written out; a symbol not in Table 1 is
        // refused at parse.
        let written = parsed(&["--channel-order", "SMPTE2110.(M,M)"]);
        assert_eq!(written.channel_order.unwrap().channels(), 2);
        let error = Cli::try_parse_from(["anyway", "send", "--channel-order", "ST,5.1"])
            .err()
            .expect("refused")
            .to_string();
        assert!(error.contains("Table 1"), "{error}");
    }

    #[test]
    fn the_description_is_written_where_sdp_out_says() {
        let cli = Cli::try_parse_from(["anyway", "send", "--sdp-out", "-"]).unwrap();
        let Command::Send { sdp_out, .. } = cli.command else {
            panic!("not send");
        };
        assert_eq!(sdp_out.as_deref(), Some(std::path::Path::new("-")));
        let Command::Send { sdp_out, .. } =
            Cli::try_parse_from(["anyway", "send"]).unwrap().command
        else {
            panic!("not send");
        };
        assert_eq!(sdp_out, None);

        // What is written is the session's own description, whole: here
        // a stream to a unicast address (loopback, free-running, nothing
        // sent), whose `c=` line has no time to live.
        let mut config = SendConfig::new("sdp out", 2);
        config.destination = Some(Ipv4Addr::LOCALHOST);
        let session = SendSession::open(
            Ipv4Addr::LOCALHOST,
            config,
            None,
            ClockModel::fixed(local_now_ns(), net::system_tai_ns()),
        )
        .unwrap();
        let description = session.description();
        assert!(
            description.contains("c=IN IP4 127.0.0.1\r\n"),
            "{description}"
        );
        let dir = test_dir("sdp-out");
        let path = dir.join("stream.sdp");
        write_description(&path, description).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), description);
        let mut read = Sdp::parse(&std::fs::read_to_string(&path).unwrap())
            .unwrap()
            .streams()
            .remove(0);
        // No time to live written, so none read: the rest is the stream.
        read.ttl = session.stream().ttl;
        assert_eq!(&read, session.stream());
        assert_eq!(read.destination, Ipv4Addr::LOCALHOST);
        // Again over it for a new version: replaced whole.
        let newer = description.replace("s=sdp out", "s=sdp out 2");
        write_description(&path, &newer).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory of its own for a test, under the system's temporary
    /// directory.
    fn test_dir(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("anyway-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The file is replaced by a rename, never written in place: a reader
    /// reading it over and over while it is rewritten with a long text and
    /// a short one in turn sees one or the other whole, every time. The
    /// file is 0644, and no temporary file is left.
    #[test]
    fn a_reader_never_sees_part_of_the_description() {
        let dir = test_dir("sdp-atomic");
        let path = dir.join("stream.sdp");
        let long = "v=0\r\n".repeat(4000);
        let short = "v=0\r\ns=short\r\n".to_string();
        write_description(&path, &short).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let (path, stop) = (path.clone(), stop.clone());
            let (long, short) = (long.clone(), short.clone());
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(
                        text == long || text == short,
                        "a partial description: {} bytes",
                        text.len()
                    );
                    reads += 1;
                }
                reads
            })
        };
        for n in 0..300 {
            write_description(&path, if n % 2 == 0 { &long } else { &short }).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let reads = reader.join().expect("no partial description read");
        assert!(reads > 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o644);
        }
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["stream.sdp"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A symbolic link planted at the temporary file's name is neither
    /// followed nor removed: its target is untouched, another name is
    /// used, and the description is written.
    #[cfg(unix)]
    #[test]
    fn a_link_planted_at_the_temporary_name_is_not_followed() {
        let dir = test_dir("sdp-link");
        let path = dir.join("stream.sdp");
        let target = dir.join("precious");
        std::fs::write(&target, "keep me").unwrap();
        let planted = dir.join(format!(".stream.sdp.{:016x}.tmp", 7));
        std::os::unix::fs::symlink(&target, &planted).unwrap();
        let mut suffixes = [7u64, 8].into_iter();
        write_description_file(&path, "v=0\r\n", || suffixes.next().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
        assert!(std::fs::symlink_metadata(&planted)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v=0\r\n");
        assert!(!std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        // Every name taken: refused after the tries, the target untouched.
        let mut same = || 7u64;
        let error = write_description_file(&path, "v=1\r\n", &mut same).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v=0\r\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sending thread's writer: texts offered faster than they are
    /// written leave the newest in the file once it finishes; nothing
    /// offered, nothing written.
    #[test]
    fn the_description_writer_writes_the_newest_text() {
        let dir = test_dir("sdp-writer");
        let path = dir.join("stream.sdp");
        let mut writer = DescriptionWriter::start(path.clone()).unwrap();
        writer.finish();
        assert!(!path.exists());
        let mut writer = DescriptionWriter::start(path.clone()).unwrap();
        let texts: Vec<String> = (0..1000).map(|n| format!("v=0\r\no=- 1 {n}\r\n")).collect();
        for text in &texts {
            writer.offer(text);
            while writer.owed() {
                writer.offer(text);
            }
        }
        writer.finish();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), texts[999]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With `--sdp-out -` standard output carries the description only:
    /// the status lines go to standard error. Otherwise they stay on
    /// standard output.
    #[test]
    fn with_the_description_on_standard_output_the_status_goes_to_standard_error() {
        assert!(status_to_stderr(Some(Path::new("-"))));
        assert!(!status_to_stderr(Some(Path::new("stream.sdp"))));
        assert!(!status_to_stderr(None));
    }

    #[test]
    fn stalls_are_counted_in_the_status_line_once_there_are_any() {
        assert_eq!(stalled_status(0, 0, true), "");
        assert_eq!(stalled_status(0, 0, false), "");
        assert_eq!(
            stalled_status(150, 1, true),
            " | 150 packets skipped by stalls of this sender (receivers count them lost)"
        );
        // Keeping the limit: why, and how often.
        assert_eq!(
            stalled_status(73, 12, false),
            " | 73 packets skipped, 12 times this sender was woken too late, to keep AES67 \
             7.5's limit (receivers count them lost)"
        );
        assert!(stalled_status(9, 1, false).contains("1 time this"));
    }

    #[test]
    fn the_status_line_shows_each_leg_of_two_and_nothing_for_one() {
        assert_eq!(legs_status(&[(10, 0, false)]), "");
        assert_eq!(
            legs_status(&[(1000, 0, false), (900, 100, true)]),
            " | legs: primary 1000 sent, 0 failed / secondary 900 sent, 100 failed (away)"
        );
    }

    #[test]
    fn the_link_offset_given_to_receive_is_bounded() {
        assert_eq!(link_offset_ms("1500"), Ok(1500.0));
        assert_eq!(link_offset_ms("0"), Ok(0.0));
        assert!(link_offset_ms("2001").unwrap_err().contains("0 to 2000"));
        assert!(link_offset_ms("-1").is_err());
        assert!(link_offset_ms("soon").is_err());
        assert!(
            Cli::try_parse_from(["anyway", "receive", "x", "--link-offset-ms", "5000"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["anyway", "receive", "x", "--link-offset-ms", "1500"]).is_ok()
        );
    }

    #[test]
    fn receive_accepts_the_wifi_options() {
        let cli = Cli::try_parse_from(["anyway", "receive", "x", "--stream-clock", "--hold-delay"]);
        match cli.map(|cli| cli.command) {
            Ok(Command::Receive {
                stream_clock,
                hold_delay,
                ..
            }) => assert!(stream_clock && hold_delay),
            _ => panic!("not parsed as receive"),
        }
        let cli = Cli::try_parse_from(["anyway", "receive", "x"]);
        match cli.map(|cli| cli.command) {
            Ok(Command::Receive {
                stream_clock,
                hold_delay,
                ..
            }) => assert!(!stream_clock && !hold_delay),
            _ => panic!("not parsed as receive"),
        }
    }

    /// `--conformance` on the command line: what strict asks of each
    /// command, the old flag's alias, and a departing flag refused.
    #[test]
    fn an_allow_list_of_ptp_sys_is_refused_under_strict() {
        let cli = |list: &[&str]| {
            let mut args = vec!["anyway", "ptp", "sys"];
            args.extend(list);
            Cli::try_parse_from(args).unwrap()
        };
        let none = conformance_flags(&cli(&[]));
        assert!(none.ptp_sys && !none.allow_list);
        let listed = conformance_flags(&cli(&[
            "--ptp-allowed-grandmaster",
            "00-1D-C1-FF-FE-12-34-56",
        ]));
        assert!(listed.allow_list);
        let setting = conformance::setting(Some("strict,ptp.sys-no-management=on"), false).unwrap();
        assert!(conformance::choose(&setting, none, true).is_ok());
        let why = conformance::choose(&setting, listed, true).unwrap_err();
        assert!(why.0.contains("ptp.leader-allow-list=on"), "{why}");
    }

    /// Every `--conformance` that the statements, their facts and the
    /// documents tell a reader to give is taken by this command and does
    /// what it says: its own parser, then the setting as each run resolves
    /// it, for each command that sends, receives or runs PTP. Files are
    /// found by their directory, so a new one is tried with no change here.
    #[test]
    fn every_conformance_setting_printed_is_taken() {
        use anyway_stream::conformance::{Level, Standard};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = vec![root.join("README.md")];
        let mut dirs = vec![root.join("docs"), root.join("conformance")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "md" || e == "toml") {
                    files.push(path);
                }
            }
        }
        let (mut tried, mut statements) = (0, 0);
        for path in &files {
            let name = path.strip_prefix(&root).unwrap().display().to_string();
            let text = std::fs::read_to_string(path).unwrap();
            for line in printed_command_lines(&text) {
                for whole in as_run(&line) {
                    let choice = taken(&whole)
                        .unwrap_or_else(|why| panic!("{name} prints {line:?}: {whole:?}: {why}"));
                    // Each standard it sets to strict is.
                    for s in Standard::ALL {
                        let asked = line.iter().any(|word| {
                            word.trim_start_matches("--conformance=")
                                .split(',')
                                .any(|item| item == format!("{}=strict", s.key()))
                        });
                        assert!(
                            !asked || choice.resolved.level(s) == Level::Strict,
                            "{name} prints {line:?}: {s} is not strict"
                        );
                    }
                    tried += 1;
                }
            }
            // A statement says how its own standard is made strict, and
            // that is what the setting does, with all it builds on.
            let stem = path.file_stem().unwrap().to_string_lossy();
            let statement = name.starts_with("docs") && name.contains("conformance");
            let Some(standard) = Standard::from_key(&stem).filter(|_| statement) else {
                continue;
            };
            let claim = text
                .lines()
                .find(|l| l.starts_with("- **Under `--conformance "))
                .unwrap_or_else(|| panic!("{name} says nothing of strict"));
            let given = printed_command_lines(claim);
            assert_eq!(given.len(), 1, "{name}: {claim}");
            for whole in as_run(&given[0]) {
                let choice = taken(&whole).unwrap();
                assert_eq!(choice.resolved.level(standard), Level::Strict, "{name}");
                assert_eq!(choice.undercut(), [], "{name}");
            }
            // Given as the statement prints it, it draws no warning: a flag
            // it needs besides is in the same line.
            let ptp = &as_run(&given[0])[0];
            let profile = cli_profile(&{
                let mut cli = Cli::try_parse_from(ptp).unwrap();
                apply_conformance(&mut cli).unwrap();
                cli
            });
            let warned = taken(ptp).unwrap().warnings(Some(profile), false);
            assert!(warned.is_empty(), "{name}: {claim}\nit warns: {warned:?}");
            statements += 1;
        }
        assert!(tried > 4 && statements > 0, "{tried} and {statements}");
    }

    /// Whether this command takes a command line: parsed, the setting
    /// resolved, and the flags it sets taken together. `card` has no strict
    /// AES67 profile yet (`stream.card-profile`), and says so: that refusal
    /// alone is let through.
    fn taken(line: &[String]) -> std::result::Result<conformance::Choice, String> {
        let mut cli = Cli::try_parse_from(line).map_err(|e| e.to_string())?;
        let choice = apply_conformance(&mut cli).map_err(|e| e.to_string())?;
        let profile = cli_profile(&cli);
        let domain = cli.domain.unwrap_or(profile.default_domain());
        match profile_flags_refused(&cli, profile, domain) {
            Some(why) if !(choice.annex_a && why.contains("`card` does not take them")) => Err(why),
            _ => Ok(choice),
        }
    }

    /// The command lines to try for a printed one: itself, or, for a
    /// setting with no command, one for each command that uses it.
    fn as_run(line: &[String]) -> Vec<Vec<String>> {
        if line[0] == "anyway" {
            return vec![line.to_vec()];
        }
        [
            &["ptp"][..],
            &["send"],
            &["send", "--card", "Studio"],
            &["receive", "x"],
            &["card"],
        ]
        .into_iter()
        // `card` takes no PTP profile, and says so.
        .filter(|command| {
            command != &["card"] || !line.iter().any(|word| word.starts_with("--ptp-profile"))
        })
        .map(|command| {
            std::iter::once("anyway")
                .chain(line.iter().map(String::as_str))
                .chain(command.iter().copied())
                .map(str::to_string)
                .collect()
        })
        .collect()
    }

    /// What a Markdown or TOML text prints with a `--conformance`, in code
    /// spans and in fenced blocks, as words: a command line from `anyway`
    /// on, or a setting alone. A placeholder (`<SPEC>`) is none.
    fn printed_command_lines(text: &str) -> Vec<Vec<String>> {
        let mut fenced = false;
        let mut printed: Vec<String> = Vec::new();
        let mut open: Option<String> = None;
        for line in text.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
            } else if fenced {
                // A command may go on after a backslash; a comment is none.
                let line = line.split(" #").next().unwrap_or_default().trim();
                let whole = open.take().unwrap_or_default() + line;
                match whole.strip_suffix('\\') {
                    Some(start) => open = Some(start.to_string()),
                    None => printed.push(whole),
                }
            } else {
                printed.extend(line.split('`').skip(1).step_by(2).map(str::to_string));
            }
        }
        printed
            .iter()
            .map(|p| p.split_whitespace().map(str::to_string).collect())
            .filter_map(|words: Vec<String>| {
                let at = words
                    .iter()
                    .position(|w| w == "--conformance" || w.starts_with("--conformance="))?;
                let spec = match words[at].split_once('=') {
                    Some((_, spec)) => spec,
                    None => words.get(at + 1)?.as_str(),
                };
                if spec.starts_with('<') {
                    return None;
                }
                // `target/release/anyway`, `sudo anyway` and the like.
                let command = words[..at]
                    .iter()
                    .position(|w| w == "anyway" || w.ends_with("/anyway"));
                Some(match command {
                    Some(c) => std::iter::once("anyway".to_string())
                        .chain(words[c + 1..].iter().cloned())
                        .collect(),
                    None => words[at..].to_vec(),
                })
            })
            .collect()
    }

    /// What `--conformance` asks of a stream sent has to reach every place
    /// that opens one, on every system: each function here, or of the card's
    /// bridge, that makes a `SendConfig` or a `SendSpec` sets each of these
    /// fields. Read from the source, as the Mac's are not built elsewhere.
    /// A new setting of a send belongs in the list.
    #[test]
    fn every_send_made_here_has_what_the_setting_asks() {
        const SET: [&str; 2] = ["late_burst", "fragments"];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut made = Vec::new();
        for dir in [
            root.join("src"),
            root.join("../../crates/anyway-card-bridge/src"),
        ] {
            let mut dirs = vec![dir];
            while let Some(dir) = dirs.pop() {
                for entry in std::fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        dirs.push(path);
                    } else if path.extension().is_some_and(|e| e == "rs") {
                        let text = std::fs::read_to_string(&path).unwrap();
                        made.extend(sends_made(&path.display().to_string(), &text));
                    }
                }
            }
        }
        let places: Vec<&str> = made.iter().map(|(place, _)| place.as_str()).collect();
        // `send`, the Mac's `card` and the bridge under it: at least these.
        for known in ["main.rs", "mac_card.rs", "bridge.rs"] {
            assert!(
                places.iter().any(|p| p.contains(known)),
                "{known}: {places:?}"
            );
        }
        for (place, body) in &made {
            for field in SET {
                assert!(
                    body.contains(&format!(".{field} = ")),
                    "{place} makes a send and does not set {field}"
                );
            }
        }
    }

    /// The functions of a source file, before its tests, that make a send:
    /// where, and their text up to the brace that closes them.
    fn sends_made(file: &str, text: &str) -> Vec<(String, String)> {
        let text = text.replace("\r\n", "\n");
        let code = text.split("\nmod tests {").next().unwrap_or_default();
        let lines: Vec<&str> = code.lines().collect();
        let mut out = Vec::new();
        for (at, line) in lines.iter().enumerate() {
            let makes = ["SendConfig::new(", "SendSpec::new("]
                .iter()
                .any(|make| line.contains(make));
            if !makes || line.trim_start().starts_with("//") {
                continue;
            }
            let is_fn = |l: &str| l.trim_start().split(' ').any(|word| word == "fn");
            let start = (0..=at).rev().find(|&k| is_fn(lines[k])).unwrap_or(at);
            let indent = lines[start].len() - lines[start].trim_start().len();
            let close = format!("{}}}", " ".repeat(indent));
            let end = (at..lines.len()).find(|&k| lines[k] == close).unwrap_or(at);
            out.push((format!("{file}:{}", at + 1), lines[start..=end].join("\n")));
        }
        out
    }

    #[test]
    fn printed_command_lines_are_found_wherever_they_are() {
        let text = "Give `--conformance strict`, `--conformance=aes67=strict` or \
                    `--conformance <SPEC>`; --conformance alone is none, nor `--conformance`.\n\
                    ```sh\n\
                    sudo target/release/anyway --conformance ptp=strict ptp  # follow\n\
                    anyway send \\\n  --conformance strict\n\
                    anyway ptp\n\
                    ```\n\
                    note = \"only `anyway --conformance strict ptp`\"\n";
        let lines: Vec<String> = printed_command_lines(text)
            .iter()
            .map(|l| l.join(" "))
            .collect();
        assert_eq!(
            lines,
            [
                "--conformance strict",
                "--conformance=aes67=strict",
                "anyway --conformance ptp=strict ptp",
                "anyway send --conformance strict",
                "anyway --conformance strict ptp",
            ]
        );
        // And what is wrong is refused, or is not what it says.
        for wrong in [
            "--conformance aes76=strict",
            "--conformance=ptp-2008=strict",
        ] {
            let line = printed_command_lines(&format!("`{wrong}`")).remove(0);
            assert!(as_run(&line).iter().all(|l| taken(l).is_err()), "{wrong}");
        }
    }

    #[test]
    fn conformance_strict_sets_what_the_standards_ask() {
        use anyway_stream::ptp_service::Election;
        let applied = |args: &[&str]| {
            let mut cli = Cli::try_parse_from([&["anyway"], args].concat()).unwrap();
            apply_conformance(&mut cli).map(|choice| (cli, choice))
        };
        let (cli, choice) = applied(&["--conformance", "strict", "receive", "x"]).unwrap();
        assert_eq!(choice.election, Election::STANDARD);
        assert_eq!(cli_profile(&cli), PtpProfile::Aes67Defaults);
        let Command::Receive { sync_failure, .. } = &cli.command else {
            panic!()
        };
        assert_eq!(sync_failure.as_deref(), Some("report"));
        let (cli, _) = applied(&["--conformance", "strict", "send"]).unwrap();
        let Command::Send { timestamp_mode, .. } = cli.command else {
            panic!()
        };
        assert!(timestamp_mode);
        // With a card TSMODE cannot be said: residual, in no other list.
        let (cli, choice) =
            applied(&["--conformance", "strict", "send", "--card", "Studio"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Send {
                timestamp_mode: false,
                ..
            }
        ));
        let line = choice.status_line();
        let (active, residual) = line.split_once(" · residual: ").unwrap();
        assert!(residual.contains("st2110-10.tsmode"), "{line}");
        assert!(!active.contains("st2110-10.tsmode"), "{line}");
        // Today's defaults without it.
        let (cli, choice) = applied(&["receive", "x"]).unwrap();
        assert_eq!(choice.election, Election::ANYWAY);
        assert_eq!(cli_profile(&cli), PtpProfile::Aes67Media);
        let Command::Receive { sync_failure, .. } = &cli.command else {
            panic!()
        };
        assert_eq!(sync_failure.as_deref(), Some("retime"));
        // The old flag: the Annex A defaults, this program's election.
        let (cli, choice) = applied(&["--aes67-defaults", "ptp"]).unwrap();
        assert_eq!(cli_profile(&cli), PtpProfile::Aes67Defaults);
        assert_eq!(
            choice.election,
            Election::ANYWAY.with_foreign_window_floor(Some(false))
        );
        // A departing flag: refused, with the override that allows it.
        let refused = applied(&["--conformance", "strict", "--ptp-max-step", "5", "ptp"])
            .err()
            .unwrap();
        let refused = refused.downcast_ref::<conformance::Refused>().unwrap();
        assert!(refused.0.contains("ptp.step-guard=on"), "{refused}");
        assert!(applied(&[
            "--conformance",
            "strict,ptp.step-guard=on",
            "--ptp-max-step",
            "5",
            "ptp"
        ])
        .is_ok());
        let refused = applied(&[
            "--conformance",
            "strict",
            "receive",
            "--sync-failure",
            "retime",
            "x",
        ])
        .err()
        .unwrap();
        assert!(refused.downcast_ref::<conformance::Refused>().is_some());
    }

    /// Strict does not play a stream without the PTP time it names: found
    /// while writing the conformance statement, when strict turned off
    /// only the later fallback (a sync failure), not the one at the start.
    #[test]
    fn strict_does_not_fall_back_to_stream_timing_without_a_lock() {
        for why in [Why::NoLock, Why::NoisyLock { jitter_ns: 9e6 }] {
            let said = fallback_refused(&why, false).expect("refused under strict");
            assert!(said.contains("aes67.sync-fallback=on"), "{said}");
            assert_eq!(fallback_refused(&why, true), None);
        }
        for why in [Why::Asked, Why::NoPtpNamed, Why::SenderMediaClock] {
            assert_eq!(fallback_refused(&why, false), None);
        }
    }

    #[test]
    fn receive_retimes_on_a_sync_failure_unless_asked_only_to_report() {
        let parsed = |args: &[&str]| match Cli::try_parse_from(args).map(|cli| cli.command) {
            Ok(Command::Receive { sync_failure, .. }) => {
                on_sync_failure(sync_failure.as_deref().unwrap_or("retime"))
            }
            _ => panic!("not parsed as receive"),
        };
        assert_eq!(parsed(&["anyway", "receive", "x"]), OnSyncFailure::Retime);
        assert_eq!(
            parsed(&["anyway", "receive", "x", "--sync-failure", "report"]),
            OnSyncFailure::Report
        );
        assert_eq!(
            parsed(&["anyway", "receive", "x", "--sync-failure", "retime"]),
            OnSyncFailure::Retime
        );
        assert!(Cli::try_parse_from(["anyway", "receive", "x", "--sync-failure", "off"]).is_err());
        assert_eq!(
            why_words(&Why::SyncFailure { ppm: -50.0 }),
            "its clock drifted -50.0 ppm from this network's PTP: sync failure"
        );
    }

    #[test]
    fn the_card_is_guarded_unless_headroom_is_asked_for() {
        let parsed = |args: &[&str]| match Cli::try_parse_from(args).map(|cli| cli.command) {
            Ok(Command::Receive { card_headroom, .. }) => card_headroom,
            Ok(Command::Card { card_headroom, .. }) => card_headroom,
            _ => panic!("not parsed: {args:?}"),
        };
        assert!(!parsed(&["anyway", "receive", "x", "--play"]));
        assert!(parsed(&[
            "anyway",
            "receive",
            "x",
            "--play",
            "--card-headroom"
        ]));
        assert!(!parsed(&["anyway", "card"]));
        assert!(parsed(&["anyway", "card", "--card-headroom"]));
        // With nothing to play to, refused rather than ignored.
        let refused = headroom_has_a_card(true, false).unwrap_err().to_string();
        assert!(refused.contains("needs a sound card"), "{refused}");
        assert!(headroom_has_a_card(true, true).is_ok());
        assert!(headroom_has_a_card(false, false).is_ok());
        assert_eq!(guard_note(GuardCounts::default(), ", "), "");
        assert_eq!(
            guard_note(GuardCounts::new(7, 1), ", "),
            ", 7 samples clamped, 1 non-finite"
        );
    }

    const PROTECTED_SDP: &str = "v=0\r\no=- 3 1 IN IP4 127.0.0.1\r\ns=Secret\r\n\
        c=IN IP4 239.69.0.9/32\r\nt=0 0\r\nm=audio 5004 RTP/SAVP 97\r\n\
        a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n";

    #[test]
    fn a_protected_description_is_refused_with_the_reason() {
        let said = description_stream(PROTECTED_SDP).unwrap_err().to_string();
        assert!(said.contains("protected (SRTP)"), "{said}");
        assert!(said.contains("refusing to receive"), "{said}");
        let crypto = PROTECTED_SDP.replace("RTP/SAVP", "RTP/AVP")
            + "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:AAAA\r\n";
        assert!(description_stream(&crypto)
            .unwrap_err()
            .to_string()
            .contains("protected (SRTP)"));
        let feedback = PROTECTED_SDP.replace("RTP/SAVP", "RTP/AVPF");
        let said = description_stream(&feedback).unwrap_err().to_string();
        assert!(
            said.contains("\"RTP/AVPF\" is one this build cannot read"),
            "{said}"
        );
        assert!(
            !said.contains("SRTP") && !said.contains("encrypted"),
            "{said}"
        );
        let plain = PROTECTED_SDP.replace("RTP/SAVP", "RTP/AVP");
        assert_eq!(description_stream(&plain).unwrap().name, "Secret");
        let odd = plain.replace("L24/48000/2", "L32/48000/2");
        let said = description_stream(&odd).unwrap_err().to_string();
        assert!(
            said.ends_with(
                "left out: encoding \"L32\" is one this build cannot read; refusing to receive it"
            ),
            "{said}"
        );
        let none = "v=0\r\no=- 3 1 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n";
        assert!(description_stream(none)
            .unwrap_err()
            .to_string()
            .contains("no audio stream this build can read"));
    }

    /// `receive --sdp` on a protected description stops before it starts a
    /// clock, a socket or a sound device (loopback; nothing is opened, and
    /// it returns at once).
    #[test]
    fn receiving_a_protected_description_file_opens_nothing_and_fails() {
        let dir = std::env::temp_dir().join(format!("anyway-protected-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("secret.sdp");
        std::fs::write(&file, PROTECTED_SDP).unwrap();
        let started = std::time::Instant::now();
        let result = receive(
            Ipv4Addr::LOCALHOST,
            PtpOptions::follow(0),
            StreamSource::SdpFile(file),
            None,
            Some(1),
            None,
            Output::None,
            false,
            false,
            OnSyncFailure::Retime,
            None,
            false,
            TwoLegs {
                secondary: None,
                primary_only: false,
                class: ReceiverClass::A,
            },
        );
        std::fs::remove_dir_all(&dir).ok();
        let said = result.unwrap_err().to_string();
        assert!(said.contains("protected (SRTP)"), "{said}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }
    #[test]
    fn a_word_that_is_not_a_command_is_a_part_to_run() {
        let cli = Cli::try_parse_from(["anyway", "route", "run", "--name", "x"]).unwrap();
        match cli.command {
            Command::Part(args) => assert_eq!(args, ["route", "run", "--name", "x"]),
            _ => panic!("not a part"),
        }
        // A command of this program is still that command.
        assert!(!matches!(
            Cli::try_parse_from(["anyway", "devices"]).unwrap().command,
            Command::Part(_)
        ));
    }

    #[test]
    fn a_mistyped_command_is_found_by_edit_distance() {
        assert_eq!(edit_distance("recieve", "receive"), 2);
        assert_eq!(edit_distance("route", "route"), 0);
        assert!(edit_distance("route", "receive") > 2);
        assert!(is_near("receive", "recieve"));
        // Short names: one edit suggests, two do not.
        assert!(is_near("ptp", "ptq"));
        assert!(!is_near("ptp", "abc"));
        assert!(!is_near("send", "abcd"));
    }
}
