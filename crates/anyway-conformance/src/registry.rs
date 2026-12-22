// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The departure registry (design 2): every place where Anyway's default
//! or a flag departs from a standard, each with its clauses (numbers
//! only: the standards are copyrighted, so no text is quoted), our
//! default, the standard's, and the reason.
//!
//! The table is [`DEPARTURES`]. Its order is the order a spec is printed
//! in, and an [`Id`] is an index into it, so rows are only ever added at
//! the end of their kind's group before a first release and never
//! removed: a row that is no longer needed stays, as
//! [`Status::Retired`].

use core::fmt;

use crate::standard::{Product, Products, Standard};

/// What kind of row (design 1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A departure that is on by default.
    D,
    /// An opt-in: a flag turns it on.
    O,
    /// A mode outside any claim.
    X,
    /// A shortfall: not deliberate, and no switch exists.
    G,
    /// Binds only an older edition; inert unless that edition is claimed.
    E,
    /// A choice the standard leaves open; recorded, not a departure.
    S,
}

impl Kind {
    /// The letter the design uses.
    pub const fn letter(self) -> &'static str {
        match self {
            Kind::D => "D",
            Kind::O => "O",
            Kind::X => "X",
            Kind::G => "G",
            Kind::E => "E",
            Kind::S => "S",
        }
    }
}

/// How strongly the clause binds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Strength {
    /// A "shall" (or MUST).
    Shall,
    /// A "should" (or SHOULD).
    Should,
    /// A "may".
    May,
    /// A definition, not a requirement.
    Definition,
    /// Not yet read for its strength. Kept apart so that a statement
    /// never claims a strength nobody checked.
    Unrated,
}

impl Strength {
    /// The word.
    pub const fn word(self) -> &'static str {
        match self {
            Strength::Shall => "shall",
            Strength::Should => "should",
            Strength::May => "may",
            Strength::Definition => "definition",
            Strength::Unrated => "unrated",
        }
    }
}

/// One clause a row departs from. Numbers only, never the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Clause {
    /// The override key the clause belongs to.
    pub standard: Standard,
    /// The document and edition, for example `AES67-2023`.
    pub document: &'static str,
    /// The clause number, for example `A.2.2`. Empty only when `row`
    /// names the place instead.
    pub clause: &'static str,
    /// The audit row, when there is one (for example `8.2-4` or `M5`).
    pub row: Option<&'static str>,
    /// How strongly it binds.
    pub strength: Strength,
}

impl fmt::Display for Clause {
    /// `AES67-2023 A.2.2`, or `AES70-3-2024 (row R74)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.document)?;
        if !self.clause.is_empty() {
            write!(f, " {}", self.clause)?;
        }
        if let Some(row) = self.row {
            write!(f, " (row {row})")?;
        }
        Ok(())
    }
}

/// Whether a row is in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// In force.
    Live,
    /// No longer needed; the ID stays parseable and is never reused.
    Retired {
        /// The release that retired it.
        release: &'static str,
    },
}

/// One row of the registry (design 2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Departure {
    /// The stable ID: `<standard>.<short-name>`, lower case.
    pub id: &'static str,
    /// The compliance scorecard's 3.2 row labels it came from.
    pub was: &'static str,
    /// The kind.
    pub kind: Kind,
    /// The clauses it departs from: one or more.
    pub clauses: &'static [Clause],
    /// Our default, in a few words.
    pub ours: &'static str,
    /// The standard's default or rule, in a few words.
    pub theirs: &'static str,
    /// Why, in one sentence.
    pub why: &'static str,
    /// The products that have it.
    pub products: Products,
    /// For O and X rows: the products in which it is in use with no flag
    /// (Route's private page listener; the phone, which never runs PTP).
    pub default_on: Products,
    /// The flag or setting that turns it off (D) or on (O, X) today, or
    /// `None`. A D row with none cannot be turned off yet: under strict it
    /// is residual.
    pub switch: Option<&'static str>,
    /// True only for an operator's list or choice that the standard
    /// permits: allowed under strict, and declared.
    pub strict_ok: bool,
    /// Live or retired.
    pub status: Status,
    /// What is not yet verified about the row, if anything.
    pub note: Option<&'static str>,
}

impl Departure {
    /// Whether the row applies to `product`.
    pub const fn applies_to(&self, product: Product) -> bool {
        self.products.contains(product)
    }

    /// The standards it touches, one per clause (a standard may repeat).
    pub fn standards(&self) -> impl Iterator<Item = Standard> + '_ {
        self.clauses.iter().map(|c| c.standard)
    }
}

/// A departure's ID, as an index into [`DEPARTURES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(u8);

impl Id {
    /// The ID with this text, if the registry has one (retired IDs
    /// included).
    pub fn from_name(name: &str) -> Option<Id> {
        DEPARTURES
            .iter()
            .position(|d| d.id == name)
            .map(|i| Id(i as u8))
    }

    /// The ID at an index of [`DEPARTURES`].
    pub const fn from_index(i: usize) -> Option<Id> {
        if i < DEPARTURE_COUNT {
            Some(Id(i as u8))
        } else {
            None
        }
    }

    /// Its index in [`DEPARTURES`].
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    /// Its row.
    pub const fn departure(self) -> &'static Departure {
        &DEPARTURES[self.0 as usize]
    }

    /// Its text.
    pub const fn name(self) -> &'static str {
        DEPARTURES[self.0 as usize].id
    }

    /// Every ID, in registry order.
    pub fn all() -> impl Iterator<Item = Id> {
        (0..DEPARTURE_COUNT).map(|i| Id(i as u8))
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A set of departures, by ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct DepartureSet(u128);

const _: () = assert!(DEPARTURE_COUNT <= 128, "DepartureSet holds 128 rows");

impl DepartureSet {
    /// The empty set.
    pub const EMPTY: DepartureSet = DepartureSet(0);

    /// The set with these IDs.
    pub fn of(ids: &[Id]) -> DepartureSet {
        let mut s = DepartureSet::EMPTY;
        for &id in ids {
            s.insert(id);
        }
        s
    }

    /// Adds an ID.
    pub fn insert(&mut self, id: Id) {
        self.0 |= 1 << id.0;
    }

    /// Removes an ID.
    pub fn remove(&mut self, id: Id) {
        self.0 &= !(1 << id.0);
    }

    /// Whether it holds `id`.
    pub const fn contains(self, id: Id) -> bool {
        self.0 & (1 << id.0) != 0
    }

    /// Whether it is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// How many IDs it holds.
    pub const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    /// Whether every ID of `self` is in `other`.
    pub const fn is_subset(self, other: DepartureSet) -> bool {
        self.0 & !other.0 == 0
    }

    /// The IDs, in registry order.
    pub fn iter(self) -> impl Iterator<Item = Id> {
        Id::all().filter(move |&id| self.contains(id))
    }
}

impl fmt::Display for DepartureSet {
    /// The IDs, separated by ", "; "none" when empty.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("none");
        }
        for (i, id) in self.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            f.write_str(id.name())?;
        }
        Ok(())
    }
}

/// The ID with this text. For tests and for tables written by hand;
/// panics on an unknown name, by design. Text from outside (a file, the
/// network, a user) goes through [`Id::from_name`], which does not.
pub fn id(name: &str) -> Id {
    match Id::from_name(name) {
        Some(id) => id,
        None => panic!("no departure named {name}"),
    }
}

// --- The data -----------------------------------------------------------

const fn cl(
    standard: Standard,
    document: &'static str,
    clause: &'static str,
    strength: Strength,
) -> Clause {
    Clause {
        standard,
        document,
        clause,
        row: None,
        strength,
    }
}

const fn row(
    standard: Standard,
    document: &'static str,
    clause: &'static str,
    row: &'static str,
    strength: Strength,
) -> Clause {
    Clause {
        standard,
        document,
        clause,
        row: Some(row),
        strength,
    }
}

use Standard as St;
use Strength::{Definition, May, Shall, Should, Unrated};

const AES67: &str = "AES67-2023";
const PTP: &str = "IEEE 1588-2019";
const ST2059: &str = "ST 2059-2:2021";
const ST2110_10: &str = "ST 2110-10:2022";
const RFC2974: &str = "RFC 2974";
const AES70_1: &str = "AES70-1-2024";
const AES70_2: &str = "AES70-2-2024";
const AES70_3: &str = "AES70-3-2024";

const STREAM: Products = Products::STREAM;
const CLOCK: Products = Products::CLOCK;
const CONTROL: Products = Products::CONTROL;
const ROUTE: Products = Products::ROUTE;
const PHONE: Products = Products::PHONE;
const NONE: Products = Products::NONE;

// One argument per column of the design's tables.
#[allow(clippy::too_many_arguments)]
const fn d(
    id: &'static str,
    was: &'static str,
    kind: Kind,
    products: Products,
    clauses: &'static [Clause],
    ours: &'static str,
    theirs: &'static str,
    why: &'static str,
    switch: Option<&'static str>,
) -> Departure {
    Departure {
        id,
        was,
        kind,
        clauses,
        ours,
        theirs,
        why,
        products,
        default_on: NONE,
        switch,
        strict_ok: false,
        status: Status::Live,
        note: None,
    }
}

const fn noted(mut row: Departure, note: &'static str) -> Departure {
    row.note = Some(note);
    row
}

const fn strict_ok(mut row: Departure) -> Departure {
    row.strict_ok = true;
    row
}

const fn default_on(mut row: Departure, products: Products) -> Departure {
    row.default_on = products;
    row
}

/// How many rows the registry has.
pub const DEPARTURE_COUNT: usize = DEPARTURES.len();

/// The registry. Design 2.2: 24 D, 9 O and 2 X rows against the current
/// editions (the 35 departures), 5 E rows, 11 G rows, and the S rows that
/// have IDs.
pub const DEPARTURES: &[Departure] = &[
    // --- On by default (D): 24 ---
    d(
        "aes67.priority1",
        "S1, K2",
        Kind::D,
        STREAM.with(CLOCK).with(ROUTE),
        &[cl(St::Aes67, AES67, "A.2.2", Shall)],
        "priority1 250: Stream when serving by quality; Clock with an XO",
        "priority1 128",
        "A computer or an XO gives way to a better grandmaster without set-up",
        Some("--aes67-defaults, --priority1; Clock: priority1 ="),
    ),
    d(
        "aes67.announce-interval",
        "S2, K1",
        Kind::D,
        STREAM.with(CLOCK).with(ROUTE),
        &[cl(St::Aes67, AES67, "A.2.2", Shall)],
        "logAnnounceInterval 0 (1/s)",
        "logAnnounceInterval 1",
        "A faster change-over when a master goes",
        Some("--aes67-defaults; Clock: timing = \"aes67\""),
    ),
    d(
        "aes67.delay-req-interval",
        "K1",
        Kind::D,
        CLOCK,
        &[cl(St::Aes67, AES67, "A.2.2", Shall)],
        "logMinDelayReqInterval -3 (8/s)",
        "logMinDelayReqInterval 0",
        "A tighter delay figure",
        Some("Clock: timing = \"aes67\""),
    ),
    d(
        "aes67.announce-timeout",
        "S3",
        Kind::D,
        STREAM.with(ROUTE),
        &[cl(St::Aes67, AES67, "A.2.2", Shall)],
        "announceReceiptTimeout 4, with a 6 s floor",
        "announceReceiptTimeout 3",
        "No false loss on lossy links",
        Some("--aes67-defaults"),
    ),
    d(
        "ptp.foreign-window-floor",
        "S4",
        Kind::D,
        STREAM.with(ROUTE),
        &[cl(St::Ptp, PTP, "9.3.2.4.5", Shall)],
        "a 4 s floor on the foreign-master window",
        "four announce intervals",
        "Slow masters qualify the same way as fast ones",
        Some("--aes67-defaults"),
    ),
    d(
        "ptp.follow-then-take-over",
        "S5",
        Kind::D,
        STREAM.with(ROUTE),
        &[cl(St::Ptp, PTP, "9.3.3", Shall)],
        "a better clock follows the current master, then takes over",
        "the state decision applies at once",
        "No time step when a clock joins",
        None,
    ),
    d(
        "ptp.serve-hold",
        "S6",
        Kind::D,
        STREAM.with(ROUTE),
        &[cl(St::Ptp, PTP, "9.2.6.12", Shall)],
        "after a better master goes, waits four of its largest recent Announce gaps \
         (each at most 16 s; 6 s at least; 48 s while fewer than two are known) before serving",
        "serves when the receipt timeout expires",
        "No two masters when a lost master comes back",
        None,
    ),
    d(
        "ptp.two-worse-announces",
        "S7",
        Kind::D,
        STREAM.with(ROUTE),
        &[cl(St::Ptp, PTP, "9.3.3", Shall)],
        "takes over at the second worse Announce",
        "takes over at the first",
        "One bad Announce cannot move the network (ER 1009 5.11)",
        None,
    ),
    noted(
        d(
            "ptp.clock-identity",
            "S9, K6",
            Kind::D,
            STREAM.with(CLOCK).with(ROUTE),
            &[
                cl(St::Ptp, PTP, "7.5.2.2.1", Shall),
                cl(St::Ptp, PTP, "7.5.2.2.2.2", Shall),
            ],
            "the 2008 EUI-64 form from the MAC (FF-FE in the middle); random with no MAC; \
             on Clock, ptp4l's own",
            "an NUI-48 plus two octets, or an NUI-64; the first three octets an OUI or a CID",
            "The old form; the local-plan identity (the identity module) replaces it",
            Some("--clock-id"),
        ),
        "Retires once the identity module is wired in (phase 2); owner, 2026-12-22 (Q4): \
         the local-plan identity applies in every mode from the next release",
    ),
    d(
        "ptp.manufacturer-identity",
        "S11",
        Kind::D,
        STREAM.with(ROUTE),
        &[cl(St::Ptp, PTP, "8.2.5.2", Shall)],
        "manufacturerIdentity 00-00-00",
        "an OUI or a CID the manufacturer owns",
        "None is owned, and an Administrator CID is not owned (IEEE 802-2024 8.4.4.1)",
        None,
    ),
    d(
        "ptp.profile-identifier",
        "S11a",
        Kind::D,
        STREAM.with(ROUTE),
        &[
            cl(St::Ptp, PTP, "I.3.1", Shall),
            cl(St::Ptp, PTP, "I.4.1", Shall),
        ],
        "reports the default profiles' identifiers of IEEE 1588-2008 (J.3.1, J.4.1) in \
         CLOCK_DESCRIPTION",
        "the 1588-2019 identifiers of I.3.1 and I.4.1",
        "Not changed yet: fixed with the identifiers in phase 2",
        None,
    ),
    d(
        "aes67.sync-fallback",
        "S13",
        Kind::D,
        STREAM.with(ROUTE),
        &[cl(St::Aes67, AES67, "4.0", Shall)],
        "falls back to stream timing after 15 s without a lock",
        "time from PTP",
        "Keeps playing",
        Some("--sync-failure"),
    ),
    d(
        "aes67.domain-mismatch",
        "S14",
        Kind::D,
        STREAM,
        &[row(St::Aes67, AES67, "8.2", "8.2-4", Should)],
        "a receiver joins the stream's PTP domain",
        "does not connect",
        "Works with no set-up",
        None,
    ),
    d(
        "aes67.rtcp",
        "S17",
        Kind::D,
        STREAM,
        &[row(St::Aes67, AES67, "6.3", "6.3-11/12", Should)],
        "no RTCP",
        "RTCP per RFC 3550 clause 6",
        "Not built",
        None,
    ),
    d(
        "aes67.unicast-keepalive",
        "S17",
        Kind::D,
        STREAM,
        &[row(St::Aes67, AES67, "6.3", "6.3-13", Should)],
        "a unicast send goes on to a receiver that has gone",
        "stops within 60 s",
        "Not built",
        None,
    ),
    d(
        "st2110-10.tsmode",
        "S16",
        Kind::D,
        STREAM,
        &[cl(St::St2110_10, ST2110_10, "8.7", Should)],
        "TSMODE and TSDELAY not written",
        "written",
        "Older readers",
        Some("--timestamp-mode"),
    ),
    d(
        "st2110-10.ipv4-only",
        "S19",
        Kind::D,
        Products::ALL,
        &[cl(St::St2110_10, ST2110_10, "6.1", Should)],
        "IPv4 only",
        "IPv6 too",
        "Not built",
        None,
    ),
    d(
        "sap.interval",
        "S15",
        Kind::D,
        STREAM,
        &[cl(St::Sap, RFC2974, "3.1", Should)],
        "1, 2, 4, 8, 16 s, then every 30 s",
        "from the bandwidth, at least 300 s",
        "As AES67 devices do",
        None,
    ),
    noted(
        d(
            "sap.hold-cap",
            "S15",
            Kind::D,
            STREAM,
            &[cl(St::Sap, RFC2974, "4", Unrated)],
            "a session is held at most one hour",
            "ten announcement intervals or one hour, whichever is greater",
            "Sessions that have gone drop off",
            None,
        ),
        "The design cited RFC 2974 3.2, which does not exist; the implicit timeout is in \
         clause 4 (read 2026-12-22)",
    ),
    noted(
        d(
            "sap.ttl",
            "S15",
            Kind::D,
            STREAM,
            &[cl(St::Sap, RFC2974, "3", Should)],
            "announcements sent with the stream's TTL",
            "TTL 255",
            "The SAP scope matches the stream's",
            None,
        ),
        "Clause confirmed 2026-12-22: RFC 2974 clause 3",
    ),
    d(
        "mdns.conflict-hold",
        "S18",
        Kind::D,
        STREAM.with(CONTROL).with(ROUTE).with(PHONE),
        &[cl(St::Mdns, "RFC 6762", "9", Unrated)],
        "keeps the held name while it checks a conflict",
        "the conflict handling of clause 9",
        "No rename on a glitch",
        None,
    ),
    d(
        "st2059-2.sm-tlv-off",
        "K3",
        Kind::D,
        CLOCK,
        &[cl(St::St2059_2, ST2059, "6.12", Shall)],
        "the SM TLV is not sent",
        "the SM TLV is sent",
        "linuxptp followers answer each one with a multicast error",
        Some("Clock: [st2059] sm_tlv"),
    ),
    d(
        "ptp.management-filtered",
        "K5",
        Kind::D,
        CLOCK,
        &[cl(St::Aes67, AES67, "A.2.3", Shall)],
        "the firewall drops PTP management except from PTP_MANAGERS",
        "management reachable",
        "ER 1009 hardening",
        Some("Clock: the PTP_MANAGERS list"),
    ),
    noted(
        d(
            "aes70.lock-managers",
            "C1",
            Kind::D,
            CONTROL.with(ROUTE),
            &[
                row(St::Aes70, AES70_2, "B.3.1", "M5", Unrated),
                cl(St::Aes70, AES70_1, "26 (rule 10)", Shall),
            ],
            "the device manager, subscription manager and root are not lockable",
            "lockable; locking the device manager locks the device",
            "One controller cannot lock the whole device",
            Some("FaceOptions::lock_everything"),
        ),
        "Whether AES70-2-2024 B.3.1 reaches these objects is UNVERIFIED; AES70-1-2024 \
         clause 26 rule 10 (read 2026-12-22) covers the device manager",
    ),
    // --- Opt-in (O): 9 ---
    d(
        "ptp.management-off",
        "S20",
        Kind::O,
        STREAM,
        &[
            cl(St::Aes67, AES67, "A.2.3", Shall),
            cl(St::St2059_2, ST2059, "6.3", Shall),
        ],
        "no management answers",
        "the management mechanism answers",
        "For a network that wants no remote PTP management",
        Some("--ptp-management off"),
    ),
    noted(
        d(
            "ptp.step-guard",
            "S21, R7",
            Kind::O,
            STREAM.with(ROUTE),
            &[cl(St::Ptp, PTP, "11.2", Unrated)],
            "refuses a time step larger than the limit",
            "follows the master's time",
            "ER 1009 hardening against a false master",
            Some("--ptp-max-step"),
        ),
        "The clause is our reading (following the master's offset); to confirm",
    ),
    d(
        "ptp.leader-allow-list",
        "S21",
        Kind::O,
        STREAM,
        &[
            cl(St::Ptp, PTP, "9.3", Shall),
            cl(St::Ptp, PTP, "17.5", May),
        ],
        "follows only listed grandmasters",
        "follows the master the BMCA picks",
        "An operator's list. The standard's own option, the acceptable master table (17.5), \
         filters by the sending port, not by grandmaster identity, so this is not it: \
         refused under strict",
        Some("PtpConfig::allowed_grandmasters"),
    ),
    d(
        "st2110-10.no-traceable",
        "S22",
        Kind::O,
        STREAM,
        &[cl(St::St2110_10, ST2110_10, "8.2", Unrated)],
        "the grandmaster named, with no traceable line",
        "the traceable form",
        "For receivers that check the grandmaster",
        Some("--name-grandmaster"),
    ),
    noted(
        strict_ok(d(
            "aes67.delay-mechanism-p2p",
            "S24",
            Kind::O,
            STREAM,
            &[cl(St::Aes67, AES67, "A.2.3", Should)],
            "the peer delay mechanism under the media profile",
            "delay request-response by default; peer delay recommended too",
            "For networks of peer-to-peer transparent clocks",
            Some("--ptp-delay-mechanism p2p"),
        )),
        "A.2.3 re-read 2026-12-22: peer delay is the option the clause expects, so strict \
         allows the flag and declares it",
    ),
    d(
        "aes70.lock-silence-off",
        "C5",
        Kind::O,
        CONTROL,
        &[cl(St::Aes70, AES70_1, "26 (rule 9)", Shall)],
        "a silent controller's locks are never released",
        "the device removes a lost controller's locks",
        "A library choice; the default releases them after 5 min",
        Some("Limits::lock_silence_ms = None"),
    ),
    d(
        "aes70.roles-not-unique",
        "C6",
        Kind::O,
        CONTROL,
        &[cl(St::Aes70, AES70_1, "8.3.1", Should)],
        "duplicate roles in a block",
        "unique roles",
        "For tests",
        Some("Limits::unique_roles = false"),
    ),
    d(
        "aes70.lightweight-off",
        "C7",
        Kind::O,
        CONTROL,
        &[cl(St::Aes70, AES70_3, "6.1", Unrated)],
        "no lightweight notifications",
        "lightweight notifications offered",
        "A library choice for a server that cannot afford them",
        Some("ServerBuilder::lightweight(false)"),
    ),
    default_on(
        d(
            "aes70.private-listener",
            "C8, R2",
            Kind::O,
            CONTROL.with(ROUTE),
            &[cl(St::Aes70, AES70_3, "8.4.3.4.1", Unrated)],
            "a listener outside the port rules, not announced; on by default in Route \
             (the page on 8080)",
            "listeners on the port rules, announced",
            "The page's own connection",
            Some("WebOptions::private()"),
        ),
        ROUTE,
    ),
    // --- Outside any claim (X): 2 ---
    default_on(
        d(
            "aes67.no-ptp",
            "S26, R6",
            Kind::X,
            STREAM.with(ROUTE).with(PHONE),
            &[cl(St::Aes67, AES67, "4.0", Shall)],
            "no PTP: ts-refclk:local, stream timing, the device's own clock",
            "time from PTP",
            "Plays where there is no PTP; the phone never runs PTP",
            Some(
                "--stream-clock, --free-run; Route: --ptp never, --send-own-clock; the phone always",
            ),
        ),
        PHONE,
    ),
    d(
        "ptp.sys-no-management",
        "S27",
        Kind::X,
        STREAM,
        &[
            cl(St::Aes67, AES67, "A.2.3", Shall),
            cl(St::St2059_2, ST2059, "6.3", Shall),
        ],
        "`anyway ptp sys` follows only, with no management answers",
        "management answers",
        "A follower for the system clock only",
        Some("anyway ptp sys"),
    ),
    // --- Older editions only (E): 5 ---
    noted(
        d(
            "ptp-2008.transport-specific",
            "S10",
            Kind::E,
            STREAM,
            &[cl(St::Ptp2008, "IEEE 1588-2008", "D.4", Unrated)],
            "a message with transportSpecific bit 0 set is dropped",
            "the bit is read as Annex D gives it (1588-2019: the C.4.2 option)",
            "Not built",
            None,
        ),
        "The design wrote this ID as ptp2008.transport-specific; renamed so that its \
         prefix is the override key ptp-2008",
    ),
    d(
        "aes67-2018.ptp-version",
        "S12",
        Kind::E,
        STREAM,
        &[cl(St::Aes67_2018, "AES67-2018", "4.0", Shall)],
        "PTP version 2.1 sent",
        "IEEE 1588-2008 only",
        "The 1588-2019 basis (owner, 2026-12-22)",
        Some("--ptp-minor-version 0"),
    ),
    d(
        "aes70-2018.media-transport-network",
        "C9",
        Kind::E,
        CONTROL,
        &[cl(St::Aes70_2018, "AES70-2-2018", "B.3.5", Unrated)],
        "OcaMediaTransportNetwork not served",
        "served",
        "Not built",
        None,
    ),
    noted(
        d(
            "aes70-2018.control-network-layout",
            "C10",
            Kind::E,
            CONTROL,
            &[cl(St::Aes70_2018, "AES70-1-2018", "7.3.1", Unrated)],
            "the control network descriptor as two blobs, as OCA Micro lays it out",
            "the model's one blob",
            "Matches the controllers seen so far",
            None,
        ),
        "The clause is to confirm; unverified against a controller",
    ),
    d(
        "aes70-2018.control-network-empty",
        "R3",
        Kind::E,
        ROUTE,
        &[cl(St::Aes70_2018, "AES70-1-2018", "7.3.1", Unrated)],
        "the default Host::control_network: port 0, no interface",
        "the device's control network",
        "Not built. AES70-2024 deprecates OcaControlNetwork (AES70-1-2024 Annex H.4), so \
         the row is against the 2018 edition only",
        None,
    ),
    // --- Shortfalls (G): 11 ---
    d(
        "aes67.master-ranges",
        "S8",
        Kind::G,
        STREAM,
        &[cl(St::Aes67, AES67, "A.2.2", Shall)],
        "interval ranges are fixed when serving under the AES67 profiles",
        "the configurable ranges",
        "Not built",
        None,
    ),
    d(
        "ptp.port-states",
        "A2",
        Kind::G,
        STREAM,
        &[row(St::Ptp, PTP, "9.2.5", "A2", Unrated)],
        "no PRE_MASTER, UNCALIBRATED or PASSIVE state",
        "the full state machine",
        "Not built",
        None,
    ),
    d(
        "ptp.time-source",
        "A27, A29",
        Kind::G,
        STREAM,
        &[
            row(St::Ptp, PTP, "7.6.2.8", "A27", Unrated),
            row(St::Ptp, PTP, "8.2.4.3", "A29", Unrated),
        ],
        "timeSource fixed at 0xA0; currentUtcOffsetValid taken from the NTP-kept clock",
        "taken from the real source",
        "Not built",
        None,
    ),
    d(
        "aes67.p2p-profile",
        "K4",
        Kind::G,
        CLOCK,
        &[
            cl(St::Aes67, AES67, "4.0", Shall),
            cl(St::Ptp, PTP, "I.4", Unrated),
        ],
        "ptp4l is rendered end-to-end only",
        "the peer-to-peer default profile too",
        "Not built",
        None,
    ),
    d(
        "aes67.gmid-eui64",
        "(none)",
        Kind::G,
        STREAM.with(CLOCK),
        &[
            cl(St::Aes67, AES67, "3.19", Definition),
            cl(St::Aes67, AES67, "3.20", Definition),
        ],
        "the grandmaster ID is an ELI-based identity, once the identity module is in",
        "the grandmaster ID defined as an EUI-64",
        "AES67-2023 4.0 lets the 1588-2019 basis stand",
        None,
    ),
    d(
        "aes70.exception-events",
        "R26, M27",
        Kind::G,
        CONTROL,
        &[
            row(St::Aes70, AES70_3, "6.2.4.6", "R26", Unrated),
            row(St::Aes70, AES70_3, "", "M27", Unrated),
        ],
        "no exception notification",
        "an exception notification before a subscription ends",
        "Not built",
        None,
    ),
    d(
        "aes70.no-listener",
        "R74",
        Kind::G,
        CONTROL,
        &[row(St::Aes70, AES70_3, "", "R74", Unrated)],
        "a server with no listener is allowed",
        "a listener",
        "Not built",
        None,
    ),
    d(
        "aes70.client-version",
        "(none)",
        Kind::G,
        CONTROL.with(PHONE),
        &[row(St::Aes70, AES70_3, "", "C7", Unrated)],
        "the client does not read GetOcaVersion or ClassVersion",
        "read",
        "Not built",
        None,
    ),
    d(
        "nmos.bcp-003-01",
        "R4",
        Kind::G,
        ROUTE,
        &[cl(St::Nmos, "AMWA BCP-003-01", "(whole)", Unrated)],
        "no TLS",
        "TLS",
        "Not built (F4 secure control)",
        None,
    ),
    d(
        "nmos.is-10",
        "R4",
        Kind::G,
        ROUTE,
        &[cl(St::Nmos, "AMWA IS-10", "(whole)", Unrated)],
        "no authorization",
        "authorization",
        "Not built (F4 secure control)",
        None,
    ),
    noted(
        d(
            "stream.card-profile",
            "S28",
            Kind::G,
            STREAM,
            &[
                cl(St::Aes67, AES67, "A.2.2", Shall),
                cl(St::St2059_2, ST2059, "6.5", Unrated),
            ],
            "`card` refuses --aes67-defaults and ST 2059-2",
            "the strict profile offered",
            "Not built",
            None,
        ),
        "Its prefix is the product, as the design names it: no single clause is departed from",
    ),
    // --- Choices (S): recorded, not departures ---
    d(
        "aes70.oca-version",
        "C3",
        Kind::S,
        CONTROL,
        &[row(St::Aes70, AES70_3, "", "M10", Unrated)],
        "OcaVersion 3",
        "the edition's version",
        "A choice",
        None,
    ),
    d(
        "aes70.pdu-lenient",
        "C4",
        Kind::S,
        CONTROL,
        &[row(St::Aes70, AES70_3, "", "M21", Unrated)],
        "any PDU version from 1 accepted; extra parameters ignored",
        "left open",
        "A choice",
        None,
    ),
    d(
        "aes70.no-tls-udp",
        "C12",
        Kind::S,
        CONTROL,
        &[cl(St::Aes70, AES70_3, "8.4.1", May)],
        "no TLS or UDP transports",
        "optional transports",
        "A choice the clause leaves open",
        None,
    ),
    noted(
        d(
            "aes70.authority",
            "C2",
            Kind::S,
            CONTROL,
            &[cl(St::Aes70, AES70_1, "6.2.2.5.4", Definition)],
            "authority 00 00 00, the clause's undefined authority",
            "the authority's own CID or OUI, or the undefined authority",
            "Owner, 2026-12-22 (Q1): stays 00 00 00; class IDs do not change",
            None,
        ),
        "Not a departure: the clause itself defines the value",
    ),
    noted(
        d(
            "ptp.degraded-class",
            "K7",
            Kind::S,
            CLOCK,
            &[
                cl(St::Ptp, PTP, "7.6.2.5", Definition),
                cl(St::Aes67, AES67, "A.2.2", Definition),
            ],
            "clockClass 187 after holdover, or the AES67 values",
            "the values of 1588-2019 Table 4 and AES67-2023 Table A.2",
            "A choice between the tables' values",
            Some("Clock: degraded_class"),
        ),
        "The design named it clock.degraded-class; renamed so that its prefix is a standard key",
    ),
];
